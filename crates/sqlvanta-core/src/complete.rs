//! Schema-aware SQL autocomplete.
//!
//! [`complete`] is a pure function: it receives the SQL text, the cursor
//! position and a [`SchemaCatalog`] (a snapshot of the databases, tables and
//! columns the UI has already loaded) and returns ranked suggestions. It
//! understands enough SQL to be useful while the statement is still being
//! typed (and therefore invalid):
//!
//! * after `FROM` / `JOIN` / `INTO` / `UPDATE` / `TABLE` it suggests tables
//!   (and databases); `db.` narrows to the tables of that database;
//! * after `alias.` / `table.` it suggests that table's columns, resolving
//!   aliases from the `FROM` / `JOIN` clauses of the *current statement*,
//!   including tables that appear after the cursor;
//! * in `SELECT` / `WHERE` / `ON` / `SET` / `GROUP BY` / `ORDER BY` /
//!   `HAVING` it suggests the columns of the tables in scope, functions and
//!   keywords;
//! * `INSERT INTO t (` suggests the columns of `t`;
//! * anywhere else it suggests keywords.
//!
//! String literals and comments are ignored: nothing is suggested inside
//! them.

use std::collections::{BTreeMap, BTreeSet};

use crate::db::meta::{ColumnInfo, DbObjects};
use crate::engine::Dialect;

/// Maximum number of suggestions returned.
pub const MAX_SUGGESTIONS: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnSummary {
    pub name: String,
    pub data_type: String,
}

/// What the completer knows about the connected server.
#[derive(Debug, Clone, Default)]
pub struct SchemaCatalog {
    pub databases: Vec<String>,
    /// `(database, table)` -> columns. Views are included here too.
    pub tables: BTreeMap<(String, String), Vec<ColumnSummary>>,
    /// `(database, view)`; subset of the keys of `tables`.
    pub views: BTreeSet<(String, String)>,
    /// Stored procedure and function names.
    pub routines: Vec<String>,
}

impl SchemaCatalog {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_database(&mut self, name: &str) {
        if !self.databases.iter().any(|d| d == name) {
            self.databases.push(name.to_string());
        }
    }

    pub fn add_table(&mut self, db: &str, table: &str, columns: Vec<ColumnSummary>) {
        self.add_database(db);
        self.tables.insert((db.to_string(), table.to_string()), columns);
    }

    pub fn add_view(&mut self, db: &str, view: &str, columns: Vec<ColumnSummary>) {
        self.add_table(db, view, columns);
        self.views.insert((db.to_string(), view.to_string()));
    }

    /// Fill one database from the explorer data. `columns` maps table or
    /// view name to its columns (as returned by `Connection::all_columns`);
    /// missing entries produce objects without columns.
    pub fn add_objects(&mut self, db: &str, objects: &DbObjects, columns: &BTreeMap<String, Vec<ColumnInfo>>) {
        let summarize = |name: &str| -> Vec<ColumnSummary> {
            columns
                .get(name)
                .map(|cols| cols.iter().map(|c| ColumnSummary { name: c.name.clone(), data_type: c.column_type.clone() }).collect())
                .unwrap_or_default()
        };
        self.add_database(db);
        for t in &objects.tables {
            self.add_table(db, &t.name, summarize(&t.name));
        }
        for v in &objects.views {
            self.add_view(db, v, summarize(v));
        }
        for r in objects.procedures.iter().chain(objects.functions.iter()) {
            if !self.routines.contains(&r.name) {
                self.routines.push(r.name.clone());
            }
        }
    }

    fn find_db(&self, name: &str) -> Option<&str> {
        self.databases.iter().find(|d| d.eq_ignore_ascii_case(name)).map(|s| s.as_str())
    }

