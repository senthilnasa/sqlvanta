//! Pure SQL generation for the visual query builder.
//!
//! The generator only knows about a [`QuerySpec`] and a [`Dialect`]; it has no
//! UI or database dependencies so every dialect can be unit tested.

use crate::i18n::tr;
use serde::{Deserialize, Serialize};
use sqlvanta_core::engine::Dialect;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum JoinKind {
    #[default]
    Inner,
    Left,
    Right,
    Full,
}

impl JoinKind {
    pub const ALL: [JoinKind; 4] = [JoinKind::Inner, JoinKind::Left, JoinKind::Right, JoinKind::Full];

    pub fn keyword(self) -> &'static str {
        match self {
            JoinKind::Inner => "INNER JOIN",
            JoinKind::Left => "LEFT JOIN",
            JoinKind::Right => "RIGHT JOIN",
            JoinKind::Full => "FULL JOIN",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            JoinKind::Inner => "INNER",
            JoinKind::Left => "LEFT",
            JoinKind::Right => "RIGHT",
            JoinKind::Full => "FULL",
        }
    }

    /// Whether the engine can run this kind of join. SQLite only gets INNER
    /// and LEFT (RIGHT/FULL need SQLite 3.39+), MySQL has no FULL JOIN.
    pub fn supported(self, d: Dialect) -> bool {
        match (self, d) {
            (JoinKind::Inner | JoinKind::Left, _) => true,
            (JoinKind::Right, Dialect::Sqlite) => false,
            (JoinKind::Right, _) => true,
            (JoinKind::Full, Dialect::Postgres | Dialect::SqlServer | Dialect::Oracle) => true,
            (JoinKind::Full, _) => false,
        }
    }

    /// The same join seen from the other table.
    pub fn flipped(self) -> JoinKind {
        match self {
            JoinKind::Left => JoinKind::Right,
            JoinKind::Right => JoinKind::Left,
            k => k,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Agg {
    #[default]
    None,
    Count,
    CountDistinct,
    Sum,
    Avg,
    Min,
    Max,
    GroupConcat,
    StdDev,
    Variance,
}

impl Agg {
    pub const ALL: [Agg; 10] =
        [Agg::None, Agg::Count, Agg::CountDistinct, Agg::Sum, Agg::Avg, Agg::Min, Agg::Max, Agg::GroupConcat, Agg::StdDev, Agg::Variance];
    pub fn label(self) -> &'static str {
        match self {
            Agg::None => "—",
            Agg::Count => "COUNT",
            Agg::CountDistinct => "COUNT DISTINCT",
            Agg::Sum => "SUM",
            Agg::Avg => "AVG",
            Agg::Min => "MIN",
            Agg::Max => "MAX",
            Agg::GroupConcat => "GROUP_CONCAT",
            Agg::StdDev => "STDDEV",
            Agg::Variance => "VARIANCE",
        }
    }
    pub fn supported(self, d: Dialect) -> bool {
        !(matches!(self, Agg::StdDev | Agg::Variance) && d == Dialect::Sqlite)
    }
    /// The aggregate of `x` in the engine's spelling.
    fn apply(self, d: Dialect, x: &str) -> String {
        match (self, d) {
            (Agg::None, _) => x.to_string(),
            (Agg::CountDistinct, _) => format!("COUNT(DISTINCT {x})"),
            (Agg::GroupConcat, Dialect::Postgres) => format!("STRING_AGG(CAST({x} AS text), ',')"),
            (Agg::GroupConcat, Dialect::SqlServer) => format!("STRING_AGG({x}, ',')"),
            (Agg::GroupConcat, Dialect::Oracle) => format!("LISTAGG({x}, ',') WITHIN GROUP (ORDER BY {x})"),
            (Agg::StdDev, Dialect::SqlServer) => format!("STDEV({x})"),
            (Agg::Variance, Dialect::SqlServer) => format!("VAR({x})"),
            (a, _) => format!("{}({x})", a.label()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum SortDir {
    #[default]
    None,
    Asc,
    Desc,
}

impl SortDir {
    pub const ALL: [SortDir; 3] = [SortDir::None, SortDir::Asc, SortDir::Desc];
    pub fn label(self) -> &'static str {
        match self {
            SortDir::None => "—",
            SortDir::Asc => "ASC",
            SortDir::Desc => "DESC",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableRef {
    pub db: String,
    pub table: String,
    pub alias: String,
}

/// Join between two tables (indexes into [`QuerySpec::tables`]). `pairs` are
/// (column of `a`, column of `b`); `kind` reads "a KIND JOIN b".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JoinSpec {
    pub a: usize,
    pub b: usize,
    pub kind: JoinKind,
    pub pairs: Vec<(String, String)>,
}

/// One column of the query grid.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SelectItem {
    pub table: usize,
    /// Column name, or `*` (for `COUNT(*)`).
    pub column: String,
    /// An expression typed by the user, used instead of the column.
    pub expr: String,
    pub alias: String,
    /// Listed in the output.
    pub show: bool,
    pub agg: Agg,
    pub sort: SortDir,
    /// Position among the ORDER BY items (lower first).
    pub sort_order: u32,
    pub group: bool,
    /// Filters by row: the same row across columns is ANDed, rows are ORed.
    pub criteria: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuerySpec {
    pub dialect: Dialect,
    pub tables: Vec<TableRef>,
    pub joins: Vec<JoinSpec>,
    pub select: Vec<SelectItem>,
    pub distinct: bool,
    pub limit: Option<u64>,
    pub offset: Option<u64>,
    /// Write the database (schema) before table names.
    pub qualify: bool,
    /// Quote every name, not only those that need it.
    pub quote_all: bool,
}

impl QuerySpec {
    pub fn new(dialect: Dialect) -> Self {
        Self {
            dialect,
            tables: Vec::new(),
            joins: Vec::new(),
            select: Vec::new(),
            distinct: false,
            limit: None,
            offset: None,
            qualify: true,
            quote_all: true,
        }
    }
}

/// True for plain decimal numbers that can be written without quotes.
pub fn is_plain_number(v: &str) -> bool {
    let v = v.trim();
    if v.is_empty() || !v.chars().all(|c| c.is_ascii_digit() || matches!(c, '.' | '-' | 'e' | 'E' | '+')) {
        return false;
    }
    if v.starts_with('+') || v.parse::<f64>().map(|f| !f.is_finite()).unwrap_or(true) {
        return false;
    }
    // "007" is an identifier-like string, not a number.
    let digits = v.trim_start_matches('-');
    !(digits.len() > 1 && digits.starts_with('0') && digits.as_bytes()[1].is_ascii_digit())
}

/// A value as an SQL literal: numbers as they are, everything else quoted.
pub fn literal(d: Dialect, v: &str) -> String {
    if is_plain_number(v) {
        v.trim().to_string()
    } else {
        d.text_literal(v)
    }
}

/// Words that must stay quoted when names are quoted only as needed.
const RESERVED: &str = " add all alter and any as asc between by case check column constraint create cross current \
    database default delete desc distinct drop else end exists false for foreign from full group having in index \
    inner insert interval into is join key left like limit lock not null offset on or order outer primary references \
    right select set table then to top true union unique update user using values view when where with ";

fn quote(spec: &QuerySpec, name: &str) -> String {
    // Unquoted names fold to lower case, in Oracle to upper case.
    let upper = spec.dialect == Dialect::Oracle;
    let letter = |c: char| if upper { c.is_ascii_uppercase() } else { c.is_ascii_lowercase() || c == '_' };
    let plain = name.starts_with(letter)
        && name.chars().all(|c| letter(c) || c.is_ascii_digit() || c == '_')
        && !RESERVED.contains(&format!(" {} ", name.to_ascii_lowercase()));
    if !spec.quote_all && plain {
        name.to_string()
    } else {
        spec.dialect.quote_ident(name)
    }
}

fn col_ref(spec: &QuerySpec, table: usize, column: &str) -> String {
    if column == "*" {
        return "*".into();
    }
    match spec.tables.get(table) {
        Some(t) => format!("{}.{}", quote(spec, &t.alias), quote(spec, column)),
        None => quote(spec, column),
    }
}

/// The column or expression of a grid column, aggregated.
fn item_expr(spec: &QuerySpec, s: &SelectItem) -> String {
    let base = match s.expr.trim() {
        "" => col_ref(spec, s.table, &s.column),
        e => e.to_string(),
    };
    s.agg.apply(spec.dialect, &base)
}

/// Comparison operators a criterion may start with.
const OPERATORS: [&str; 16] =
    ["=", "<>", "!=", "<", ">", "LIKE ", "NOT ", "IN ", "IN(", "BETWEEN ", "IS ", "REGEXP ", "RLIKE ", "ILIKE ", "~", "SOUNDS "];

/// A criterion typed in the grid. Text starting with an operator is SQL; any
/// other value means "equals this value".
pub fn condition(d: Dialect, lhs: &str, text: &str) -> String {
    let text = text.trim();
    let upper = text.to_ascii_uppercase();
    if OPERATORS.iter().any(|o| upper.starts_with(o)) {
        format!("{lhs} {text}")
    } else {
        format!("{lhs} = {}", literal(d, text))
    }
}

fn table_sql(spec: &QuerySpec, t: &TableRef) -> String {
    let d = spec.dialect;
    let q = if !spec.qualify {
        quote(spec, &t.table)
    } else if spec.quote_all || d == Dialect::SqlServer {
        d.qualified(&t.db, &t.table)
    } else {
        format!("{}.{}", quote(spec, &t.db), quote(spec, &t.table))
    };
    if t.alias.is_empty() || (!spec.qualify && !spec.quote_all && t.alias == t.table) {
        q
    } else {
        // Oracle takes no `AS` before a table alias.
        let as_ = if d == Dialect::Oracle { "" } else { "AS " };
        format!("{q} {as_}{}", quote(spec, &t.alias))
    }
}

/// Problems that would make the generated SQL invalid or surprising.
pub fn warnings(spec: &QuerySpec) -> Vec<String> {
    let mut w = Vec::new();
    for (i, t) in spec.tables.iter().enumerate() {
        if t.alias.trim().is_empty() {
            w.push(tr!("Table {table} has no alias", table = t.table));
        }
        if spec.tables[..i].iter().any(|o| o.alias == t.alias) {
            w.push(tr!("Alias \"{alias}\" is used twice", alias = t.alias));
        }
    }
    for j in &spec.joins {
        if j.pairs.is_empty() && j.a != j.b {
            w.push(tr("A join has no column pair").into());
        }
    }
    let filtered = |agg: bool| -> std::collections::BTreeSet<usize> {
        spec.select
            .iter()
            .filter(|s| (s.agg != Agg::None) == agg)
            .flat_map(|s| s.criteria.iter().enumerate().filter(|c| !c.1.trim().is_empty()).map(|c| c.0))
            .collect()
    };
    let (rows, grouped) = (filtered(false), filtered(true));
    if !grouped.is_empty() && rows.union(&grouped).count() > 1 && !rows.is_empty() {
        w.push("OR rows mixing plain and aggregated columns are applied to WHERE and HAVING separately".into());
    }
    w
}

/// The WHERE (or HAVING) text of the criteria rows.
fn filter(spec: &QuerySpec, aggregated: bool) -> String {
    let items: Vec<&SelectItem> = spec.select.iter().filter(|s| (s.agg != Agg::None) == aggregated).collect();
    let rows = items.iter().map(|s| s.criteria.len()).max().unwrap_or(0);
    let groups: Vec<Vec<String>> = (0..rows)
        .map(|r| {
            items
                .iter()
                .filter_map(|s| {
                    let c = s.criteria.get(r).filter(|c| !c.trim().is_empty())?;
                    Some(condition(spec.dialect, &item_expr(spec, s), c))
                })
                .collect::<Vec<_>>()
        })
        .filter(|g| !g.is_empty())
        .collect();
    let many = groups.len() > 1;
    groups
        .into_iter()
        .map(|g| if many && g.len() > 1 { format!("({})", g.join(" AND ")) } else { g.join(" AND ") })
        .collect::<Vec<_>>()
        .join(" OR ")
}

/// Build the SELECT statement. Returns an empty string when no table is used.
pub fn generate(spec: &QuerySpec) -> String {
    let d = spec.dialect;
    if spec.tables.is_empty() {
        return String::new();
    }
    let has_limit = spec.limit.is_some();
    let offset = spec.offset.filter(|&o| o > 0);
    let sqlserver = d == Dialect::SqlServer;
    // SQL Server: TOP when there is no offset, OFFSET/FETCH otherwise.
    let top = sqlserver && has_limit && offset.is_none();

    // SELECT list
    let mut head = String::from("SELECT");
    if spec.distinct {
        head.push_str(" DISTINCT");
    }
    if top {
        head.push_str(&format!(" TOP ({})", spec.limit.unwrap_or(0)));
    }
    let items: Vec<String> = spec
        .select
        .iter()
        .filter(|s| s.show)
        .map(|s| {
            let e = item_expr(spec, s);
            let alias = s.alias.trim();
            if alias.is_empty() || (s.agg == Agg::None && s.expr.is_empty() && alias == s.column) {
                e
            } else {
                format!("{e} AS {}", quote(spec, alias))
            }
        })
        .collect();
    let mut sql = String::new();
    if items.is_empty() {
        sql.push_str(&format!("{head} *"));
    } else {
        sql.push_str(&head);
        sql.push('\n');
        sql.push_str(&items.iter().map(|i| format!("  {i}")).collect::<Vec<_>>().join(",\n"));
    }

    // FROM + joins
    sql.push_str("\nFROM ");
    sql.push_str(&table_sql(spec, &spec.tables[0]));
    for i in 1..spec.tables.len() {
        let t = &spec.tables[i];
        // Joins that attach table i to tables placed before it.
        let mine: Vec<&JoinSpec> = spec.joins.iter().filter(|j| j.a != j.b && j.a.max(j.b) == i && j.a.min(j.b) < i).collect();
        match mine.first() {
            None => {
                sql.push_str(&format!("\nCROSS JOIN {}", table_sql(spec, t)));
            }
            Some(first) => {
                let kind = if first.b == i { first.kind } else { first.kind.flipped() };
                let mut conds = Vec::new();
                for j in &mine {
                    for (ca, cb) in &j.pairs {
                        conds.push(format!("{} = {}", col_ref(spec, j.a, ca), col_ref(spec, j.b, cb)));
                    }
                }
                let on = if conds.is_empty() { "1 = 1".to_string() } else { conds.join(" AND ") };
                sql.push_str(&format!("\n{} {} ON {on}", kind.keyword(), table_sql(spec, t)));
            }
        }
    }

    let wheres = filter(spec, false);
    if !wheres.is_empty() {
        sql.push_str(&format!("\nWHERE {wheres}"));
    }

    // GROUP BY: flagged columns, plus every plain column when aggregates are used.
    let any_agg = spec.select.iter().any(|s| s.agg != Agg::None);
    let mut groups: Vec<String> = Vec::new();
    for s in &spec.select {
        if s.agg == Agg::None && s.column != "*" && (s.group || (any_agg && s.show)) {
            let e = item_expr(spec, s);
            if !groups.contains(&e) {
                groups.push(e);
            }
        }
    }
    if !groups.is_empty() {
        sql.push_str(&format!("\nGROUP BY {}", groups.join(", ")));
    }

    let having = filter(spec, true);
    if !having.is_empty() {
        sql.push_str(&format!("\nHAVING {having}"));
    }
    // ORDER BY
    let mut order: Vec<(u32, usize, String)> = spec
        .select
        .iter()
        .enumerate()
        .filter(|(_, s)| s.sort != SortDir::None)
        .map(|(i, s)| {
            let dir = if s.sort == SortDir::Desc { "DESC" } else { "ASC" };
            (s.sort_order, i, format!("{} {dir}", item_expr(spec, s)))
        })
        .collect();
    order.sort();
    let mut order_sql: Vec<String> = order.into_iter().map(|(_, _, e)| e).collect();

    // LIMIT / OFFSET
    let mut tail = String::new();
    match d {
        Dialect::SqlServer => {
            if !top && (has_limit || offset.is_some()) {
                if order_sql.is_empty() {
                    order_sql.push("(SELECT NULL)".into());
                }
                tail = format!("\nOFFSET {} ROWS", offset.unwrap_or(0));
                if let Some(l) = spec.limit {
                    tail.push_str(&format!(" FETCH NEXT {l} ROWS ONLY"));
                }
            }
        }
        Dialect::MySql => match (spec.limit, offset) {
            (Some(l), Some(o)) => tail = format!("\nLIMIT {l} OFFSET {o}"),
            (Some(l), None) => tail = format!("\nLIMIT {l}"),
            (None, Some(o)) => tail = format!("\nLIMIT 18446744073709551615 OFFSET {o}"),
            _ => {}
        },
        Dialect::Postgres => match (spec.limit, offset) {
            (Some(l), Some(o)) => tail = format!("\nLIMIT {l} OFFSET {o}"),
            (Some(l), None) => tail = format!("\nLIMIT {l}"),
            (None, Some(o)) => tail = format!("\nOFFSET {o}"),
            _ => {}
        },
        Dialect::Oracle => {
            if let Some(o) = offset {
                tail = format!("\nOFFSET {o} ROWS");
            }
            if let Some(l) = spec.limit {
                let which = if offset.is_some() { "NEXT" } else { "FIRST" };
                tail.push_str(&format!("\nFETCH {which} {l} ROWS ONLY"));
            }
        }
        Dialect::Sqlite => match (spec.limit, offset) {
            (Some(l), Some(o)) => tail = format!("\nLIMIT {l} OFFSET {o}"),
            (Some(l), None) => tail = format!("\nLIMIT {l}"),
            (None, Some(o)) => tail = format!("\nLIMIT -1 OFFSET {o}"),
            _ => {}
        },
    }
    if !order_sql.is_empty() {
        sql.push_str(&format!("\nORDER BY {}", order_sql.join(", ")));
    }
    sql.push_str(&tail);
    sql
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(db: &str, table: &str, alias: &str) -> TableRef {
        TableRef { db: db.into(), table: table.into(), alias: alias.into() }
    }

    fn sel(table: usize, column: &str) -> SelectItem {
        SelectItem { table, column: column.into(), show: true, ..Default::default() }
    }

    fn base(d: Dialect) -> QuerySpec {
        let mut s = QuerySpec::new(d);
        s.tables = vec![t("shop", "users", "u"), t("shop", "teams", "t")];
        s.joins = vec![JoinSpec { a: 0, b: 1, kind: JoinKind::Inner, pairs: vec![("team_id".into(), "id".into())] }];
        s.select = vec![sel(0, "name"), sel(1, "name")];
        s.select[1].alias = "team".into();
        s
    }

    #[test]
    fn empty_spec() {
        assert_eq!(generate(&QuerySpec::new(Dialect::MySql)), "");
    }

    #[test]
    fn select_star_without_columns() {
        let mut s = QuerySpec::new(Dialect::Sqlite);
        s.tables = vec![t("main", "users", "users")];
        assert_eq!(generate(&s), "SELECT *\nFROM \"main\".\"users\" AS \"users\"");
    }

    #[test]
    fn mysql_join() {
        let sql = generate(&base(Dialect::MySql));
        assert_eq!(
            sql,
            "SELECT\n  `u`.`name`,\n  `t`.`name` AS `team`\nFROM `shop`.`users` AS `u`\nINNER JOIN `shop`.`teams` AS `t` ON `u`.`team_id` = `t`.`id`"
        );
    }

    #[test]
    fn oracle_aliases_and_paging() {
        let mut s = base(Dialect::Oracle);
        (s.limit, s.offset) = (Some(10), Some(5));
        let sql = generate(&s);
        assert!(sql.contains("\"shop\".\"users\" \"u\""), "{sql}");
        assert!(sql.ends_with("\nOFFSET 5 ROWS\nFETCH NEXT 10 ROWS ONLY"), "{sql}");
    }

    #[test]
    fn postgres_and_sqlite_quote_with_double_quotes() {
        for d in [Dialect::Postgres, Dialect::Sqlite] {
            let sql = generate(&base(d));
            assert!(sql.contains("\"shop\".\"users\" AS \"u\""), "{sql}");
            assert!(sql.contains("\"u\".\"team_id\" = \"t\".\"id\""), "{sql}");
        }
    }

    #[test]
    fn sqlserver_brackets() {
        let sql = generate(&base(Dialect::SqlServer));
        assert!(sql.contains("[shop].[dbo].[users] AS [u]"), "{sql}");
        assert!(sql.contains("[u].[team_id] = [t].[id]"), "{sql}");
    }

    #[test]
    fn quotes_in_identifiers_are_escaped() {
        let mut s = QuerySpec::new(Dialect::MySql);
        s.tables = vec![t("d`b", "a`b", "x")];
        s.select = vec![sel(0, "c`d")];
        let sql = generate(&s);
        assert!(sql.contains("`d``b`.`a``b`"), "{sql}");
        assert!(sql.contains("`x`.`c``d`"), "{sql}");
        s.dialect = Dialect::SqlServer;
        s.select = vec![sel(0, "c]d")];
        assert!(generate(&s).contains("[c]]d]"));
    }

    #[test]
    fn join_kinds_and_flipping() {
        let mut s = base(Dialect::Postgres);
        s.joins[0].kind = JoinKind::Left;
        assert!(generate(&s).contains("\nLEFT JOIN"));
        // The join is defined from the later table: LEFT becomes RIGHT.
        s.joins[0] = JoinSpec { a: 1, b: 0, kind: JoinKind::Left, pairs: vec![("id".into(), "team_id".into())] };
        let sql = generate(&s);
        assert!(sql.contains("\nRIGHT JOIN \"shop\".\"teams\" AS \"t\" ON \"t\".\"id\" = \"u\".\"team_id\""), "{sql}");
        s.joins[0].kind = JoinKind::Full;
        s.joins[0].a = 0;
        s.joins[0].b = 1;
        assert!(generate(&s).contains("\nFULL JOIN"));
    }

    #[test]
    fn join_support_per_dialect() {
        assert!(JoinKind::Left.supported(Dialect::Sqlite));
        assert!(!JoinKind::Right.supported(Dialect::Sqlite));
        assert!(!JoinKind::Full.supported(Dialect::Sqlite));
        assert!(JoinKind::Right.supported(Dialect::MySql));
        assert!(!JoinKind::Full.supported(Dialect::MySql));
        assert!(JoinKind::Full.supported(Dialect::Postgres));
        assert!(JoinKind::Full.supported(Dialect::SqlServer));
    }

    #[test]
    fn cross_join_and_multiple_pairs() {
        let mut s = base(Dialect::MySql);
        s.joins.clear();
        assert!(generate(&s).contains("\nCROSS JOIN `shop`.`teams` AS `t`"));
        s.joins.push(JoinSpec { a: 0, b: 1, kind: JoinKind::Inner, pairs: vec![("a".into(), "b".into()), ("c".into(), "d".into())] });
        assert!(generate(&s).contains("ON `u`.`a` = `t`.`b` AND `u`.`c` = `t`.`d`"));
        s.joins[0].pairs.clear();
        assert!(generate(&s).contains("ON 1 = 1"));
    }

    #[test]
    fn criteria_and_across_or_down() {
        let mut s = base(Dialect::MySql);
        let mut age = sel(0, "age");
        age.show = false;
        age.criteria = vec![">= 18".into(), String::new(), "BETWEEN 1 AND 9".into()];
        s.select[0].criteria = vec!["LIKE 'a%'".into(), "O'Neil".into()];
        s.select.push(age);
        let sql = generate(&s);
        assert!(
            sql.contains("\nWHERE (`u`.`name` LIKE 'a%' AND `u`.`age` >= 18) OR `u`.`name` = 'O''Neil' OR `u`.`age` BETWEEN 1 AND 9"),
            "{sql}"
        );
        // Not shown, so not in the output.
        assert!(!sql.contains("  `u`.`age`"), "{sql}");
        assert_eq!(condition(Dialect::MySql, "x", " 42 "), "x = 42");
        assert_eq!(condition(Dialect::MySql, "x", "is not null"), "x is not null");
        assert_eq!(condition(Dialect::MySql, "x", "india"), "x = 'india'");
    }
    #[test]
    fn expressions_and_engine_aggregates() {
        let mut s = base(Dialect::Postgres);
        s.select[0].expr = "UPPER(u.name)".into();
        s.select[0].alias = "n".into();
        s.select[1].agg = Agg::GroupConcat;
        let sql = generate(&s);
        assert!(sql.contains("UPPER(u.name) AS \"n\""), "{sql}");
        assert!(sql.contains("STRING_AGG(CAST(\"t\".\"name\" AS text), ',')"), "{sql}");
        assert!(sql.contains("GROUP BY UPPER(u.name)"), "{sql}");
        s.dialect = Dialect::MySql;
        s.select[1].agg = Agg::CountDistinct;
        assert!(generate(&s).contains("COUNT(DISTINCT `t`.`name`)"));
        assert!(!Agg::StdDev.supported(Dialect::Sqlite));
    }
    #[test]
    fn names_quoted_only_when_needed() {
        let mut s = base(Dialect::MySql);
        s.quote_all = false;
        s.qualify = false;
        s.tables[0] = t("shop", "Order Lines", "order");
        let sql = generate(&s);
        assert!(sql.contains("FROM `Order Lines` AS `order`\nINNER JOIN teams AS t ON `order`.team_id = t.id"), "{sql}");
    }
    #[test]
    fn number_detection() {
        for ok in ["0", "12", "-3", "1.5", "2e10", "0.5", " 42 "] {
            assert!(is_plain_number(ok), "{ok}");
        }
        for bad in ["", "abc", "007", "+1", "1,5", "NaN", "inf", "1-2", "--1", "0x10", "e"] {
            assert!(!is_plain_number(bad), "{bad}");
        }
    }

    #[test]
    fn aggregates_group_having_order() {
        let mut s = base(Dialect::Postgres);
        s.select = vec![sel(1, "name"), sel(0, "*")];
        s.select[1].agg = Agg::Count;
        s.select[1].alias = "members".into();
        s.select[1].sort = SortDir::Desc;
        s.select[1].criteria = vec!["> 3".into()];
        s.select[0].sort = SortDir::Asc;
        s.select[0].sort_order = 1;
        let sql = generate(&s);
        assert_eq!(
            sql,
            "SELECT\n  \"t\".\"name\",\n  COUNT(*) AS \"members\"\nFROM \"shop\".\"users\" AS \"u\"\nINNER JOIN \"shop\".\"teams\" AS \"t\" ON \"u\".\"team_id\" = \"t\".\"id\"\nGROUP BY \"t\".\"name\"\nHAVING COUNT(*) > 3\nORDER BY COUNT(*) DESC, \"t\".\"name\" ASC"
        );
    }

    #[test]
    fn order_uses_sort_order_then_position() {
        let mut s = base(Dialect::MySql);
        s.select[0].sort = SortDir::Asc;
        s.select[0].sort_order = 2;
        s.select[1].sort = SortDir::Desc;
        s.select[1].sort_order = 1;
        assert!(generate(&s).ends_with("ORDER BY `t`.`name` DESC, `u`.`name` ASC"));
    }

    #[test]
    fn explicit_group_flag_without_aggregates() {
        let mut s = base(Dialect::MySql);
        s.select[0].group = true;
        assert!(generate(&s).contains("\nGROUP BY `u`.`name`"));
        s.select[0].group = false;
        assert!(!generate(&s).contains("GROUP BY"));
    }

    #[test]
    fn aggregate_with_column() {
        let mut s = base(Dialect::MySql);
        s.select = vec![sel(0, "age")];
        s.select[0].agg = Agg::Avg;
        let sql = generate(&s);
        assert!(sql.contains("AVG(`u`.`age`)"), "{sql}");
        assert!(!sql.contains("GROUP BY"));
    }

    #[test]
    fn distinct_and_limits_per_dialect() {
        let mut s = base(Dialect::MySql);
        s.distinct = true;
        s.limit = Some(50);
        let sql = generate(&s);
        assert!(sql.starts_with("SELECT DISTINCT\n"));
        assert!(sql.ends_with("\nLIMIT 50"));
        s.offset = Some(10);
        assert!(generate(&s).ends_with("\nLIMIT 50 OFFSET 10"));
        s.limit = None;
        assert!(generate(&s).ends_with("LIMIT 18446744073709551615 OFFSET 10"));

        s.dialect = Dialect::Postgres;
        assert!(generate(&s).ends_with("\nOFFSET 10"));
        s.limit = Some(5);
        assert!(generate(&s).ends_with("\nLIMIT 5 OFFSET 10"));

        s.dialect = Dialect::Sqlite;
        s.limit = None;
        assert!(generate(&s).ends_with("\nLIMIT -1 OFFSET 10"));
        s.offset = None;
        assert!(!generate(&s).contains("LIMIT"));
        s.limit = Some(1);
        assert!(generate(&s).ends_with("\nLIMIT 1"));
    }

    #[test]
    fn sqlserver_top_and_offset_fetch() {
        let mut s = base(Dialect::SqlServer);
        s.limit = Some(25);
        let sql = generate(&s);
        assert!(sql.starts_with("SELECT TOP (25)\n"), "{sql}");
        assert!(!sql.contains("OFFSET"));
        s.distinct = true;
        assert!(generate(&s).starts_with("SELECT DISTINCT TOP (25)\n"));

        s.distinct = false;
        s.offset = Some(50);
        let sql = generate(&s);
        assert!(!sql.contains("TOP"), "{sql}");
        assert!(sql.ends_with("\nORDER BY (SELECT NULL)\nOFFSET 50 ROWS FETCH NEXT 25 ROWS ONLY"), "{sql}");

        s.select[0].sort = SortDir::Asc;
        assert!(generate(&s).ends_with("\nORDER BY [u].[name] ASC\nOFFSET 50 ROWS FETCH NEXT 25 ROWS ONLY"));
        s.limit = None;
        assert!(generate(&s).ends_with("\nOFFSET 50 ROWS"));
        s.offset = Some(0);
        assert!(!generate(&s).contains("OFFSET"));
    }

    #[test]
    fn three_tables_join_chain_and_self_join() {
        let mut s = QuerySpec::new(Dialect::MySql);
        s.tables = vec![t("d", "emp", "e"), t("d", "emp", "m"), t("d", "dept", "p")];
        s.joins = vec![
            JoinSpec { a: 0, b: 1, kind: JoinKind::Left, pairs: vec![("manager_id".into(), "id".into())] },
            JoinSpec { a: 2, b: 0, kind: JoinKind::Inner, pairs: vec![("id".into(), "dept_id".into())] },
        ];
        s.select = vec![sel(0, "name"), sel(1, "name")];
        let sql = generate(&s);
        assert!(sql.contains("\nLEFT JOIN `d`.`emp` AS `m` ON `e`.`manager_id` = `m`.`id`"), "{sql}");
        assert!(sql.contains("\nINNER JOIN `d`.`dept` AS `p` ON `p`.`id` = `e`.`dept_id`"), "{sql}");
    }

    #[test]
    fn warnings_detect_alias_problems() {
        let mut s = base(Dialect::MySql);
        assert!(warnings(&s).is_empty());
        s.tables[1].alias = "u".into();
        assert!(warnings(&s).iter().any(|w| w.contains("twice")));
        s.tables[1].alias = String::new();
        assert!(warnings(&s).iter().any(|w| w.contains("no alias")));
        s.tables[1].alias = "t".into();
        s.joins[0].pairs.clear();
        assert!(warnings(&s).iter().any(|w| w.contains("column pair")));
    }
}
