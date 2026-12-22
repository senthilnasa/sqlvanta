//! Data search: find text in any table and column without writing SQL.
//!
//! The search box accepts `a b` / `a AND b` / `a & b`, `a OR b` / `a | b`,
//! `"a phrase"`, `+exact`, `-not`, `NULL`, `-NULL` and `x'hex'`, evaluated
//! left to right against each column: a row is found when one column
//! satisfies the whole expression. `%` and `_` are ordinary characters.
//! Values are written as escaped literals of the engine's dialect.

use serde::{Deserialize, Serialize};

use crate::db::meta::{self, ColumnInfo};
use crate::db::{CancelToken, Cell, ExecOptions};
use crate::engine::{Connection, Dialect};
use crate::sql::ident::hex_literal;
use crate::{Error, Result};

/// Rows kept per table.
pub const PER_TABLE: usize = 1000;
/// Rows read per table when the expression is evaluated by us (regular
/// expressions on SQLite and SQL Server, which have none of their own).
const SCAN_LIMIT: usize = 100_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    Text(String),
    Null,
    Bytes(Vec<u8>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Anywhere in the value.
    Contains,
    /// `+term`: the whole value.
    Exact,
    /// `-term`: not equal to the whole value.
    Not,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Term {
    /// Combined with what is before it using OR instead of AND.
    pub or: bool,
    pub mode: Mode,
    pub value: Value,
}

/// What to look for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pattern {
    Terms(Vec<Term>),
    Regex(String),
}

impl Pattern {
    pub fn new(input: &str, regex: bool) -> Result<Pattern> {
        let p = if regex { Pattern::Regex(input.to_string()) } else { Pattern::Terms(parse(input)) };
        match &p {
            Pattern::Regex(r) if r.is_empty() => Err(Error::invalid("Enter a regular expression")),
            Pattern::Terms(t) if t.is_empty() => Err(Error::invalid("Enter the text to search for")),
            _ => Ok(p),
        }
    }
}

struct Token {
    text: String,
    quoted: bool,
    sign: Option<Mode>,
    hex: Option<Vec<u8>>,
}

fn hex_bytes(s: &str) -> Option<Vec<u8>> {
    if s.is_empty() || !s.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let s = if s.len() % 2 == 1 { format!("0{s}") } else { s.to_string() };
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok()).collect()
}

fn tokens(input: &str) -> Vec<Token> {
    let c: Vec<char> = input.chars().collect();
    let space = |i: usize| i >= c.len() || c[i].is_whitespace();
    let mut i = 0;
    let mut out = Vec::new();
    while i < c.len() {
        if c[i].is_whitespace() {
            i += 1;
            continue;
        }
        let mut sign = None;
        if (c[i] == '+' || c[i] == '-') && !space(i + 1) {
            sign = Some(if c[i] == '+' { Mode::Exact } else { Mode::Not });
            i += 1;
        }
        // "phrase" (\" inside) or `word`.
        if c[i] == '"' || c[i] == '`' {
            let q = c[i];
            let mut j = i + 1;
            let mut s = String::new();
            let mut closed = false;
            while j < c.len() {
                if c[j] == '\\' && j + 1 < c.len() && c[j + 1] == q {
                    s.push(q);
                    j += 2;
                } else if c[j] == q && space(j + 1) {
                    closed = true;
                    j += 1;
                    break;
                } else {
                    s.push(c[j]);
                    j += 1;
                }
            }
            if closed {
                out.push(Token { text: s, quoted: true, sign, hex: None });
                i = j;
                continue;
            }
        }
        let start = i;
        while !space(i) {
            i += 1;
        }
        let text: String = c[start..i].iter().collect();
        let hex = text.strip_prefix("x'").or_else(|| text.strip_prefix("X'")).and_then(|r| r.strip_suffix('\'')).and_then(hex_bytes);
        out.push(Token { text, quoted: false, sign, hex });
    }
    out
}