    /// Case-insensitive table lookup; without `db` the table must be
    /// unambiguous (current database first, then any database).
    fn find_table(&self, db: Option<&str>, current: Option<&str>, table: &str) -> Option<(&(String, String), &Vec<ColumnSummary>)> {
        let matches = |k: &(String, String)| k.1.eq_ignore_ascii_case(table);
        match db {
            Some(d) => self.tables.iter().find(|(k, _)| k.0.eq_ignore_ascii_case(d) && matches(k)),
            None => {
                if let Some(c) = current {
                    if let Some(hit) = self.tables.iter().find(|(k, _)| k.0.eq_ignore_ascii_case(c) && matches(k)) {
                        return Some(hit);
                    }
                }
                let mut hits = self.tables.iter().filter(|(k, _)| matches(k));
                let first = hits.next();
                if hits.next().is_some() {
                    None
                } else {
                    first
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SuggestionKind {
    Keyword,
    Database,
    Table,
    View,
    Column,
    Function,
    Snippet,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Suggestion {
    /// Text shown in the list.
    pub label: String,
    /// Text that replaces `replace_start..cursor`.
    pub insert_text: String,
    pub kind: SuggestionKind,
    pub detail: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Completions {
    /// Byte offset where the replaced word starts (the cursor is the end).
    pub replace_start: usize,
    pub items: Vec<Suggestion>,
}

// ---------------------------------------------------------------------------
// Lexer
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tk {
    Word,
    Quoted,
    Str,
    Num,
    Punct(u8),
}

#[derive(Debug, Clone, Copy)]
struct Token {
    kind: Tk,
    start: usize,
    end: usize,
    terminated: bool,
}

/// A comment or string span (nothing is completed inside).
#[derive(Debug, Clone, Copy)]
struct Opaque {
    start: usize,
    end: usize,
    terminated: bool,
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b >= 0x80
}

fn lex(sql: &str, dialect: Dialect) -> (Vec<Token>, Vec<Opaque>) {
    let b = sql.as_bytes();
    let n = b.len();
    let mut toks = Vec::new();
    let mut opaque = Vec::new();
    let mut i = 0;
    while i < n {
        let c = b[i];
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        // Comments.
        if (c == b'-' && i + 1 < n && b[i + 1] == b'-') || (c == b'#' && dialect == Dialect::MySql) {
            let start = i;
            while i < n && b[i] != b'\n' {
                i += 1;
            }
            opaque.push(Opaque { start, end: i, terminated: i < n });
            continue;
        }
        if c == b'/' && i + 1 < n && b[i + 1] == b'*' {
            let start = i;
            i += 2;
            let mut terminated = false;
            while i < n {
                if b[i] == b'*' && i + 1 < n && b[i + 1] == b'/' {
                    i += 2;
                    terminated = true;
                    break;
                }
                i += 1;
            }
            opaque.push(Opaque { start, end: i, terminated });
            continue;
        }
        // String literals.
        if c == b'\'' || (c == b'"' && dialect == Dialect::MySql) {
            let start = i;
            let q = c;
            i += 1;
            let mut terminated = false;
            while i < n {
                if b[i] == b'\\' && dialect == Dialect::MySql {
                    i += 2;
                    continue;
                }
                if b[i] == q {
                    if i + 1 < n && b[i + 1] == q {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    terminated = true;
                    break;
                }
                i += 1;
            }
            let i2 = i.min(n);
            opaque.push(Opaque { start, end: i2, terminated });
            toks.push(Token { kind: Tk::Str, start, end: i2, terminated });
            i = i2;
            continue;
        }
        // Quoted identifiers.
        let close = match (c, dialect) {
            (b'`', Dialect::MySql | Dialect::Sqlite) => Some(b'`'),
            (b'"', Dialect::Postgres | Dialect::SqlServer | Dialect::Sqlite | Dialect::Oracle) => Some(b'"'),
            (b'[', Dialect::SqlServer) => Some(b']'),
            _ => None,
        };
        if let Some(close) = close {
            let start = i;
            i += 1;
            let mut terminated = false;
            while i < n {
                if b[i] == close {
                    if i + 1 < n && b[i + 1] == close {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    terminated = true;
                    break;
                }
                i += 1;
            }
            let i2 = i.min(n);
            toks.push(Token { kind: Tk::Quoted, start, end: i2, terminated });
            i = i2;
            continue;
        }
        // Postgres dollar-quoted strings.
        if c == b'$' && dialect == Dialect::Postgres {
            if let Some(len) = dollar_tag_len(&b[i..]) {
                let tag = &b[i..i + len];
                let start = i;
                i += len;
                let mut terminated = false;
                while i + len <= n {
                    if &b[i..i + len] == tag {
                        i += len;
                        terminated = true;
                        break;
                    }
                    i += 1;
                }
                if !terminated {
                    i = n;
                }
                opaque.push(Opaque { start, end: i, terminated });
                toks.push(Token { kind: Tk::Str, start, end: i, terminated });
                continue;
            }
        }
        if c.is_ascii_digit() {
            let start = i;
            while i < n && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                i += 1;
            }
            if i + 1 < n && b[i] == b'.' && b[i + 1].is_ascii_digit() {
                i += 1;
                while i < n && b[i].is_ascii_alphanumeric() {
                    i += 1;
                }
            }
            toks.push(Token { kind: Tk::Num, start, end: i, terminated: true });
            continue;
        }
        if is_word_byte(c) || c == b'@' || c == b'#' {
            let start = i;
            i += 1;
            while i < n && is_word_byte(b[i]) {
                i += 1;
            }
            toks.push(Token { kind: Tk::Word, start, end: i, terminated: true });
            continue;
        }
        toks.push(Token { kind: Tk::Punct(c), start: i, end: i + 1, terminated: true });
        i += 1;
    }
    (toks, opaque)
}

fn dollar_tag_len(b: &[u8]) -> Option<usize> {
    // `$$` or `$tag$`
    let mut i = 1;
    while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
        i += 1;
    }
    if i < b.len() && b[i] == b'$' {
        Some(i + 1)
    } else {
        None
    }
}

/// Text of an identifier token without its quotes.
fn ident_text(sql: &str, t: &Token) -> String {
    let raw = &sql[t.start..t.end];
    if t.kind != Tk::Quoted {
        return raw.to_string();
    }
    let bytes = raw.as_bytes();
    let q = bytes[0];
    let close = if q == b'[' { b']' } else { q };
    let mut inner = &raw[1..];
    if t.terminated && !inner.is_empty() && inner.as_bytes()[inner.len() - 1] == close {
        inner = &inner[..inner.len() - 1];
    }
    let c = close as char;
    inner.replace(&format!("{c}{c}"), &c.to_string())
}

// ---------------------------------------------------------------------------
// Statement analysis
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct TableRef {
    db: Option<String>,
    table: String,
    alias: Option<String>,
}

fn is_ident_tok(t: &Token) -> bool {
    matches!(t.kind, Tk::Word | Tk::Quoted)
}

const ALIAS_STOP: &[&str] = &[
    "WHERE",
    "ON",
    "USING",
    "LEFT",
    "RIGHT",
    "INNER",
    "OUTER",
    "CROSS",
    "FULL",
    "NATURAL",
    "JOIN",
    "GROUP",
    "ORDER",
    "HAVING",
    "LIMIT",
    "SET",
    "VALUES",
    "UNION",
    "INTERSECT",
    "EXCEPT",
    "SELECT",
    "WINDOW",
    "FOR",
    "STRAIGHT_JOIN",
    "OFFSET",
    "FETCH",
    "RETURNING",
    "AS",
    "FROM",
    "INTO",
    "PARTITION",
    "FORCE",
    "USE",
    "IGNORE",
    "WITH",
    "OPTION",
    "OUTPUT",
    "TABLESAMPLE",
    "LATERAL",
];

fn is_stop_word(sql: &str, t: &Token) -> bool {
    t.kind == Tk::Word && ALIAS_STOP.iter().any(|k| sql[t.start..t.end].eq_ignore_ascii_case(k))
}

/// Parse a single `[db.]table [AS] [alias]` starting at `i`. Returns the
/// reference and the index after it.
fn parse_table_ref(sql: &str, toks: &[&Token], mut i: usize) -> Option<(TableRef, usize)> {
    let first = *toks.get(i)?;
    if !is_ident_tok(first) || is_stop_word(sql, first) {
        return None;
    }
    let mut name = ident_text(sql, first);
    let mut db = None;
    i += 1;
    if matches!(toks.get(i), Some(t) if t.kind == Tk::Punct(b'.')) {
        if let Some(second) = toks.get(i + 1).filter(|t| is_ident_tok(t)) {
            db = Some(name);
            name = ident_text(sql, second);
            i += 2;
            // `db.schema.table` (SQL Server): keep the last two parts.
            if matches!(toks.get(i), Some(t) if t.kind == Tk::Punct(b'.')) {
                if let Some(third) = toks.get(i + 1).filter(|t| is_ident_tok(t)) {
                    db = Some(name);
                    name = ident_text(sql, third);
                    i += 2;
                }
            }
        }
    }
    let mut alias = None;
    if let Some(t) = toks.get(i) {
        if t.kind == Tk::Word && sql[t.start..t.end].eq_ignore_ascii_case("AS") {
            if let Some(a) = toks.get(i + 1).filter(|t| is_ident_tok(t)) {
                alias = Some(ident_text(sql, a));
                i += 2;
            } else {
                i += 1;
            }
        } else if is_ident_tok(t) && !is_stop_word(sql, t) {
            alias = Some(ident_text(sql, t));
            i += 1;
        }
    }
    Some((TableRef { db, table: name, alias }, i))
}

/// Tables referenced by the statement (from `FROM`, `JOIN`, `UPDATE`, `INTO`).
fn scope_tables(sql: &str, toks: &[&Token]) -> Vec<TableRef> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < toks.len() {
        let t = toks[i];
        if t.kind == Tk::Word {
            let w = sql[t.start..t.end].to_ascii_uppercase();
            if matches!(w.as_str(), "FROM" | "JOIN" | "UPDATE" | "INTO") {
                let multi = matches!(w.as_str(), "FROM" | "UPDATE");
                let mut j = i + 1;
                while let Some((r, next)) = parse_table_ref(sql, toks, j) {
                    out.push(r);
                    j = next;
                    if multi && matches!(toks.get(j), Some(t) if t.kind == Tk::Punct(b',')) {
                        j += 1;
                        continue;
                    }
                    break;
                }
                i = j.max(i + 1);
                continue;
            }
        }
        i += 1;
    }
    out
}

/// Whether the cursor is in GROUP BY, ORDER BY or HAVING, where the aliases of
/// the select list are names too.
fn after_select_list(sql: &str, before: &[&Token]) -> bool {
    let words: Vec<String> = before.iter().filter(|t| t.kind == Tk::Word).map(|t| word_upper(sql, t)).collect();
    for (i, w) in words.iter().enumerate().rev() {
        match w.as_str() {
            "HAVING" => return true,
            "BY" => return i > 0 && matches!(words[i - 1].as_str(), "GROUP" | "ORDER"),
            "WHERE" | "FROM" | "SELECT" | "ON" => return false,
            _ => {}
        }
    }
    false
}

/// Names given to columns in the statement's select list.
fn select_aliases(sql: &str, stmt: &[&Token]) -> Vec<String> {
    let mut out = Vec::new();
    let Some(start) = stmt.iter().position(|t| t.kind == Tk::Word && word_upper(sql, t) == "SELECT") else { return out };
    let mut depth = 0i32;
    let list = &stmt[start + 1..];
    for (i, t) in list.iter().enumerate() {
        match t.kind {
            Tk::Punct(b'(') => depth += 1,
            Tk::Punct(b')') => depth -= 1,
            _ => {}
        }
        if depth != 0 {
            continue;
        }
        if t.kind == Tk::Word && word_upper(sql, t) == "FROM" {
            break;
        }
        // An alias ends its item: it is followed by `,`, FROM or nothing.
        let ends = list.get(i + 1).is_none_or(|n| n.kind == Tk::Punct(b',') || n.kind == Tk::Word && word_upper(sql, n) == "FROM");
        if !ends || i == 0 || !is_ident_tok(t) || t.kind == Tk::Word && is_stop_word(sql, t) && word_upper(sql, t) != "AS" {
            continue;
        }
        let prev = list[i - 1];
        let named = match prev.kind {
            Tk::Word => !matches!(word_upper(sql, prev).as_str(), "DISTINCT" | "ALL"),
            Tk::Quoted | Tk::Str => true,
            Tk::Punct(c) => c == b')',
            _ => true,
        };
        if named {
            out.push(ident_text(sql, t));
        }
    }
    out
}

#[derive(Debug, Clone)]
enum Ctx {
    /// Table names (and databases) are expected.
    Table,
    /// Database names are expected (`USE`).
    Database,
    /// Column expressions are expected.
    Column,
    /// Columns of one table inside `INSERT INTO t (`.
    InsertColumns(TableRef),
    /// Plain keywords.
    Keyword,
}

fn word_upper(sql: &str, t: &Token) -> String {
    sql[t.start..t.end].to_ascii_uppercase()
}

fn analyze_context(sql: &str, before: &[&Token]) -> Ctx {
    let last = before.last().copied();
    let mut depth = 0usize;
    let mut idx = before.len();
    while idx > 0 {
        idx -= 1;
        let t = before[idx];
        match t.kind {
            Tk::Punct(b')') => depth += 1,
            Tk::Punct(b'(') => {
                if depth > 0 {
                    depth -= 1;
                } else if idx > 0 && is_ident_tok(before[idx - 1]) {
                    // `INSERT INTO [db.]t (`
                    let mut k = idx - 1;
                    let mut start = k;
                    if k >= 2 && before[k - 1].kind == Tk::Punct(b'.') && is_ident_tok(before[k - 2]) {
                        start = k - 2;
                    }
                    k = start;
                    if k > 0 && before[k - 1].kind == Tk::Word && word_upper(sql, before[k - 1]) == "INTO" {
                        if let Some((r, _)) = parse_table_ref(sql, &before[start..idx], 0) {
                            let r = TableRef { alias: None, ..r };
                            return Ctx::InsertColumns(r);
                        }
                    }
                }
            }
            Tk::Word if depth == 0 => {
                let w = word_upper(sql, t);
                match w.as_str() {
                    "FROM" | "JOIN" | "INTO" | "UPDATE" | "TABLE" | "DESCRIBE" | "TRUNCATE" => {
                        let Some(l) = last else { return Ctx::Keyword };
                        let is_kw = std::ptr::eq(l, t);
                        let after_comma = l.kind == Tk::Punct(b',');
                        let transparent = l.kind == Tk::Word && matches!(word_upper(sql, l).as_str(), "IF" | "EXISTS" | "ONLY");
                        return if is_kw || after_comma || transparent { Ctx::Table } else { Ctx::Keyword };
                    }
                    "USE" => {
                        return if last.map(|l| std::ptr::eq(l, t)).unwrap_or(false) { Ctx::Database } else { Ctx::Keyword };
                    }
                    "SELECT" | "WHERE" | "ON" | "SET" | "HAVING" | "BY" | "USING" | "RETURNING" | "WHEN" | "THEN" | "ELSE" | "CASE" => {
                        return Ctx::Column;
                    }
                    "INSERT" | "DELETE" | "CREATE" | "ALTER" | "DROP" | "LIMIT" | "OFFSET" | "VALUES" | "UNION" | "INTERSECT"
                    | "EXCEPT" | "EXPLAIN" | "WITH" => return Ctx::Keyword,
                    _ => {}
                }
            }
            _ => {}
        }
    }
    Ctx::Keyword
}

// ---------------------------------------------------------------------------
// Keywords and functions
// ---------------------------------------------------------------------------

const COMMON_KEYWORDS: &[&str] = &[
    "SELECT",
    "FROM",
    "WHERE",
    "AND",
    "OR",
    "NOT",
    "NULL",
    "IS",
    "IN",
    "BETWEEN",
    "LIKE",
    "EXISTS",
    "AS",
    "DISTINCT",
    "ALL",
    "ANY",
    "JOIN",
    "INNER",
    "LEFT",
    "RIGHT",
    "FULL",
    "OUTER",
    "CROSS",
    "NATURAL",
    "ON",
    "USING",
    "GROUP BY",
    "ORDER BY",
    "HAVING",
    "ASC",
    "DESC",
    "UNION",
    "UNION ALL",
    "INTERSECT",
    "EXCEPT",
    "INSERT INTO",
    "VALUES",
    "UPDATE",
    "SET",
    "DELETE FROM",
    "CREATE TABLE",
    "CREATE INDEX",
    "CREATE VIEW",
    "CREATE DATABASE",
    "ALTER TABLE",
    "DROP TABLE",
    "DROP INDEX",
    "DROP VIEW",
    "DROP DATABASE",
    "TRUNCATE TABLE",
    "ADD COLUMN",
    "DROP COLUMN",
    "PRIMARY KEY",
    "FOREIGN KEY",
    "REFERENCES",
    "UNIQUE",
    "CHECK",
    "DEFAULT",
    "CONSTRAINT",
    "INDEX",
    "CASE",
    "WHEN",
    "THEN",
    "ELSE",
    "END",
    "CAST",
    "WITH",
    "BEGIN",
    "COMMIT",
    "ROLLBACK",
    "EXPLAIN",
    "IF EXISTS",
    "IF NOT EXISTS",
    "CASCADE",
    "TRUE",
    "FALSE",
    "COUNT",
    "LIMIT",
    "OFFSET",
    "INT",
    "INTEGER",
    "BIGINT",
    "SMALLINT",
    "DECIMAL",
    "NUMERIC",
    "VARCHAR",
    "CHAR",
    "TEXT",
    "DATE",
    "TIME",
    "TIMESTAMP",
    "BOOLEAN",
    "OVER",
    "PARTITION BY",
    "ROW_NUMBER",
    "RANK",
];

fn dialect_keywords(d: Dialect) -> &'static [&'static str] {
    match d {
        Dialect::Oracle => &[
            "DUAL",
            "ROWNUM",
            "ROWID",
            "FETCH FIRST",
            "ROWS ONLY",
            "OFFSET",
            "CONNECT BY",
            "START WITH",
            "PRIOR",
            "LEVEL",
            "MINUS",
            "MERGE INTO",
            "WHEN MATCHED THEN",
            "PIVOT",
            "UNPIVOT",
            "VARCHAR2",
            "NVARCHAR2",
            "NUMBER",
            "CLOB",
            "BLOB",
            "RAW",
            "BINARY_DOUBLE",
            "TIMESTAMP WITH TIME ZONE",
            "INTERVAL",
            "CREATE OR REPLACE",
            "CREATE SEQUENCE",
            "CREATE SYNONYM",
            "CREATE PACKAGE",
            "CREATE PACKAGE BODY",
            "CREATE MATERIALIZED VIEW",
            "CREATE TRIGGER",
            "CREATE PROCEDURE",
            "CREATE FUNCTION",
            "DECLARE",
            "EXCEPTION",
            "PRAGMA",
            "CURSOR",
            "LOOP",
            "END LOOP",
            "ELSIF",
            "BULK COLLECT",
            "FORALL",
            "EXECUTE IMMEDIATE",
            "RAISE_APPLICATION_ERROR",
            "DBMS_OUTPUT.PUT_LINE",
            "GENERATED ALWAYS AS IDENTITY",
            "PURGE",
            "FLASHBACK TABLE",
            "GRANT",
            "ALTER SESSION SET",
            "FOR UPDATE",
            "SKIP LOCKED",
            "NOWAIT",
            "NULLS FIRST",
            "NULLS LAST",
        ],
        Dialect::MySql => &[
            "SHOW TABLES",
            "SHOW DATABASES",
            "SHOW CREATE TABLE",
            "SHOW COLUMNS FROM",
            "SHOW INDEX FROM",
            "SHOW PROCESSLIST",
            "SHOW STATUS",
            "SHOW VARIABLES",
            "DESCRIBE",
            "USE",
            "AUTO_INCREMENT",
            "UNSIGNED",
            "ENGINE",
            "INNODB",
            "CHARSET",
            "COLLATE",
            "STRAIGHT_JOIN",
            "REPLACE INTO",
            "INSERT IGNORE",
            "ON DUPLICATE KEY UPDATE",
            "LOCK TABLES",
            "UNLOCK TABLES",
            "OPTIMIZE TABLE",
            "ANALYZE TABLE",
            "FOR UPDATE",
            "ENUM",
            "TINYINT",
            "MEDIUMINT",
            "DATETIME",
            "LONGTEXT",
            "MEDIUMTEXT",
            "JSON",
            "BLOB",
            "FORCE INDEX",
            "USE INDEX",
            "CREATE EVENT",
            "CREATE TRIGGER",
            "CREATE PROCEDURE",
            "CREATE FUNCTION",
            "REGEXP",
            "RLIKE",
        ],
        Dialect::Postgres => &[
            "RETURNING",
            "ILIKE",
            "SIMILAR TO",
            "SERIAL",
            "BIGSERIAL",
            "BYTEA",
            "JSONB",
            "UUID",
            "TIMESTAMPTZ",
            "ARRAY",
            "SCHEMA",
            "CREATE SCHEMA",
            "CREATE EXTENSION",
            "CREATE SEQUENCE",
            "CREATE MATERIALIZED VIEW",
            "REFRESH MATERIALIZED VIEW",
            "VACUUM",
            "ANALYZE",
            "EXPLAIN ANALYZE",
            "ON CONFLICT",
            "DO NOTHING",
            "DO UPDATE SET",
            "FOR UPDATE",
            "LATERAL",
            "FETCH FIRST",
            "COPY",
            "TABLESPACE",
            "INHERITS",
            "WINDOW",
            "FILTER",
            "GENERATED ALWAYS AS IDENTITY",
            "SET search_path",
            "SHOW",
            "TEMP",
        ],
        Dialect::SqlServer => &[
            "TOP",
            "NOLOCK",
            "IDENTITY",
            "NVARCHAR",
            "NCHAR",
            "NTEXT",
            "UNIQUEIDENTIFIER",
            "DATETIME2",
            "DATETIMEOFFSET",
            "BIT",
            "MONEY",
            "VARBINARY",
            "GO",
            "EXEC",
            "EXECUTE",
            "DECLARE",
            "PRINT",
            "TRY",
            "CATCH",
            "BEGIN TRY",
            "BEGIN CATCH",
            "THROW",
            "OUTPUT",
            "MERGE",
            "OFFSET FETCH",
            "FETCH NEXT",
            "ROWS ONLY",
            "CROSS APPLY",
            "OUTER APPLY",
            "SET NOCOUNT ON",
            "SET IDENTITY_INSERT",
            "CREATE PROCEDURE",
            "CREATE FUNCTION",
            "CREATE TRIGGER",
            "WAITFOR DELAY",
            "TRUNCATE TABLE",
            "USE",
        ],
        Dialect::Sqlite => &[
            "PRAGMA",
            "AUTOINCREMENT",
            "WITHOUT ROWID",
            "INSERT OR REPLACE",
            "INSERT OR IGNORE",
            "REPLACE INTO",
            "ON CONFLICT",
            "DO NOTHING",
            "GLOB",
            "VACUUM",
            "ATTACH DATABASE",
            "DETACH DATABASE",
            "EXPLAIN QUERY PLAN",
            "CREATE VIRTUAL TABLE",
            "CREATE TRIGGER",
            "REAL",
            "BLOB",
            "INDEXED BY",
            "RETURNING",
            "STRICT",
            "NOCASE",
        ],
    }
}

const COMMON_FUNCTIONS: &[&str] = &[
    "COUNT",
    "SUM",
    "AVG",
    "MIN",
    "MAX",
    "COALESCE",
    "NULLIF",
    "ABS",
    "ROUND",
    "CEIL",
    "FLOOR",
    "UPPER",
    "LOWER",
    "LENGTH",
    "TRIM",
    "LTRIM",
    "RTRIM",
    "REPLACE",
    "SUBSTRING",
    "CONCAT",
    "CAST",
    "ROW_NUMBER",
    "RANK",
    "DENSE_RANK",
    "LAG",
    "LEAD",
    "FIRST_VALUE",
    "LAST_VALUE",
];

fn dialect_functions(d: Dialect) -> &'static [&'static str] {
    match d {
        Dialect::Oracle => &[
            "NVL",
            "NVL2",
            "DECODE",
            "SYSDATE",
            "SYSTIMESTAMP",
            "CURRENT_DATE",
            "CURRENT_TIMESTAMP",
            "TO_CHAR",
            "TO_DATE",
            "TO_TIMESTAMP",
            "TO_TIMESTAMP_TZ",
            "TO_NUMBER",
            "TRUNC",
            "ADD_MONTHS",
            "MONTHS_BETWEEN",
            "LAST_DAY",
            "NEXT_DAY",
            "EXTRACT",
            "SUBSTR",
            "INSTR",
            "INITCAP",
            "LPAD",
            "RPAD",
            "REGEXP_LIKE",
            "REGEXP_SUBSTR",
            "REGEXP_REPLACE",
            "REGEXP_INSTR",
            "LISTAGG",
            "STDDEV",
            "VARIANCE",
            "MEDIAN",
            "NTILE",
            "RATIO_TO_REPORT",
            "MOD",
            "POWER",
            "SQRT",
            "SIGN",
            "GREATEST",
            "LEAST",
            "SYS_GUID",
            "SYS_CONTEXT",
            "USERENV",
            "HEXTORAW",
            "RAWTOHEX",
            "DBMS_LOB.SUBSTR",
            "DBMS_RANDOM.VALUE",
            "JSON_VALUE",
            "JSON_QUERY",
            "JSON_TABLE",
            "JSON_OBJECT",
            "JSON_ARRAYAGG",
            "XMLAGG",
        ],
        Dialect::MySql => &[
            "NOW",
            "CURDATE",
            "CURTIME",
            "CURRENT_TIMESTAMP",
            "DATE_FORMAT",
            "DATE_ADD",
            "DATE_SUB",
            "DATEDIFF",
            "TIMESTAMPDIFF",
            "STR_TO_DATE",
            "UNIX_TIMESTAMP",
            "FROM_UNIXTIME",
            "IFNULL",
            "IF",
            "CONCAT_WS",
            "GROUP_CONCAT",
            "CHAR_LENGTH",
            "LEFT",
            "RIGHT",
            "SUBSTR",
            "INSTR",
            "LOCATE",
            "FORMAT",
            "UUID",
            "RAND",
            "LAST_INSERT_ID",
            "DATABASE",
            "VERSION",
            "USER",
            "JSON_EXTRACT",
            "JSON_OBJECT",
            "JSON_ARRAY",
            "JSON_UNQUOTE",
            "JSON_CONTAINS",
            "MD5",
            "SHA2",
            "FOUND_ROWS",
            "ROW_COUNT",
            "YEAR",
            "MONTH",
            "DAY",
            "HOUR",
            "MINUTE",
            "SECOND",
        ],
        Dialect::Postgres => &[
            "NOW",
            "CURRENT_DATE",
            "CURRENT_TIMESTAMP",
            "DATE_TRUNC",
            "EXTRACT",
            "AGE",
            "TO_CHAR",
            "TO_DATE",
            "TO_TIMESTAMP",
            "STRING_AGG",
            "ARRAY_AGG",
            "UNNEST",
            "GENERATE_SERIES",
            "JSONB_BUILD_OBJECT",
            "JSON_BUILD_OBJECT",
            "JSONB_AGG",
            "JSON_AGG",
            "JSONB_EXTRACT_PATH_TEXT",
            "REGEXP_REPLACE",
            "REGEXP_MATCHES",
            "SPLIT_PART",
            "LEFT",
            "RIGHT",
            "POSITION",
            "GEN_RANDOM_UUID",
            "RANDOM",
            "CURRENT_SCHEMA",
            "CURRENT_DATABASE",
            "CURRENT_USER",
            "VERSION",
            "PG_SIZE_PRETTY",
            "PG_TOTAL_RELATION_SIZE",
            "PG_RELATION_SIZE",
            "NEXTVAL",
            "CURRVAL",
            "SETVAL",
            "INITCAP",
            "CONCAT_WS",
            "LPAD",
            "RPAD",
            "MD5",
            "GREATEST",
            "LEAST",
        ],
        Dialect::SqlServer => &[
            "GETDATE",
            "GETUTCDATE",
            "SYSDATETIME",
            "DATEADD",
            "DATEDIFF",
            "DATEPART",
            "DATENAME",
            "FORMAT",
            "CONVERT",
            "ISNULL",
            "IIF",
            "LEN",
            "CHARINDEX",
            "STUFF",
            "STRING_AGG",
            "STRING_SPLIT",
            "NEWID",
            "SCOPE_IDENTITY",
            "OBJECT_ID",
            "DB_NAME",
            "SUSER_SNAME",
            "TRY_CAST",
            "TRY_CONVERT",
            "EOMONTH",
            "YEAR",
            "MONTH",
            "DAY",
            "LEFT",
            "RIGHT",
            "CONCAT_WS",
            "OPENJSON",
            "JSON_VALUE",
            "JSON_QUERY",
            "ISJSON",
            "ROW_COUNT",
            "@@ROWCOUNT",
            "@@VERSION",
            "@@IDENTITY",
            "PARSENAME",
            "COALESCE",
            "CHOOSE",
        ],
        Dialect::Sqlite => &[
            "DATE",
            "TIME",
            "DATETIME",
            "STRFTIME",
            "JULIANDAY",
            "IFNULL",
            "IIF",
            "INSTR",
            "SUBSTR",
            "LENGTH",
            "RANDOM",
            "RANDOMBLOB",
            "HEX",
            "QUOTE",
            "TYPEOF",
            "LAST_INSERT_ROWID",
            "CHANGES",
            "TOTAL",
            "GROUP_CONCAT",
            "JSON",
            "JSON_EXTRACT",
            "JSON_OBJECT",
            "JSON_ARRAY",
            "SQLITE_VERSION",
            "PRINTF",
            "LIKE",
            "GLOB",
            "UNICODE",
            "ZEROBLOB",
            "MAX",
            "MIN",
        ],
    }
}

/// Keyword list for a dialect (common + dialect specific), for editors that
/// want to highlight or complete without a catalog.
pub fn keywords(dialect: Dialect) -> Vec<&'static str> {
    let mut v: Vec<&'static str> = COMMON_KEYWORDS.iter().copied().chain(dialect_keywords(dialect).iter().copied()).collect();
    v.sort_unstable();
    v.dedup();
    v
}

/// Function names for a dialect.
pub fn functions(dialect: Dialect) -> Vec<&'static str> {
    let mut v: Vec<&'static str> = COMMON_FUNCTIONS.iter().copied().chain(dialect_functions(dialect).iter().copied()).collect();
    v.sort_unstable();
    v.dedup();
    v
}

const RESERVED: &[&str] = &[
    "select",
    "from",
    "where",
    "order",
    "group",
    "by",
    "table",
    "index",
    "key",
    "user",
    "desc",
    "asc",
    "limit",
    "join",
    "on",
    "as",
    "in",
    "is",
    "not",
    "null",
    "and",
    "or",
    "insert",
    "update",
    "delete",
    "create",
    "drop",
    "alter",
    "values",
    "set",
    "case",
    "when",
    "then",
    "else",
    "end",
    "primary",
    "foreign",
    "references",
    "check",
    "default",
    "union",
    "all",
    "distinct",
    "having",
    "into",
    "like",
    "between",
    "exists",
    "option",
    "rank",
    "row",
    "rows",
    "read",
    "write",
    "procedure",
    "function",
    "trigger",
    "view",
    "column",
    "constraint",
    "database",
    "schema",
];

fn needs_quote(name: &str, dialect: Dialect) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else { return true };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return true;
    }
    if !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$') {
        return true;
    }
    if dialect == Dialect::Postgres && name.chars().any(|c| c.is_ascii_uppercase()) {
        return true;
    }
    if dialect == Dialect::Oracle && name.chars().any(|c| c.is_ascii_lowercase()) {
        return true;
    }
    RESERVED.contains(&name.to_ascii_lowercase().as_str())
}

fn quote_if_needed(name: &str, dialect: Dialect, force: bool) -> String {
    if force || needs_quote(name, dialect) {
        dialect.quote_ident(name)
    } else {
        name.to_string()
    }
}

// ---------------------------------------------------------------------------
// Completion
// ---------------------------------------------------------------------------

struct Candidate {
    item: Suggestion,
    /// Lower sorts first.
    group: u8,
}

/// Suggest completions at `cursor_byte` in `sql`.
pub fn complete(catalog: &SchemaCatalog, sql: &str, cursor_byte: usize, current_db: Option<&str>, dialect: Dialect) -> Completions {
    let mut cursor = cursor_byte.min(sql.len());
    while !sql.is_char_boundary(cursor) {
        cursor -= 1;
    }
    let (toks, opaque) = lex(sql, dialect);
    let empty = |at: usize| Completions { replace_start: at, items: Vec::new() };

    // Inside a string or comment: nothing to suggest.
    for o in &opaque {
        let inside = if o.terminated { o.start < cursor && cursor < o.end } else { o.start < cursor && cursor <= o.end };
        // A `--` comment ends at the newline; the cursor on the newline's far side is outside.
        if inside {
            return empty(cursor);
        }
    }
    for t in toks.iter().filter(|t| t.kind == Tk::Str) {
        let inside = if t.terminated { t.start < cursor && cursor < t.end } else { t.start < cursor && cursor <= t.end };
        if inside {
            return empty(cursor);
        }
    }

    // The word being typed.
    let mut replace_start = cursor;
    let mut quoted = false;
    if let Some(q) =
        toks.iter().find(|t| t.kind == Tk::Quoted && t.start < cursor && (if t.terminated { cursor < t.end } else { cursor <= t.end }))
    {
        replace_start = q.start;
        quoted = true;
    } else {
        let b = sql.as_bytes();
        while replace_start > 0 && is_word_byte(b[replace_start - 1]) {
            replace_start -= 1;
        }
    }
    let prefix_raw = &sql[replace_start..cursor];
    let prefix: String = if quoted { prefix_raw[1..].to_string() } else { prefix_raw.to_string() };
    let prefix_lc = prefix.to_lowercase();

    // Statement boundaries (`;` tokens).
    let stmt_start = toks.iter().rev().find(|t| t.kind == Tk::Punct(b';') && t.end <= replace_start).map(|t| t.end).unwrap_or(0);
    let stmt_end = toks.iter().find(|t| t.kind == Tk::Punct(b';') && t.start >= cursor).map(|t| t.start).unwrap_or(sql.len());
    let stmt: Vec<&Token> = toks.iter().filter(|t| t.start >= stmt_start && t.end <= stmt_end).collect();
    // Tokens for scope analysis exclude the word under the cursor.
    let scope_toks: Vec<&Token> =
        stmt.iter().copied().filter(|t| !(t.start >= replace_start && t.end <= cursor && t.end > t.start)).collect();
    let mut before: Vec<&Token> = stmt.iter().copied().filter(|t| t.end <= replace_start).collect();

    // Qualifier: `a.` or `a.b.` right before the word.
    let mut qualifier: Vec<String> = Vec::new();
    while before.len() >= 2
        && before[before.len() - 1].kind == Tk::Punct(b'.')
        && is_ident_tok(before[before.len() - 2])
        && qualifier.len() < 3
    {
        // Only when the dot touches the word (no whitespace between).
        let dot = before[before.len() - 1];
        let adjacent_to_word = dot.end == replace_start;
        let prev_adjacent = qualifier.is_empty() || adjacent_to_word;
        if qualifier.is_empty() && !adjacent_to_word {
            break;
        }
        let _ = prev_adjacent;
        qualifier.insert(0, ident_text(sql, before[before.len() - 2]));
        before.truncate(before.len() - 2);
    }

    let scope = scope_tables(sql, &scope_toks);
    let ctx = analyze_context(sql, &before);
    let force_quote = quoted;

    let mut cands: Vec<Candidate> = Vec::new();
    let q = |name: &str| quote_if_needed(name, dialect, force_quote);

    // --- Qualified: `x.|` ---
    if !qualifier.is_empty() {
        let table_ctx = matches!(ctx, Ctx::Table | Ctx::Database);
        let resolved = resolve_qualifier(catalog, &qualifier, &scope, current_db, table_ctx);
        match resolved {
            Resolved::Columns(cols, label) => {
                for c in cols {
                    cands.push(Candidate {
                        item: Suggestion {
                            label: c.name.clone(),
                            insert_text: q(&c.name),
                            kind: SuggestionKind::Column,
                            detail: format!("{} · {}", label, c.data_type),
                        },
                        group: 0,
                    });
                }
            }
            Resolved::Tables(db) => {
                for ((d, t), cols) in &catalog.tables {
                    if d == &db {
                        let is_view = catalog.views.contains(&(d.clone(), t.clone()));
                        cands.push(Candidate {
                            item: Suggestion {
                                label: t.clone(),
                                insert_text: q(t),
                                kind: if is_view { SuggestionKind::View } else { SuggestionKind::Table },
                                detail: format!("{} · {} columns", d, cols.len()),
                            },
                            group: 0,
                        });
                    }
                }
            }
            Resolved::None => {}
        }
        return finish(cands, &prefix_lc, replace_start);
    }

    match ctx {
        Ctx::Database => {
            for d in &catalog.databases {
                cands.push(db_candidate(d, &q, 0));
            }
        }
        Ctx::Table => {
            add_tables(catalog, current_db, dialect, force_quote, &mut cands);
            for d in &catalog.databases {
                cands.push(db_candidate(d, &q, 1));
            }
        }
        Ctx::InsertColumns(r) => {
            if let Some((key, cols)) = catalog.find_table(r.db.as_deref(), current_db, &r.table) {
                for c in cols {
                    cands.push(Candidate {
                        item: Suggestion {
                            label: c.name.clone(),
                            insert_text: q(&c.name),
                            kind: SuggestionKind::Column,
                            detail: format!("{} · {}", key.1, c.data_type),
                        },
                        group: 0,
                    });
                }
            }
        }
        Ctx::Column => {
            let resolved: Vec<(String, &Vec<ColumnSummary>)> = scope
                .iter()
                .filter_map(|r| {
                    catalog
                        .find_table(r.db.as_deref(), current_db, &r.table)
                        .map(|(k, cols)| (r.alias.clone().unwrap_or_else(|| k.1.clone()), cols))
                })
                .collect();
            let mut counts: BTreeMap<String, usize> = BTreeMap::new();
            for (_, cols) in &resolved {
                for c in cols.iter() {
                    *counts.entry(c.name.to_lowercase()).or_default() += 1;
                }
            }
            let multi = resolved.len() > 1;
            let mut seen_alias = BTreeSet::new();
            for (qual, cols) in &resolved {
                for c in cols.iter() {
                    let ambiguous = counts.get(&c.name.to_lowercase()).copied().unwrap_or(0) > 1;
                    let (label, insert) = if ambiguous && multi {
                        (format!("{}.{}", qual, c.name), format!("{}.{}", q(qual), q(&c.name)))
                    } else {
                        (c.name.clone(), q(&c.name))
                    };
                    cands.push(Candidate {
                        item: Suggestion {
                            label,
                            insert_text: insert,
                            kind: SuggestionKind::Column,
                            detail: format!("{} · {}", qual, c.data_type),
                        },
                        group: 0,
                    });
                }
                if seen_alias.insert(qual.to_lowercase()) {
                    cands.push(Candidate {
                        item: Suggestion {
                            label: qual.clone(),
                            insert_text: q(qual),
                            kind: SuggestionKind::Table,
                            detail: "in scope".into(),
                        },
                        group: 1,
                    });
                }
            }
            if after_select_list(sql, &before) {
                for alias in select_aliases(sql, &stmt) {
                    cands.push(Candidate {
                        item: Suggestion {
                            insert_text: q(&alias),
                            label: alias,
                            kind: SuggestionKind::Column,
                            detail: "column alias".into(),
                        },
                        group: 0,
                    });
                }
            }
            add_functions(catalog, dialect, &mut cands, 2);
            add_keywords(dialect, &mut cands, 3);
        }
        Ctx::Keyword => {
            add_keywords(dialect, &mut cands, 0);
            if before.is_empty() {
                for (label, text, detail) in [
                    ("sel", "SELECT * FROM ", "SELECT * FROM …"),
                    ("cnt", "SELECT COUNT(*) FROM ", "SELECT COUNT(*) FROM …"),
                    ("ins", "INSERT INTO  () VALUES ()", "INSERT INTO … VALUES"),
                    ("upd", "UPDATE  SET  WHERE ", "UPDATE … SET … WHERE"),
                    ("del", "DELETE FROM  WHERE ", "DELETE FROM … WHERE"),
                ] {
                    cands.push(Candidate {
                        item: Suggestion {
                            label: label.into(),
                            insert_text: text.into(),
                            kind: SuggestionKind::Snippet,
                            detail: detail.into(),
                        },
                        group: 2,
                    });
                }
            }
        }
    }
    finish(cands, &prefix_lc, replace_start)
}