/// Parse the search box.
pub fn parse(input: &str) -> Vec<Term> {
    let toks = tokens(input);
    let n = toks.len();
    let mut out: Vec<Term> = Vec::new();
    let mut or = false;
    let mut operator = false;
    for (i, t) in toks.into_iter().enumerate() {
        let plain = !t.quoted && t.sign.is_none();
        // An operator needs a term on both sides, else it is a word.
        if plain && !operator && !out.is_empty() && i + 1 < n {
            let is_or = t.text.eq_ignore_ascii_case("or") || t.text == "|";
            if is_or || t.text.eq_ignore_ascii_case("and") || t.text == "&" {
                or = is_or;
                operator = true;
                continue;
            }
        }
        let value = if let Some(b) = t.hex {
            Value::Bytes(b)
        } else if !t.quoted && t.text.eq_ignore_ascii_case("null") {
            Value::Null
        } else if t.text.is_empty() && t.sign.is_none() {
            continue;
        } else {
            Value::Text(t.text)
        };
        out.push(Term { or, mode: t.sign.unwrap_or(Mode::Contains), value });
        or = false;
        operator = false;
    }
    out
}

/// Data type group, for the type filter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TypeGroup {
    Text,
    Number,
    DateTime,
    Binary,
    Other,
}

impl TypeGroup {
    pub const ALL: [TypeGroup; 5] = [TypeGroup::Text, TypeGroup::Number, TypeGroup::DateTime, TypeGroup::Binary, TypeGroup::Other];

    pub fn label(self) -> &'static str {
        match self {
            TypeGroup::Text => "Text (char, text, enum, set, json)",
            TypeGroup::Number => "Numbers",
            TypeGroup::DateTime => "Date and time",
            TypeGroup::Binary => "Binary (blob, binary, bit)",
            TypeGroup::Other => "Other (spatial, arrays, ...)",
        }
    }

    pub fn of(column_type: &str) -> TypeGroup {
        let t = column_type.to_ascii_lowercase();
        if t.ends_with("[]") {
            return TypeGroup::Other;
        }
        let base = t.split(['(', ' ']).next().unwrap_or("");
        let has = |w: &[&str]| w.iter().any(|w| base.contains(w));
        if has(&["geometry", "point", "polygon", "linestring", "geography"]) {
            TypeGroup::Other
        } else if has(&["blob", "binary", "bytea", "image", "rowversion"]) || base == "bit" || base == "varbit" {
            TypeGroup::Binary
        } else if has(&["date", "time", "year", "interval"]) {
            TypeGroup::DateTime
        } else if has(&["char", "text", "enum", "set", "json", "xml", "uuid", "uniqueidentifier", "clob", "name"]) {
            TypeGroup::Text
        } else if has(&["int", "dec", "numeric", "float", "double", "real", "money", "serial", "bool"]) {
            TypeGroup::Number
        } else {
            TypeGroup::Other
        }
    }
}

/// `%` + text + `%` with the LIKE wildcards of `text` taken literally.
fn like_pattern(d: Dialect, bytes: &[u8], mode: Mode) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len() + 2);
    if mode == Mode::Contains {
        out.push(b'%');
    }
    for &b in bytes {
        if matches!(b, b'%' | b'_' | b'!') || (b == b'[' && d == Dialect::SqlServer) {
            out.push(b'!');
        }
        out.push(b);
    }
    if mode == Mode::Contains {
        out.push(b'%');
    }
    out
}

fn literal(d: Dialect, s: &str) -> String {
    match d {
        Dialect::SqlServer => format!("N{}", d.quote_literal(s)),
        _ => d.quote_literal(s),
    }
}

/// The column as text.
fn as_text(d: Dialect, c: &str, group: TypeGroup) -> String {
    match d {
        Dialect::MySql => c.to_string(),
        Dialect::Postgres => format!("CAST({c} AS text)"),
        Dialect::Sqlite => format!("CAST({c} AS TEXT)"),
        Dialect::SqlServer if group == TypeGroup::DateTime => format!("CONVERT(NVARCHAR(100), {c}, 121)"),
        Dialect::SqlServer => format!("CONVERT(NVARCHAR(MAX), {c})"),
        // Character columns, CLOB included, match as they are.
        Dialect::Oracle if group == TypeGroup::Text => c.to_string(),
        Dialect::Oracle => format!("TO_CHAR({c})"),
    }
}