fn db_candidate(d: &str, q: &dyn Fn(&str) -> String, group: u8) -> Candidate {
    Candidate {
        item: Suggestion { label: d.to_string(), insert_text: q(d), kind: SuggestionKind::Database, detail: "database".into() },
        group,
    }
}

fn add_tables(catalog: &SchemaCatalog, current_db: Option<&str>, dialect: Dialect, force_quote: bool, cands: &mut Vec<Candidate>) {
    for ((d, t), cols) in &catalog.tables {
        let is_view = catalog.views.contains(&(d.clone(), t.clone()));
        let kind = if is_view { SuggestionKind::View } else { SuggestionKind::Table };
        let in_current = current_db.map(|c| c.eq_ignore_ascii_case(d)).unwrap_or(false);
        if current_db.is_some() && !in_current {
            continue;
        }
        let (label, insert) = if current_db.is_none() && catalog.databases.len() > 1 {
            (format!("{d}.{t}"), format!("{}.{}", quote_if_needed(d, dialect, force_quote), quote_if_needed(t, dialect, force_quote)))
        } else {
            (t.clone(), quote_if_needed(t, dialect, force_quote))
        };
        cands.push(Candidate {
            item: Suggestion { label, insert_text: insert, kind, detail: format!("{} · {} columns", d, cols.len()) },
            group: 0,
        });
    }
}

fn add_functions(catalog: &SchemaCatalog, dialect: Dialect, cands: &mut Vec<Candidate>, group: u8) {
    for r in &catalog.routines {
        cands.push(Candidate {
            item: Suggestion {
                label: r.clone(),
                insert_text: format!("{}()", quote_if_needed(r, dialect, false)),
                kind: SuggestionKind::Function,
                detail: "stored routine".into(),
            },
            group,
        });
    }
    for f in functions(dialect) {
        cands.push(Candidate {
            item: Suggestion {
                label: f.to_string(),
                insert_text: format!("{f}()"),
                kind: SuggestionKind::Function,
                detail: "function".into(),
            },
            group,
        });
    }
}

fn add_keywords(dialect: Dialect, cands: &mut Vec<Candidate>, group: u8) {
    for k in keywords(dialect) {
        cands.push(Candidate {
            item: Suggestion { label: k.to_string(), insert_text: k.to_string(), kind: SuggestionKind::Keyword, detail: "keyword".into() },
            group,
        });
    }
}

enum Resolved {
    Columns(Vec<ColumnSummary>, String),
    Tables(String),
    None,
}

fn resolve_qualifier(catalog: &SchemaCatalog, qual: &[String], scope: &[TableRef], current_db: Option<&str>, table_ctx: bool) -> Resolved {
    let columns_of = |db: Option<&str>, table: &str| -> Option<(Vec<ColumnSummary>, String)> {
        catalog.find_table(db, current_db, table).map(|(k, cols)| (cols.clone(), k.1.clone()))
    };
    match qual {
        [one] => {
            let db_hit = catalog.find_db(one).map(|d| Resolved::Tables(d.to_string()));
            if table_ctx {
                if let Some(h) = db_hit {
                    return h;
                }
            }
            // Alias, then table name in scope.
            for r in scope {
                if r.alias.as_deref().map(|a| a.eq_ignore_ascii_case(one)).unwrap_or(false) {
                    if let Some((cols, name)) = columns_of(r.db.as_deref(), &r.table) {
                        return Resolved::Columns(cols, name);
                    }
                }
            }
            for r in scope {
                if r.table.eq_ignore_ascii_case(one) {
                    if let Some((cols, name)) = columns_of(r.db.as_deref(), &r.table) {
                        return Resolved::Columns(cols, name);
                    }
                }
            }
            if let Some(h) = db_hit {
                return h;
            }
            match columns_of(None, one) {
                Some((cols, name)) => Resolved::Columns(cols, name),
                None => Resolved::None,
            }
        }
        [db, table] | [_, db, table] => match columns_of(Some(db), table) {
            Some((cols, name)) => Resolved::Columns(cols, name),
            None => Resolved::None,
        },
        _ => Resolved::None,
    }
}