fn like(d: Dialect, c: &str, group: TypeGroup, text: &str, mode: Mode) -> String {
    let not = if mode == Mode::Not { "NOT " } else { "" };
    let op = if d == Dialect::Postgres { "ILIKE" } else { "LIKE" };
    let p = like_pattern(d, text.as_bytes(), mode);
    let p = literal(d, &String::from_utf8_lossy(&p));
    if d == Dialect::Oracle {
        return format!("UPPER({}) {not}LIKE UPPER({p}) ESCAPE '!'", as_text(d, c, group));
    }
    format!("{} {not}{op} {p} ESCAPE '!'", as_text(d, c, group))
}

/// A condition on binary data.
fn binary(d: Dialect, c: &str, column_type: &str, bytes: &[u8], mode: Mode) -> String {
    let bit = matches!(column_type.split(['(', ' ']).next(), Some("bit" | "varbit"));
    let number = bytes.iter().fold(0u128, |n, b| (n << 8) | *b as u128);
    let exact = |eq: String| if mode == Mode::Not { format!("NOT ({eq})") } else { eq };
    match d {
        // BIT values compare as numbers.
        Dialect::MySql if bit => exact(format!("{c} = {}", hex_literal(bytes))),
        // Compared as bytes, so any pattern works on text columns too.
        Dialect::MySql => match mode {
            Mode::Contains => format!("CAST({c} AS BINARY) LIKE {} ESCAPE '!'", hex_literal(&like_pattern(d, bytes, mode))),
            _ => exact(format!("CAST({c} AS BINARY) = {}", hex_literal(bytes))),
        },
        Dialect::Postgres if bit => exact(format!("ltrim(CAST({c} AS text), '0') = '{number:b}'")),
        Dialect::Postgres => {
            let h: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
            let v = format!("decode('{h}', 'hex')");
            match mode {
                Mode::Contains => format!("position({v} in {c}) > 0"),
                _ => exact(format!("{c} = {v}")),
            }
        }
        Dialect::Sqlite => match mode {
            Mode::Contains => format!("instr({c}, {}) > 0", hex_literal(bytes)),
            _ => exact(format!("{c} = {}", hex_literal(bytes))),
        },
        Dialect::Oracle => {
            let h: String = bytes.iter().map(|b| format!("{b:02X}")).collect();
            let blob = column_type.starts_with("blob");
            match mode {
                Mode::Contains if blob => format!("DBMS_LOB.INSTR({c}, HEXTORAW('{h}')) > 0"),
                Mode::Contains => format!("INSTR(RAWTOHEX({c}), '{h}') > 0"),
                _ if blob => exact(format!("DBMS_LOB.COMPARE({c}, TO_BLOB(HEXTORAW('{h}'))) = 0")),
                _ => exact(format!("{c} = HEXTORAW('{h}')")),
            }
        }
        Dialect::SqlServer if bit => exact(format!("{c} = {number}")),
        Dialect::SqlServer => {
            let h: String = bytes.iter().map(|b| format!("{b:02X}")).collect();
            match mode {
                Mode::Contains => format!("CHARINDEX(0x{h}, CONVERT(VARBINARY(MAX), {c})) > 0"),
                _ => exact(format!("CONVERT(VARBINARY(MAX), {c}) = 0x{h}")),
            }
        }
    }
}

/// One term against one column; `None` = it can never match this type.
fn term_sql(d: Dialect, c: &str, col: &ColumnInfo, t: &Term) -> Option<String> {
    let group = TypeGroup::of(&col.column_type);
    let ty = col.column_type.to_ascii_lowercase();
    match &t.value {
        Value::Null if t.mode == Mode::Not => Some(format!("{c} IS NOT NULL")),
        Value::Null => Some(format!("{c} IS NULL")),
        Value::Bytes(b) if group == TypeGroup::Binary || d == Dialect::MySql => Some(binary(d, c, &ty, b, t.mode)),
        Value::Bytes(b) => std::str::from_utf8(b).ok().map(|s| like(d, c, group, s, t.mode)),
        Value::Text(s) if group == TypeGroup::Binary && d != Dialect::MySql => {
            if ty.starts_with("bit") || ty.starts_with("varbit") {
                Some(like(d, c, group, s, t.mode))
            } else {
                Some(binary(d, c, &ty, s.as_bytes(), t.mode))
            }
        }
        Value::Text(s) => Some(like(d, c, group, s, t.mode)),
    }
}