fn finish(cands: Vec<Candidate>, prefix_lc: &str, replace_start: usize) -> Completions {
    let mut ranked: Vec<(u8, u8, String, Suggestion)> = Vec::new();
    let mut seen = BTreeSet::new();
    for c in cands {
        let label_lc = c.item.label.to_lowercase();
        let class = if prefix_lc.is_empty() || label_lc.starts_with(prefix_lc) {
            0
        } else if label_lc.contains(prefix_lc) {
            1
        } else {
            continue;
        };
        // For `alias.col` labels also match the part after the dot as a prefix.
        if !seen.insert((label_lc.clone(), c.item.kind as u8)) {
            continue;
        }
        ranked.push((class, c.group, label_lc, c.item));
    }
    ranked.sort_by(|a, b| (a.0, a.1, a.2.len(), &a.2).cmp(&(b.0, b.1, b.2.len(), &b.2)));
    ranked.truncate(MAX_SUGGESTIONS);
    Completions { replace_start, items: ranked.into_iter().map(|r| r.3).collect() }
}

// ---------------------------------------------------------------------------
// Parameter hints
// ---------------------------------------------------------------------------

/// The function or routine call around the cursor: its name and the index of
/// the argument being typed.
pub fn call_at(sql: &str, cursor: usize) -> Option<(String, usize)> {
    use crate::sql::text::{pieces, Kind};
    let before = sql.get(..cursor.min(sql.len()))?;
    let mut stack: Vec<(Option<&str>, usize)> = Vec::new();
    let mut last: Option<&str> = None;
    for p in pieces(before) {
        let t = p.text(before);
        match (p.kind, t) {
            (Kind::Punct, "(") => stack.push((last, 0)),
            (Kind::Punct, ")") => {
                stack.pop();
            }
            (Kind::Punct, ",") => {
                if let Some(s) = stack.last_mut() {
                    s.1 += 1;
                }
            }
            (Kind::Punct, ";") => stack.clear(),
            _ => {}
        }
        last = matches!(p.kind, Kind::Word | Kind::Quoted).then(|| t.trim_matches(['`', '"', '[', ']']));
    }
    stack.iter().rev().find_map(|(name, arg)| name.map(|n| (n.to_string(), *arg)))
}

/// Parameters of common built-in functions, comma separated.
const SIGNATURES: &[(&str, &str)] = &[
    ("ABS", "x"),
    ("ADDDATE", "date, INTERVAL expr unit"),
    ("ADDTIME", "time1, time2"),
    ("AES_DECRYPT", "crypt, key"),
    ("AES_ENCRYPT", "str, key"),
    ("ASCII", "str"),
    ("AVG", "expr"),
    ("BIN", "n"),
    ("CAST", "expr AS type"),
    ("CEIL", "x"),
    ("CEILING", "x"),
    ("CHAR_LENGTH", "str"),
    ("COALESCE", "value, value, ..."),
    ("CONCAT", "str1, str2, ..."),
    ("CONCAT_WS", "separator, str1, str2, ..."),
    ("CONV", "n, from_base, to_base"),
    ("CONVERT", "expr, type"),
    ("CONVERT_TZ", "dt, from_tz, to_tz"),
    ("COUNT", "expr"),
    ("CRC32", "expr"),
    ("CUME_DIST", ""),
    ("DATE", "expr"),
    ("DATEDIFF", "date1, date2"),
    ("DATE_ADD", "date, INTERVAL expr unit"),
    ("DATE_FORMAT", "date, format"),
    ("DATE_SUB", "date, INTERVAL expr unit"),
    ("DAY", "date"),
    ("DAYNAME", "date"),
    ("DAYOFMONTH", "date"),
    ("DAYOFWEEK", "date"),
    ("DAYOFYEAR", "date"),
    ("DENSE_RANK", ""),
    ("ELT", "n, str1, str2, ..."),
    ("EXP", "x"),
    ("EXTRACT", "unit FROM date"),
    ("FIELD", "str, str1, str2, ..."),
    ("FIND_IN_SET", "str, strlist"),
    ("FIRST_VALUE", "expr"),
    ("FLOOR", "x"),
    ("FORMAT", "x, decimals, locale"),
    ("FROM_BASE64", "str"),
    ("FROM_UNIXTIME", "unix_timestamp, format"),
    ("GREATEST", "value1, value2, ..."),
    ("GROUP_CONCAT", "DISTINCT expr ORDER BY ... SEPARATOR str"),
    ("HEX", "value"),
    ("HOUR", "time"),
    ("IF", "condition, then, else"),
    ("IFNULL", "expr, alt"),
    ("INSERT", "str, pos, len, newstr"),
    ("INSTR", "str, substr"),
    ("ISNULL", "expr"),
    ("JSON_ARRAY", "val, ..."),
    ("JSON_ARRAYAGG", "col"),
    ("JSON_CONTAINS", "target, candidate, path"),
    ("JSON_EXTRACT", "json_doc, path, ..."),
    ("JSON_OBJECT", "key, val, ..."),
    ("JSON_OBJECTAGG", "key, value"),
    ("JSON_SET", "json_doc, path, val, ..."),
    ("JSON_UNQUOTE", "json_val"),
    ("LAG", "expr, n, default"),
    ("LAST_DAY", "date"),
    ("LAST_VALUE", "expr"),
    ("LCASE", "str"),
    ("LEAD", "expr, n, default"),
    ("LEAST", "value1, value2, ..."),
    ("LEFT", "str, len"),
    ("LENGTH", "str"),
    ("LOCATE", "substr, str, pos"),
    ("LOG", "base, x"),
    ("LOG10", "x"),
    ("LOG2", "x"),
    ("LOWER", "str"),
    ("LPAD", "str, len, padstr"),
    ("LTRIM", "str"),
    ("MAKEDATE", "year, dayofyear"),
    ("MAKETIME", "hour, minute, second"),
    ("MAX", "expr"),
    ("MD5", "str"),
    ("MID", "str, pos, len"),
    ("MIN", "expr"),
    ("MINUTE", "time"),
    ("MOD", "n, m"),
    ("MONTH", "date"),
    ("MONTHNAME", "date"),
    ("NOW", "fsp"),
    ("NTH_VALUE", "expr, n"),
    ("NTILE", "n"),
    ("NULLIF", "expr1, expr2"),
    ("PERIOD_ADD", "period, months"),
    ("PERIOD_DIFF", "period1, period2"),
    ("POW", "x, y"),
    ("POWER", "x, y"),
    ("QUARTER", "date"),
    ("QUOTE", "str"),
    ("RAND", "seed"),
    ("RANK", ""),
    ("REGEXP_REPLACE", "expr, pattern, replacement"),
    ("REPEAT", "str, count"),
    ("REPLACE", "str, from_str, to_str"),
    ("REVERSE", "str"),
    ("RIGHT", "str, len"),
    ("ROUND", "x, decimals"),
    ("ROW_NUMBER", ""),
    ("RPAD", "str, len, padstr"),
    ("RTRIM", "str"),
    ("SECOND", "time"),
    ("SEC_TO_TIME", "seconds"),
    ("SHA1", "str"),
    ("SHA2", "str, hash_length"),
    ("SIGN", "x"),
    ("SLEEP", "duration"),
    ("SPACE", "n"),
    ("SQRT", "x"),
    ("STRCMP", "expr1, expr2"),
    ("STRING_AGG", "expr, delimiter"),
    ("STR_TO_DATE", "str, format"),
    ("SUBDATE", "date, INTERVAL expr unit"),
    ("SUBSTR", "str, pos, len"),
    ("SUBSTRING", "str, pos, len"),
    ("SUBSTRING_INDEX", "str, delim, count"),
    ("SUBTIME", "time1, time2"),
    ("SUM", "expr"),
    ("TIME", "expr"),
    ("TIMEDIFF", "time1, time2"),
    ("TIMESTAMPADD", "unit, interval, datetime"),
    ("TIMESTAMPDIFF", "unit, datetime1, datetime2"),
    ("TIME_FORMAT", "time, format"),
    ("TIME_TO_SEC", "time"),
    ("TO_BASE64", "str"),
    ("TO_DAYS", "date"),
    ("TRIM", "BOTH remstr FROM str"),
    ("TRUNCATE", "x, decimals"),
    ("UCASE", "str"),
    ("UNHEX", "str"),
    ("UNIX_TIMESTAMP", "date"),
    ("UPPER", "str"),
    ("WEEK", "date, mode"),
    ("WEEKDAY", "date"),
    ("YEAR", "date"),
    ("YEARWEEK", "date, mode"),
];