/// The whole expression against one column.
fn column_sql(d: Dialect, col: &ColumnInfo, p: &Pattern) -> Option<String> {
    let c = d.quote_ident(&col.name);
    let group = TypeGroup::of(&col.column_type);
    match p {
        Pattern::Regex(r) => match d {
            Dialect::MySql if group == TypeGroup::Binary => Some(format!("CONVERT({c} USING utf8mb4) REGEXP {}", literal(d, r))),
            Dialect::MySql => Some(format!("{c} REGEXP {}", literal(d, r))),
            Dialect::Postgres if group == TypeGroup::Binary => None,
            Dialect::Postgres => Some(format!("CAST({c} AS text) ~* {}", literal(d, r))),
            Dialect::Oracle if group == TypeGroup::Binary => None,
            Dialect::Oracle => Some(format!("REGEXP_LIKE({}, {}, 'i')", as_text(d, &c, group), literal(d, r))),
            // Evaluated by us.
            _ => None,
        },
        Pattern::Terms(terms) => {
            let mut out = String::new();
            for t in terms {
                let s = term_sql(d, &c, col, t).unwrap_or_else(|| "1 = 0".into());
                out = if out.is_empty() { s } else { format!("({out} {} {s})", if t.or { "OR" } else { "AND" }) };
            }
            (!out.is_empty()).then_some(out)
        }
    }
}

/// Where to search. Empty lists mean everything.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Scope {
    pub databases: Vec<String>,
    /// (database, table)
    pub tables: Vec<(String, String)>,
    /// Column names, within the chosen tables.
    pub columns: Vec<String>,
    /// Data type groups that are not searched.
    pub skip_types: Vec<TypeGroup>,
}

/// A table to search.
#[derive(Debug, Clone, PartialEq)]
pub struct Target {
    pub database: String,
    pub table: String,
    /// All columns of the table.
    pub columns: Vec<ColumnInfo>,
    /// Indexes of the columns to search.
    pub search: Vec<usize>,
}

fn is_system(d: Dialect, db: &str) -> bool {
    meta::is_system_schema(db)
        || (d == Dialect::SqlServer && ["master", "model", "msdb", "tempdb"].contains(&db))
        || (d == Dialect::Oracle && meta::is_oracle_system(db))
}

/// The tables and columns a search visits.
pub async fn plan(conn: &mut Connection, scope: &Scope) -> Result<Vec<Target>> {
    let d = conn.dialect();
    let databases: Vec<String> = if !scope.databases.is_empty() {
        scope.databases.clone()
    } else if !scope.tables.is_empty() {
        let mut v: Vec<String> = scope.tables.iter().map(|t| t.0.clone()).collect();
        v.dedup();
        v
    } else {
        conn.list_databases().await?.into_iter().map(|d| d.name).filter(|n| !is_system(d, n)).collect()
    };
    let mut out = Vec::new();
    for db in databases {
        // One database we may not read must not end the whole search.
        let Ok(objects) = conn.list_objects(&db).await else { continue };
        let mut columns = conn.all_columns(&db).await.unwrap_or_default();
        for t in objects.tables {
            if !scope.tables.is_empty() && !scope.tables.iter().any(|(x, y)| *x == db && *y == t.name) {
                continue;
            }
            let Some(columns) = columns.remove(&t.name) else { continue };
            let search: Vec<usize> = (0..columns.len())
                .filter(|&i| scope.columns.is_empty() || scope.columns.contains(&columns[i].name))
                .filter(|&i| !scope.skip_types.contains(&TypeGroup::of(&columns[i].column_type)))
                .collect();
            if !search.is_empty() {
                out.push(Target { database: db.clone(), table: t.name, columns, search });
            }
        }
    }
    Ok(out)
}