/// Parameters of a built-in function.
pub fn builtin_signature(name: &str) -> Option<&'static str> {
    let upper = name.to_ascii_uppercase();
    SIGNATURES.binary_search_by(|(n, _)| n.cmp(&upper.as_str())).ok().map(|i| SIGNATURES[i].1)
}

/// Query returning `(routine, parameter)` rows of a database, in order.
pub fn routine_params_sql(dialect: Dialect, db: &str) -> Option<String> {
    let lit = dialect.quote_literal(db);
    Some(match dialect {
        Dialect::MySql => format!(
            "SELECT SPECIFIC_NAME, CONCAT_WS(' ', PARAMETER_MODE, PARAMETER_NAME, DTD_IDENTIFIER) \
             FROM information_schema.PARAMETERS WHERE SPECIFIC_SCHEMA = {lit} AND ORDINAL_POSITION > 0 \
             ORDER BY SPECIFIC_NAME, ORDINAL_POSITION"
        ),
        Dialect::Postgres => format!(
            "SELECT p.proname, pg_get_function_arguments(p.oid) FROM pg_proc p \
             JOIN pg_namespace n ON n.oid = p.pronamespace WHERE n.nspname = {lit} ORDER BY p.proname"
        ),
        Dialect::SqlServer => format!(
            "SELECT SPECIFIC_NAME, CONCAT(PARAMETER_NAME, ' ', DATA_TYPE) FROM {}.INFORMATION_SCHEMA.PARAMETERS \
             WHERE ORDINAL_POSITION > 0 ORDER BY SPECIFIC_NAME, ORDINAL_POSITION",
            dialect.quote_ident(db)
        ),
        Dialect::Sqlite => return None,
        Dialect::Oracle => format!(
            "SELECT object_name, argument_name || ' ' || in_out || ' ' || data_type FROM all_arguments \
             WHERE owner = {lit} AND package_name IS NULL AND position > 0 AND data_level = 0 ORDER BY object_name, position"
        ),
    })
}

#[cfg(test)]
mod hint_tests {
    use super::*;

    #[test]
    fn signatures_are_sorted() {
        assert!(SIGNATURES.windows(2).all(|w| w[0].0 < w[1].0));
        assert_eq!(builtin_signature("round"), Some("x, decimals"));
    }

    #[test]
    fn finds_the_call_and_argument() {
        assert_eq!(call_at("select concat('a,b', ", 21), Some(("concat".into(), 1)));
        assert_eq!(call_at("select round(abs(x), ", 21), Some(("round".into(), 1)));
        assert_eq!(call_at("call `p`(1, (2), ", 17), Some(("p".into(), 2)));
        assert_eq!(call_at("select abs(1) ", 14), None);
    }