/// A found row.
#[derive(Debug, Clone, PartialEq)]
pub struct FoundRow {
    /// Values of all columns, in the order of [`Target::columns`].
    pub values: Vec<Cell>,
    /// Indexes of the columns that matched.
    pub matched: Vec<usize>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct TableHits {
    pub rows: Vec<FoundRow>,
    /// Condition that selects the found rows; `None` when the expression
    /// could not be sent to the server.
    pub where_sql: Option<String>,
    /// More rows matched than were kept.
    pub truncated: bool,
}

fn regex_hit(re: &regex::Regex, c: &Cell) -> bool {
    !c.is_null() && re.is_match(&c.display())
}

/// Search one table.
pub async fn search_table(conn: &mut Connection, t: &Target, p: &Pattern, limit: usize, cancel: &CancelToken) -> Result<TableHits> {
    let d = conn.dialect();
    let local = match p {
        Pattern::Regex(r) if matches!(d, Dialect::Sqlite | Dialect::SqlServer) => {
            Some(regex::RegexBuilder::new(r).case_insensitive(true).build().map_err(|e| Error::invalid(e.to_string()))?)
        }
        _ => None,
    };
    let conds: Vec<(usize, String)> = t.search.iter().filter_map(|&i| column_sql(d, &t.columns[i], p).map(|s| (i, s))).collect();
    if conds.is_empty() && local.is_none() {
        return Ok(TableHits::default());
    }
    let table = d.qualified(&t.database, &t.table);
    let where_sql = local.is_none().then(|| conds.iter().map(|c| format!("({})", c.1)).collect::<Vec<_>>().join(" OR "));
    let flags: String = conds.iter().map(|(i, c)| format!("CASE WHEN {c} THEN 1 ELSE 0 END AS sv_m{i}, ")).collect();
    let keep = if local.is_some() { SCAN_LIMIT } else { limit + 1 };
    let filter = where_sql.as_ref().map(|w| format!(" WHERE {w}")).unwrap_or_default();
    let flags = if local.is_some() { String::new() } else { flags };
    let sql = match d {
        Dialect::SqlServer => format!("SELECT TOP ({keep}) {flags}t.* FROM {table} AS t{filter}"),
        Dialect::Oracle => format!("SELECT {flags}t.* FROM {table} t{filter} FETCH FIRST {keep} ROWS ONLY"),
        _ => format!("SELECT {flags}t.* FROM {table} AS t{filter} LIMIT {keep}"),
    };
    let opts = ExecOptions { row_limit: 0, stop_on_error: true, read_only: true };
    let out = conn.execute_script(&sql, &opts, cancel, |_, _| {}).await;
    let first = out.into_iter().next().ok_or_else(|| Error::invalid("The server returned nothing"))?;
    if let Some(e) = first.error {
        return Err(Error::invalid(e));
    }
    let rs = first.result_sets.into_iter().next().unwrap_or_default();
    let mut hits = TableHits { where_sql, ..Default::default() };
    let flagged = if local.is_some() { 0 } else { conds.len() };
    hits.truncated = local.is_some() && rs.rows.len() >= SCAN_LIMIT;
    for mut row in rs.rows {
        let values = row.split_off(flagged);
        let matched: Vec<usize> = match &local {
            Some(re) => t.search.iter().copied().filter(|&i| values.get(i).is_some_and(|c| regex_hit(re, c))).collect(),
            None => conds.iter().zip(&row).filter(|(_, f)| f.display() == "1").map(|((i, _), _)| *i).collect(),
        };
        if matched.is_empty() {
            continue;
        }
        if hits.rows.len() >= limit {
            hits.truncated = true;
            break;
        }
        hits.rows.push(FoundRow { values, matched });
    }
    Ok(hits)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn term(or: bool, mode: Mode, s: &str) -> Term {
        Term { or, mode, value: Value::Text(s.into()) }
    }

    fn col(ty: &str) -> ColumnInfo {
        ColumnInfo {
            name: "c".into(),
            ordinal: 1,
            column_type: ty.into(),
            data_type: ty.into(),
            nullable: true,
            key: String::new(),
            default: None,
            extra: String::new(),
            comment: String::new(),
            charset: String::new(),
            collation: String::new(),
            generation_expression: String::new(),
        }
    }

    #[test]
    fn operators() {
        use Mode::*;
        let and = vec![term(false, Contains, "snow"), term(false, Contains, "leopard")];
        for s in ["snow leopard", "snow AND leopard", "snow & leopard", "snow and  leopard"] {
            assert_eq!(parse(s), and, "{s}");
        }
        for s in ["snow OR leopard", "snow | leopard"] {
            assert_eq!(parse(s), vec![term(false, Contains, "snow"), term(true, Contains, "leopard")], "{s}");
        }
        assert_eq!(parse("\"snow leopard\""), vec![term(false, Contains, "snow leopard")]);
        assert_eq!(parse("+mysql -\"a b\""), vec![term(false, Exact, "mysql"), term(false, Not, "a b")]);
        assert_eq!(parse("+ lion"), vec![term(false, Contains, "+"), term(false, Contains, "lion")]);
        assert_eq!(parse("\"&\" OR \"|\""), vec![term(false, Contains, "&"), term(true, Contains, "|")]);
        assert_eq!(parse("\"say \\\" x\""), vec![term(false, Contains, "say \" x")]);
        // An operator without both sides is a word.
        assert_eq!(parse("or"), vec![term(false, Contains, "or")]);
        assert_eq!(parse("hand foot").len(), 2);
        assert_eq!(parse("it's"), vec![term(false, Contains, "it's")]);
        assert!(parse("   ").is_empty());
    }

    #[test]
    fn null_and_hex() {
        let t = parse("null OR -NULL OR +Null OR `NULL` OR \"NULL\"");
        assert_eq!(t[0].value, Value::Null);
        assert_eq!((t[1].mode, &t[1].value), (Mode::Not, &Value::Null));
        assert_eq!(t[2].value, Value::Null);
        assert_eq!(t[3].value, Value::Text("NULL".into()));
        assert_eq!(t[4].value, Value::Text("NULL".into()));
        assert_eq!(parse("x'4a6F'")[0].value, Value::Bytes(vec![0x4a, 0x6f]));
        assert_eq!(parse("x'1'")[0].value, Value::Bytes(vec![1]));
        assert_eq!(parse("x'STU'")[0].value, Value::Text("x'STU'".into()));
    }

    #[test]
    fn sql_is_escaped_and_left_to_right() {
        let p = Pattern::new("a% OR b'_ c", false).unwrap();
        let s = column_sql(Dialect::MySql, &col("varchar(10)"), &p).unwrap();
        assert_eq!(s, "((`c` LIKE '%a!%%' ESCAPE '!' OR `c` LIKE '%b''!_%' ESCAPE '!') AND `c` LIKE '%c%' ESCAPE '!')");
        let p = Pattern::new("-x", false).unwrap();
        assert_eq!(column_sql(Dialect::Postgres, &col("integer"), &p).unwrap(), "CAST(\"c\" AS text) NOT ILIKE 'x' ESCAPE '!'");
        let p = Pattern::new("[a", false).unwrap();
        assert!(column_sql(Dialect::SqlServer, &col("nvarchar"), &p).unwrap().ends_with("LIKE N'%![a%' ESCAPE '!'"));
        assert!(Pattern::new("", false).is_err());
    }

    #[test]
    fn type_groups() {
        for (t, g) in [
            ("varchar(10)", TypeGroup::Text),
            ("enum('a')", TypeGroup::Text),
            ("varbinary(4)", TypeGroup::Binary),
            ("bit(1)", TypeGroup::Binary),
            ("bytea", TypeGroup::Binary),
            ("int unsigned", TypeGroup::Number),
            ("interval", TypeGroup::DateTime),
            ("datetime2", TypeGroup::DateTime),
            ("timestamp without time zone", TypeGroup::DateTime),
            ("point", TypeGroup::Other),
            ("text[]", TypeGroup::Other),
        ] {
            assert_eq!(TypeGroup::of(t), g, "{t}");
        }
    }
}