    #[test]
    fn column_aliases_after_group_and_order() {
        let cat = SchemaCatalog::new();
        let sql = "SELECT a AS ours, count(*) total, b FROM t GROUP BY ";
        let labels: Vec<String> = complete(&cat, sql, sql.len(), None, Dialect::MySql)
            .items
            .into_iter()
            .filter(|s| s.detail == "column alias")
            .map(|s| s.label)
            .collect();
        assert_eq!(labels, ["ours", "total"]);
        let sql = "SELECT a AS ours FROM t WHERE ";
        assert!(complete(&cat, sql, sql.len(), None, Dialect::MySql).items.iter().all(|s| s.detail != "column alias"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn col(n: &str, t: &str) -> ColumnSummary {
        ColumnSummary { name: n.into(), data_type: t.into() }
    }

    fn catalog() -> SchemaCatalog {
        let mut c = SchemaCatalog::new();
        c.add_table("shop", "users", vec![col("id", "int"), col("name", "varchar(80)"), col("email", "varchar(255)"), col("order", "int")]);
        c.add_table(
            "shop",
            "orders",
            vec![col("id", "int"), col("user_id", "int"), col("total", "decimal(10,2)"), col("created_at", "datetime")],
        );
        c.add_view("shop", "active_users", vec![col("id", "int"), col("name", "varchar(80)")]);
        c.add_table("hr", "employees", vec![col("emp_id", "int"), col("salary", "decimal")]);
        c.routines.push("calc_tax".into());
        c
    }

    /// Complete at the `|` marker in `text`.
    fn at(text: &str, current: Option<&str>) -> Completions {
        at_d(text, current, Dialect::MySql)
    }
    fn at_d(text: &str, current: Option<&str>, d: Dialect) -> Completions {
        let pos = text.find('|').expect("marker");
        let sql = text.replacen('|', "", 1);
        complete(&catalog(), &sql, pos, current, d)
    }
    fn labels(c: &Completions) -> Vec<&str> {
        c.items.iter().map(|i| i.label.as_str()).collect()
    }
    fn kinds(c: &Completions, k: SuggestionKind) -> Vec<&str> {
        c.items.iter().filter(|i| i.kind == k).map(|i| i.label.as_str()).collect()
    }

    #[test]
    fn tables_after_from() {
        let c = at("SELECT * FROM |", Some("shop"));
        let mut t = kinds(&c, SuggestionKind::Table);
        t.sort();
        assert_eq!(t, vec!["orders", "users"]);
        assert_eq!(kinds(&c, SuggestionKind::View), vec!["active_users"]);
        assert!(kinds(&c, SuggestionKind::Database).contains(&"hr"));
        assert!(!labels(&c).contains(&"employees"));
        assert_eq!(c.replace_start, "SELECT * FROM ".len());
    }

    #[test]
    fn tables_prefix_and_substring_ranking() {
        let c = at("SELECT * FROM us|", Some("shop"));
        let l = labels(&c);
        assert_eq!(l[0], "users");
        assert!(l.contains(&"active_users"));
        let pos_users = l.iter().position(|x| *x == "users").unwrap();
        let pos_active = l.iter().position(|x| *x == "active_users").unwrap();
        assert!(pos_users < pos_active, "prefix match ranks first");
        assert_eq!(c.replace_start, "SELECT * FROM ".len());
    }

    #[test]
    fn tables_case_insensitive() {
        let c = at("select * from USE|", Some("shop"));
        assert_eq!(labels(&c)[0], "users");
    }

    #[test]
    fn tables_after_join_into_update_table() {
        for sql in [
            "SELECT * FROM users u JOIN |",
            "SELECT * FROM users u LEFT JOIN |",
            "INSERT INTO |",
            "UPDATE |",
            "DROP TABLE |",
            "DROP TABLE IF EXISTS |",
            "SELECT * FROM users, |",
        ] {
            let c = at(sql, Some("shop"));
            assert!(kinds(&c, SuggestionKind::Table).contains(&"orders"), "{sql}");
        }
    }

    #[test]
    fn after_table_name_suggests_keywords() {
        let c = at("SELECT * FROM users |", Some("shop"));
        assert!(labels(&c).contains(&"WHERE"));
        assert!(labels(&c).contains(&"GROUP BY"));
        assert!(kinds(&c, SuggestionKind::Table).is_empty());
    }

    #[test]
    fn tables_of_database() {
        let c = at("SELECT * FROM hr.|", Some("shop"));
        assert_eq!(labels(&c), vec!["employees"]);
        let c = at("SELECT * FROM hr.em|", None);
        assert_eq!(labels(&c), vec!["employees"]);
        assert_eq!(c.replace_start, "SELECT * FROM hr.".len());
    }

    #[test]
    fn use_suggests_databases() {
        let c = at("USE |", None);
        let mut l = labels(&c);
        l.sort();
        assert_eq!(l, vec!["hr", "shop"]);
    }

    #[test]
    fn alias_columns() {
        let c = at("SELECT u.| FROM users u", Some("shop"));
        assert_eq!(labels(&c), vec!["id", "name", "email", "order"]);
        let order = c.items.iter().find(|i| i.label == "order").unwrap();
        assert_eq!(order.insert_text, "`order`", "reserved word is quoted");
        assert_eq!(order.kind, SuggestionKind::Column);
    }

    #[test]
    fn alias_with_as_and_prefix() {
        let c = at("SELECT x.em| FROM users AS x", Some("shop"));
        assert_eq!(labels(&c), vec!["email"]);
        assert_eq!(c.replace_start, "SELECT x.".len());
    }

    #[test]
    fn alias_resolved_from_join_after_cursor_and_before() {
        let sql = "SELECT o.| FROM users u JOIN orders o ON o.user_id = u.id";
        let c = at(sql, Some("shop"));
        let mut l = labels(&c);
        l.sort();
        assert_eq!(l, vec!["created_at", "id", "total", "user_id"]);
    }

    #[test]
    fn alias_in_on_clause() {
        let c = at("SELECT * FROM users u JOIN orders o ON o.user_id = u.|", Some("shop"));
        assert!(labels(&c).contains(&"email"));
        assert!(!labels(&c).contains(&"total"));
    }

    #[test]
    fn table_name_qualifier_without_alias() {
        let c = at("SELECT orders.| FROM orders", Some("shop"));
        assert!(labels(&c).contains(&"total"));
    }

    #[test]
    fn qualified_db_table_columns() {
        let c = at("SELECT hr.employees.| FROM hr.employees", Some("shop"));
        assert_eq!(labels(&c).len(), 2);
        let c = at("SELECT e.| FROM hr.employees e", Some("shop"));
        assert!(labels(&c).contains(&"salary"));
    }

    #[test]
    fn unknown_qualifier_gives_nothing() {
        let c = at("SELECT zz.| FROM users u", Some("shop"));
        assert!(c.items.is_empty());
    }

    #[test]
    fn select_list_columns_functions_keywords() {
        let c = at("SELECT | FROM users", Some("shop"));
        let l = labels(&c);
        assert!(l.contains(&"email"));
        assert!(l.contains(&"COUNT"));
        assert!(l.contains(&"DISTINCT"));
        // columns first
        assert_eq!(c.items[0].kind, SuggestionKind::Column);
        let first_fn = c.items.iter().position(|i| i.kind == SuggestionKind::Function).unwrap();
        let last_col = c.items.iter().rposition(|i| i.kind == SuggestionKind::Column).unwrap();
        assert!(last_col < first_fn);
        assert!(l.contains(&"calc_tax"));
    }

    #[test]
    fn ambiguous_columns_are_qualified() {
        let c = at("SELECT | FROM users u JOIN orders o ON 1=1", Some("shop"));
        let l = labels(&c);
        assert!(l.contains(&"u.id"));
        assert!(l.contains(&"o.id"));
        assert!(l.contains(&"total"));
        let item = c.items.iter().find(|i| i.label == "o.id").unwrap();
        assert_eq!(item.insert_text, "o.id");
    }

    #[test]
    fn where_group_order_having_set() {
        for sql in [
            "SELECT * FROM orders WHERE |",
            "SELECT * FROM orders WHERE total > 5 AND |",
            "SELECT * FROM orders GROUP BY |",
            "SELECT * FROM orders ORDER BY |",
            "SELECT * FROM orders GROUP BY user_id HAVING |",
            "UPDATE orders SET |",
            "UPDATE orders SET total = 1, |",
        ] {
            let c = at(sql, Some("shop"));
            assert!(labels(&c).contains(&"user_id"), "{sql}");
        }
    }

    #[test]
    fn current_statement_only() {
        let c = at("SELECT * FROM users; SELECT | FROM orders", Some("shop"));
        assert!(labels(&c).contains(&"total"));
        assert!(!labels(&c).contains(&"email"));
        let c = at("SELECT | FROM orders; SELECT * FROM users", Some("shop"));
        assert!(labels(&c).contains(&"total"));
        assert!(!labels(&c).contains(&"email"));
    }

    #[test]
    fn subquery_scope() {
        let c = at("SELECT * FROM orders WHERE user_id IN (SELECT | FROM users)", Some("shop"));
        assert!(labels(&c).contains(&"email"));
        let c = at("SELECT * FROM orders WHERE user_id IN (SELECT id FROM users) AND |", Some("shop"));
        assert!(labels(&c).contains(&"total"));
    }

    #[test]
    fn insert_column_list() {
        let c = at("INSERT INTO orders (|", Some("shop"));
        assert_eq!(c.items.len(), 4);
        assert!(c.items.iter().all(|i| i.kind == SuggestionKind::Column));
        let c = at("INSERT INTO shop.users (id, na|", None);
        assert_eq!(labels(&c), vec!["name"]);
    }

    #[test]
    fn keywords_at_start() {
        let c = at("sel|", None);
        let l = labels(&c);
        assert_eq!(l[0], "SELECT");
        assert!(l.contains(&"sel"));
        let c = at("SELECT 1; cre|", None);
        assert!(labels(&c).contains(&"CREATE TABLE"));
    }

    #[test]
    fn nothing_inside_strings_and_comments() {
        assert!(at("SELECT * FROM users WHERE name = 'ab|c'", Some("shop")).items.is_empty());
        assert!(at("SELECT 1 -- note us|", Some("shop")).items.is_empty());
        assert!(at("SELECT /* us| */ 1", Some("shop")).items.is_empty());
        assert!(at("SELECT 'it''s us|", Some("shop")).items.is_empty());
        // After the comment ends on the next line completion works again.
        let c = at("SELECT 1 -- note\nFROM us|", Some("shop"));
        assert!(labels(&c).contains(&"users"));
    }

    #[test]
    fn strings_do_not_confuse_context() {
        let c = at("SELECT * FROM users WHERE name = 'from joe' AND |", Some("shop"));
        assert!(labels(&c).contains(&"email"));
    }

    #[test]
    fn quoted_identifier_prefix() {
        let c = at("SELECT * FROM `us|", Some("shop"));
        assert_eq!(c.replace_start, "SELECT * FROM ".len());
        assert_eq!(c.items[0].insert_text, "`users`");
    }

    #[test]
    fn backtick_alias_resolves() {
        let c = at("SELECT `u`.| FROM `users` `u`", Some("shop"));
        assert!(labels(&c).contains(&"email"));
    }

    #[test]
    fn dialect_quoting() {
        let mut cat = SchemaCatalog::new();
        cat.add_table("public", "Users", vec![col("Id", "int"), col("name", "text"), col("my col", "text")]);
        let sql = "SELECT  FROM \"Users\"";
        let c = complete(&cat, sql, 7, Some("public"), Dialect::Postgres);
        let id = c.items.iter().find(|i| i.label == "Id").unwrap();
        assert_eq!(id.insert_text, "\"Id\"");
        let name = c.items.iter().find(|i| i.label == "name").unwrap();
        assert_eq!(name.insert_text, "name");
        let my = c.items.iter().find(|i| i.label == "my col").unwrap();
        assert_eq!(my.insert_text, "\"my col\"");
        let c = complete(&cat, "SELECT  FROM [Users]", 7, Some("public"), Dialect::SqlServer);
        let my = c.items.iter().find(|i| i.label == "my col").unwrap();
        assert_eq!(my.insert_text, "[my col]");
    }

    #[test]
    fn dialect_specific_keywords_and_functions() {
        let c = at_d("SELECT | FROM t", None, Dialect::SqlServer);
        assert!(labels(&c).contains(&"GETDATE"));
        assert!(!labels(&c).contains(&"CURDATE"));
        let c = at_d("SELECT | FROM t", None, Dialect::MySql);
        assert!(labels(&c).contains(&"CURDATE"));
        let c = at_d("pra|", None, Dialect::Sqlite);
        assert!(labels(&c).contains(&"PRAGMA"));
        let c = at_d("SELECT * FROM t |", None, Dialect::Postgres);
        assert!(labels(&c).contains(&"RETURNING"));
        assert!(keywords(Dialect::MySql).contains(&"AUTO_INCREMENT"));
        assert!(!keywords(Dialect::Postgres).contains(&"AUTO_INCREMENT"));
        assert!(functions(Dialect::Postgres).contains(&"DATE_TRUNC"));
    }

    #[test]
    fn mysql_hash_comment_only_in_mysql() {
        assert!(at_d("SELECT 1 # us|", None, Dialect::MySql).items.is_empty());
        // In PostgreSQL `#` is an operator character, not a comment.
        assert!(!at_d("SELECT 1 # us|", None, Dialect::Postgres).items.is_empty());
    }

    #[test]
    fn tables_across_databases_when_no_current_db() {
        let c = at("SELECT * FROM emp|", None);
        assert_eq!(labels(&c)[0], "hr.employees");
        let item = &c.items[0];
        assert_eq!(item.insert_text, "hr.employees");
    }

    #[test]
    fn table_resolved_without_db_across_catalog() {
        // `employees` only exists in `hr`; unambiguous so it resolves even with current db `shop`.
        let c = at("SELECT | FROM employees", Some("shop"));
        assert!(labels(&c).contains(&"salary"));
    }

    #[test]
    fn cursor_clamped_and_multibyte_safe() {
        let cat = catalog();
        let sql = "SELECT 'é' FROM us";
        let c = complete(&cat, sql, 1000, Some("shop"), Dialect::MySql);
        assert!(labels(&c).contains(&"users"));
        let c = complete(&cat, "SELECT é", 9, None, Dialect::MySql); // inside é
        let _ = c;
        let c = complete(&cat, "", 0, None, Dialect::MySql);
        assert!(labels(&c).contains(&"SELECT"));
    }

    #[test]
    fn from_engine_objects() {
        use crate::db::meta::{RoutineInfo, TableInfo};
        let objects = DbObjects {
            tables: vec![TableInfo { name: "t1".into(), ..Default::default() }],
            views: vec!["v1".into()],
            procedures: vec![RoutineInfo { name: "p1".into(), ..Default::default() }],
            ..Default::default()
        };
        let mut cols = BTreeMap::new();
        cols.insert(
            "t1".to_string(),
            vec![ColumnInfo { name: "a".into(), column_type: "int".into(), data_type: "int".into(), ..Default::default() }],
        );
        let mut cat = SchemaCatalog::new();
        cat.add_objects("d", &objects, &cols);
        assert_eq!(cat.tables[&("d".to_string(), "t1".to_string())][0].name, "a");
        assert!(cat.views.contains(&("d".to_string(), "v1".to_string())));
        assert_eq!(cat.routines, vec!["p1"]);
        assert_eq!(cat.databases, vec!["d"]);
    }

    #[test]
    fn limit_and_dedupe() {
        let c = at("|", None);
        assert!(c.items.len() <= MAX_SUGGESTIONS);
        let mut seen = BTreeSet::new();
        for i in &c.items {
            assert!(seen.insert((i.label.clone(), i.kind as u8)));
        }
    }
}
