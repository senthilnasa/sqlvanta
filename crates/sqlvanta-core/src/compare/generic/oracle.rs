//! Oracle: schema to schema, from the data dictionary.
//!
//! Tables are altered column by column; code, views and synonyms are replaced
//! with the source's definition. Oracle commits every DDL statement, so there
//! is no transaction around a script: a failure leaves what ran before it.

use std::collections::{BTreeMap, BTreeSet};

use super::{canonical, children, topo, Builder, Mode, Part, Step};
use crate::backup::oracle::unqualify;
use crate::compare::schema::{ApplyFailure, ApplyReport, DiffKind, SchemaCompareOptions, SchemaDiff};
use crate::db::meta::ColumnInfo;
use crate::db::CancelToken;
use crate::engine::oracle::{self as ora, OraConn};
use crate::engine::{Dialect, Session};
use crate::{Error, Result};

// Phases, in execution order.
const DROP_TRIGGER: u16 = 1;
const DROP_VIEW: u16 = 2;
const DROP_FOREIGN_KEY: u16 = 3;
const DROP_CONSTRAINT: u16 = 4;
const DROP_INDEX: u16 = 5;
const TYPE: u16 = 10;
const SEQUENCE: u16 = 20;
const SYNONYM: u16 = 25;
const CODE: u16 = 30;
const TABLE: u16 = 40;
const COLUMN: u16 = 50;
const KEY: u16 = 60;
const INDEX: u16 = 65;
const FOREIGN_KEY: u16 = 70;
const COMMENT: u16 = 75;
const VIEW: u16 = 80;
const TRIGGER: u16 = 90;
const DROP_CODE: u16 = 92;
const DROP_TABLE: u16 = 95;
const DROP_TYPE: u16 = 98;

fn q(name: &str) -> String {
    Dialect::Oracle.quote_ident(name)
}

fn lit(v: &str) -> String {
    Dialect::Oracle.quote_literal(v)
}

fn text(r: &[Option<String>], i: usize) -> String {
    r.get(i).cloned().flatten().unwrap_or_default()
}

#[derive(Clone, Default)]
struct Constraint {
    /// Empty for a name the server made up.
    name: String,
    actual: String,
    /// `P`, `U`, `C` or `R`.
    kind: String,
    columns: String,
    /// What follows the column list, or the check condition.
    rest: String,
    /// The referenced table and key, for `R`.
    references: (String, String),
}

impl Constraint {
    /// What identifies it on both sides.
    fn key(&self) -> String {
        match self.kind.as_str() {
            "P" => "primary key".into(),
            "U" => format!("unique ({})", self.columns),
            "R" => format!("foreign key ({})", self.columns),
            _ if !self.name.is_empty() => self.name.clone(),
            _ => format!("check ({})", canonical(&self.rest, false)),
        }
    }

    fn body(&self) -> String {
        let body = match self.kind.as_str() {
            "P" => format!("PRIMARY KEY ({})", self.columns),
            "U" => format!("UNIQUE ({})", self.columns),
            "R" => format!("FOREIGN KEY ({}) {}", self.columns, self.rest),
            _ => format!("CHECK ({})", self.rest),
        };
        match self.kind.as_str() {
            "P" | "U" => format!("{body}{}", self.rest),
            _ => body,
        }
    }

    fn clause(&self) -> String {
        if self.name.is_empty() {
            self.body()
        } else {
            format!("CONSTRAINT {} {}", q(&self.name), self.body())
        }
    }

    fn label(&self) -> &'static str {
        match self.kind.as_str() {
            "R" => "Foreign key",
            "C" => "Check",
            _ => "Key",
        }
    }
}

#[derive(Default)]
struct Table {
    columns: Vec<ColumnInfo>,
    constraints: Vec<Constraint>,
    /// Name to `CREATE INDEX`.
    indexes: BTreeMap<String, String>,
    comment: String,
    temporary: bool,
    ddl: String,
}

#[derive(Clone)]
struct Sequence {
    options: String,
    next: String,
}

#[derive(Default)]
struct Unit {
    /// `CREATE OR REPLACE ...` statements: the specification, then the body.
    parts: Vec<String>,
}

#[derive(Default)]
struct Side {
    tables: BTreeMap<String, Table>,
    sequences: BTreeMap<String, Sequence>,
    synonyms: BTreeMap<String, String>,
    types: BTreeMap<String, Unit>,
    views: BTreeMap<String, String>,
    mviews: BTreeMap<String, (String, String)>,
    /// Functions, procedures and packages, by kind.
    code: BTreeMap<(u8, String), Unit>,
    /// Name to (statement, enabled).
    triggers: BTreeMap<String, (String, bool)>,
    /// `(dependent, dependency)` names inside the schema.
    depends: Vec<(String, String)>,
    /// Types that table columns use.
    used_types: BTreeSet<String>,
}

const FUNCTION: u8 = 0;
const PROCEDURE: u8 = 1;
const PACKAGE: u8 = 2;

async fn rows(c: &OraConn, sql: &str, owner: &str) -> Result<Vec<Vec<Option<String>>>> {
    c.rows(sql, vec![ora::text(owner)]).await
}

/// `DBMS_METADATA` without the schema's name and the closing `;`.
async fn metadata(c: &OraConn, kind: &'static str, owner: &str, name: &str) -> Result<String> {
    let (o, n) = (owner.to_string(), name.to_string());
    let ddl = c.call(move |c| ora::get_ddl(c, kind, &o, &n)).await?;
    Ok(unqualify(&ddl, owner).trim().trim_end_matches([';', '/']).trim_end().to_string())
}

async fn load(c: &mut OraConn, owner: &str, opts: &SchemaCompareOptions) -> Result<Side> {
    let mut side = Side::default();
    if c.rows("SELECT 1 FROM all_users WHERE username = :1", vec![ora::text(owner)]).await?.is_empty() {
        return Err(Error::invalid(format!("The schema '{owner}' does not exist")));
    }
    for r in rows(c, "SELECT name, referenced_name FROM all_dependencies WHERE owner = :1 AND referenced_owner = :1", owner).await? {
        side.depends.push((text(&r, 0), text(&r, 1)));
    }
    if opts.tables {
        load_tables(c, owner, &mut side).await?;
        for r in rows(
            c,
            "SELECT sequence_name, increment_by, min_value, max_value, cache_size, cycle_flag, order_flag, last_number \
             FROM all_sequences WHERE sequence_owner = :1 AND sequence_name NOT LIKE 'ISEQ$$%'",
            owner,
        )
        .await?
        {
            let cache = text(&r, 4);
            let cache = if cache == "0" { "NOCACHE".into() } else { format!("CACHE {cache}") };
            let cycle = if text(&r, 5) == "Y" { "CYCLE" } else { "NOCYCLE" };
            let order = if text(&r, 6) == "Y" { "ORDER" } else { "NOORDER" };
            let options = format!("INCREMENT BY {} MINVALUE {} MAXVALUE {} {cache} {cycle} {order}", text(&r, 1), text(&r, 2), text(&r, 3));
            side.sequences.insert(text(&r, 0), Sequence { options, next: text(&r, 7) });
        }
        for r in rows(c, "SELECT synonym_name, table_owner, table_name, db_link FROM all_synonyms WHERE owner = :1", owner).await? {
            let (on, mut target, link) = (text(&r, 1), q(&text(&r, 2)), text(&r, 3));
            // A synonym for its own schema keeps pointing at its own schema.
            if on != owner && !on.is_empty() {
                target = format!("{}.{target}", q(&on));
            }
            if !link.is_empty() {
                target = format!("{target}@{link}");
            }
            side.synonyms.insert(text(&r, 0), target);
        }
    }

    // Source text of types, code and triggers in one read.
    let mut sources: BTreeMap<(String, String), String> = BTreeMap::new();
    for r in rows(c, "SELECT type, name, text FROM all_source WHERE owner = :1 ORDER BY type, name, line", owner).await? {
        sources.entry((text(&r, 0), text(&r, 1))).or_default().push_str(&text(&r, 2));
    }
    for ((kind, name), source) in &sources {
        if name.starts_with("SYS_") || name.starts_with("BIN$") {
            continue;
        }
        let sql = format!("CREATE OR REPLACE {}", unqualify(source.trim_end(), owner).trim_end_matches('/').trim_end());
        // Bodies sort after their specifications.
        match kind.as_str() {
            "TYPE" | "TYPE BODY" if opts.tables => side.types.entry(name.clone()).or_default().parts.push(sql),
            "FUNCTION" if opts.routines => side.code.entry((FUNCTION, name.clone())).or_default().parts.push(sql),
            "PROCEDURE" if opts.routines => side.code.entry((PROCEDURE, name.clone())).or_default().parts.push(sql),
            "PACKAGE" | "PACKAGE BODY" if opts.routines => side.code.entry((PACKAGE, name.clone())).or_default().parts.push(sql),
            "TRIGGER" if opts.triggers => {
                side.triggers.insert(name.clone(), (sql, true));
            }
            _ => {}
        }
    }
    for r in rows(c, "SELECT trigger_name, status FROM all_triggers WHERE owner = :1", owner).await? {
        if let Some(t) = side.triggers.get_mut(&text(&r, 0)) {
            t.1 = text(&r, 1) == "ENABLED";
        }
    }
    if opts.views {
        let mut columns: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for r in rows(
            c,
            "SELECT c.table_name, c.column_name FROM all_tab_columns c JOIN all_views v ON v.owner = c.owner AND \
             v.view_name = c.table_name WHERE c.owner = :1 ORDER BY c.table_name, c.column_id",
            owner,
        )
        .await?
        {
            columns.entry(text(&r, 0)).or_default().push(q(&text(&r, 1)));
        }
        for r in rows(c, "SELECT view_name, text FROM all_views WHERE owner = :1", owner).await? {
            let name = text(&r, 0);
            let list = columns.get(&name).map(|c| format!(" ({})", c.join(", "))).unwrap_or_default();
            let body = unqualify(&text(&r, 1), owner);
            let sql = format!("CREATE OR REPLACE FORCE VIEW {}{list} AS\n{}", q(&name), body.trim().trim_end_matches(';'));
            side.views.insert(name, sql);
        }
        // From the dictionary: `DBMS_METADATA` takes minutes over these.
        let sql = "SELECT mview_name, query, refresh_method, refresh_mode, rewrite_enabled FROM all_mviews WHERE owner = :1";
        for r in rows(c, sql, owner).await? {
            let name = text(&r, 0);
            let refresh = match text(&r, 2).as_str() {
                "NEVER" => "NEVER REFRESH".to_string(),
                method => format!("REFRESH {method} ON {}", if text(&r, 3) == "COMMIT" { "COMMIT" } else { "DEMAND" }),
            };
            let rewrite = if text(&r, 4) == "Y" { " ENABLE QUERY REWRITE" } else { "" };
            let query = unqualify(&text(&r, 1), owner);
            let query = query.trim().trim_end_matches(';');
            let cmp = format!("{} {refresh}{rewrite}", canonical(query, false));
            let ddl = format!("CREATE MATERIALIZED VIEW {} BUILD IMMEDIATE {refresh}{rewrite} AS\n{query}", q(&name));
            side.mviews.insert(name, (ddl, cmp));
        }
    }
    Ok(side)
}

async fn load_tables(c: &mut OraConn, owner: &str, side: &mut Side) -> Result<()> {
    let list = rows(
        c,
        "SELECT t.table_name, t.temporary, m.comments FROM all_tables t LEFT JOIN all_tab_comments m ON m.owner = t.owner AND \
         m.table_name = t.table_name WHERE t.owner = :1 AND t.secondary = 'N' AND t.nested = 'NO' AND t.table_name NOT LIKE 'BIN$%' \
         AND t.table_name NOT LIKE 'AQ$%' AND (t.iot_type IS NULL OR t.iot_type = 'IOT') AND NOT EXISTS (SELECT 1 FROM all_mviews v \
         WHERE v.owner = t.owner AND v.mview_name = t.table_name)",
        owner,
    )
    .await?;
    let mut columns: BTreeMap<String, Vec<ColumnInfo>> = BTreeMap::new();
    for (table, mut column) in c.bare_columns(owner, None).await? {
        // A default such as `"A"."IDS"."NEXTVAL"` means this schema's sequence.
        column.default = column.default.map(|d| unqualify(&d, owner));
        column.generation_expression = unqualify(&column.generation_expression, owner);
        columns.entry(table).or_default().push(column);
    }
    c.run(
        "BEGIN DBMS_METADATA.SET_TRANSFORM_PARAM(DBMS_METADATA.SESSION_TRANSFORM, 'CONSTRAINTS', FALSE, 'TABLE'); \
         DBMS_METADATA.SET_TRANSFORM_PARAM(DBMS_METADATA.SESSION_TRANSFORM, 'REF_CONSTRAINTS', FALSE, 'TABLE'); END;",
    )
    .await?;
    for r in &list {
        let name = text(r, 0);
        let table = Table {
            columns: columns.remove(&name).unwrap_or_default(),
            comment: text(r, 2),
            temporary: text(r, 1) == "Y",
            ..Default::default()
        };
        side.tables.insert(name, table);
    }
    for r in rows(c, "SELECT DISTINCT data_type FROM all_tab_columns WHERE owner = :1 AND data_type_owner = :1", owner).await? {
        side.used_types.insert(text(&r, 0));
    }

    let mut key_columns: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for r in rows(c, "SELECT constraint_name, column_name FROM all_cons_columns WHERE owner = :1 ORDER BY constraint_name, position", owner)
        .await?
    {
        key_columns.entry(text(&r, 0)).or_default().push(q(&text(&r, 1)));
    }
    let found = rows(
        c,
        "SELECT c.table_name, c.constraint_name, c.constraint_type, c.search_condition_vc, c.generated, c.delete_rule, \
         c.deferrable, c.deferred, c.status, c.r_owner, c.r_constraint_name, r.table_name, c.index_name FROM all_constraints c \
         LEFT JOIN all_constraints r ON r.owner = c.r_owner AND r.constraint_name = c.r_constraint_name \
         WHERE c.owner = :1 AND c.constraint_type IN ('P', 'U', 'C', 'R') ORDER BY c.table_name, c.constraint_name",
        owner,
    )
    .await?;
    let mut backing: BTreeSet<String> = BTreeSet::new();
    for r in found {
        let (table, actual, kind, condition) = (text(&r, 0), text(&r, 1), text(&r, 2), text(&r, 3));
        backing.insert(text(&r, 12));
        // `NOT NULL` is part of the column.
        if kind == "C" && ora::is_not_null_check(&condition) {
            continue;
        }
        let Some(t) = side.tables.get_mut(&table) else { continue };
        let mut con = Constraint {
            name: if text(&r, 4) == "GENERATED NAME" { String::new() } else { actual.clone() },
            columns: key_columns.get(&actual).map(|c| c.join(", ")).unwrap_or_default(),
            actual,
            kind,
            ..Default::default()
        };
        let mut state = String::new();
        if text(&r, 6) == "DEFERRABLE" {
            state.push_str(" DEFERRABLE");
            if text(&r, 7) == "DEFERRED" {
                state.push_str(" INITIALLY DEFERRED");
            }
        }
        if text(&r, 8) == "DISABLED" {
            state.push_str(" DISABLE");
        }
        con.rest = match con.kind.as_str() {
            "R" => {
                let (r_owner, r_key, r_table) = (text(&r, 9), text(&r, 10), text(&r, 11));
                let other = if r_owner == owner { q(&r_table) } else { format!("{}.{}", q(&r_owner), q(&r_table)) };
                let columns = if r_owner == owner {
                    key_columns.get(&r_key).cloned().unwrap_or_default()
                } else {
                    let sql = "SELECT column_name FROM all_cons_columns WHERE owner = :1 AND constraint_name = :2 ORDER BY position";
                    c.rows(sql, vec![ora::text(&r_owner), ora::text(&r_key)]).await?.iter().map(|r| q(&text(r, 0))).collect()
                };
                if r_owner == owner {
                    con.references = (r_table, r_key);
                }
                let rule = match text(&r, 5).as_str() {
                    "CASCADE" => " ON DELETE CASCADE",
                    "SET NULL" => " ON DELETE SET NULL",
                    _ => "",
                };
                format!("REFERENCES {other} ({}){rule}{state}", columns.join(", "))
            }
            "C" => unqualify(&condition, owner),
            _ => state,
        };
        t.constraints.push(con);
    }

    let mut parts: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut expressions: BTreeMap<(String, String), String> = BTreeMap::new();
    for r in rows(c, "SELECT index_name, column_position, column_expression FROM all_ind_expressions WHERE index_owner = :1", owner).await?
    {
        expressions.insert((text(&r, 0), text(&r, 1)), unqualify(&text(&r, 2), owner));
    }
    for r in rows(
        c,
        "SELECT index_name, column_position, column_name, descend FROM all_ind_columns WHERE index_owner = :1 \
         ORDER BY index_name, column_position",
        owner,
    )
    .await?
    {
        let name = text(&r, 0);
        let mut part = expressions.get(&(name.clone(), text(&r, 1))).cloned().unwrap_or_else(|| q(&text(&r, 2)));
        if text(&r, 3) == "DESC" {
            part.push_str(" DESC");
        }
        parts.entry(name).or_default().push(part);
    }
    for r in rows(
        c,
        "SELECT table_name, index_name, uniqueness, index_type FROM all_indexes WHERE owner = :1 AND table_owner = :1 \
         AND index_type NOT IN ('LOB', 'IOT - TOP', 'DOMAIN')",
        owner,
    )
    .await?
    {
        let (table, name) = (text(&r, 0), text(&r, 1));
        let Some(t) = side.tables.get_mut(&table) else { continue };
        if backing.contains(&name) {
            continue;
        }
        let word = if text(&r, 3).contains("BITMAP") {
            "BITMAP "
        } else if text(&r, 2) == "UNIQUE" {
            "UNIQUE "
        } else {
            ""
        };
        let columns = parts.get(&name).map(|p| p.join(", ")).unwrap_or_default();
        let sql = format!("CREATE {word}INDEX {} ON {} ({columns})", q(&name), q(&table));
        t.indexes.insert(name, sql);
    }
    let names: Vec<String> = side.tables.keys().cloned().collect();
    for name in names {
        let ddl = metadata(c, "TABLE", owner, &name).await?;
        if let Some(t) = side.tables.get_mut(&name) {
            t.ddl = ddl;
        }
    }
    Ok(())
}

fn identity(c: &ColumnInfo) -> Option<&'static str> {
    match c.extra.as_str() {
        "auto_increment identity always" => Some("ALWAYS"),
        "auto_increment identity by default" => Some("BY DEFAULT"),
        _ => None,
    }
}

fn column_def(c: &ColumnInfo) -> String {
    let mut s = format!("{} {}", q(&c.name), c.column_type);
    if !c.generation_expression.is_empty() {
        s.push_str(&format!(" GENERATED ALWAYS AS ({}) VIRTUAL", c.generation_expression));
    } else if let Some(mode) = identity(c) {
        s.push_str(&format!(" GENERATED {mode} AS IDENTITY"));
    } else if let Some(d) = &c.default {
        s.push_str(&format!(" DEFAULT {d}"));
    }
    if !c.nullable && identity(c).is_none() {
        s.push_str(" NOT NULL");
    }
    s
}

/// `name(a,b)` as its parts.
fn sized(t: &str) -> (String, Vec<i64>) {
    let (Some(a), Some(b)) = (t.find('('), t.find(')')) else { return (t.to_string(), Vec::new()) };
    let args = t[a + 1..b].split([',', ' ']).filter_map(|p| p.parse().ok()).collect();
    (format!("{}{}", &t[..a], &t[b + 1..]), args)
}

/// Whether every value of type `old` fits type `new`.
fn widens(old: &str, new: &str) -> bool {
    let ((ob, oa), (nb, na)) = (sized(old), sized(new));
    let arg = |a: &[i64], i: usize, or: i64| a.get(i).copied().unwrap_or(or);
    match (ob.as_str(), nb.as_str()) {
        ("NUMBER" | "INTEGER", "NUMBER") if na.is_empty() && !new.contains('(') => true,
        ("NUMBER", "NUMBER") => {
            !oa.is_empty() && arg(&na, 1, 0) >= arg(&oa, 1, 0) && arg(&na, 0, 38) - arg(&na, 1, 0) >= arg(&oa, 0, 38) - arg(&oa, 1, 0)
        }
        ("VARCHAR2" | "CHAR", "VARCHAR2") | ("CHAR", "CHAR") | ("NVARCHAR2" | "NCHAR", "NVARCHAR2") => {
            // Character lengths are not byte lengths.
            (!old.contains("CHAR)") || new.contains("CHAR)") || old.starts_with('N')) && arg(&na, 0, 1) >= arg(&oa, 0, 1)
        }
        _ => ob == nb && na.iter().zip(&oa).all(|(n, o)| n >= o),
    }
}

/// Types `ALTER TABLE ... MODIFY` cannot change to or from.
fn fixed_type(t: &str) -> bool {
    ["CLOB", "NCLOB", "BLOB", "JSON", "XMLTYPE", "LONG", "VECTOR"].iter().any(|k| t.starts_with(k))
}

/// The statements that change column `old` into `new`.
fn alter_column(b: &mut Builder, item: usize, table: &str, new: &ColumnInfo, old: &ColumnInfo) {
    let head = format!("ALTER TABLE {} MODIFY", q(table));
    let column = q(&new.name);
    let virtual_now = !new.generation_expression.is_empty();
    if virtual_now != !old.generation_expression.is_empty() {
        b.refuse(Mode::Both, item, format!("column {} changes between stored and virtual", new.name));
        return;
    }
    if new.column_type != old.column_type {
        if fixed_type(&new.column_type) || fixed_type(&old.column_type) {
            b.refuse(Mode::Both, item, format!("Oracle cannot change {} from {} to {}", new.name, old.column_type, new.column_type));
            return;
        }
        let loss = (!widens(&old.column_type, &new.column_type))
            .then(|| format!("column {} changes from {} to {}", new.name, old.column_type, new.column_type));
        b.lossy_step(Mode::Both, (COLUMN, 1), item, format!("{head} ({column} {})", new.column_type), loss.as_deref());
    }
    if virtual_now {
        if new.generation_expression != old.generation_expression {
            let sql = format!("{head} ({column} GENERATED ALWAYS AS ({}) VIRTUAL)", new.generation_expression);
            b.step(Mode::Both, (COLUMN, 2), item, sql);
        }
        return;
    }
    match (identity(old), identity(new)) {
        (None, Some(_)) => {
            b.refuse(Mode::Both, item, format!("Oracle cannot turn the existing column {} into an identity", new.name));
            return;
        }
        (Some(_), None) => b.step(Mode::Both, (COLUMN, 2), item, format!("{head} {column} DROP IDENTITY")),
        (Some(a), Some(n)) if a != n => {
            b.step(Mode::Both, (COLUMN, 2), item, format!("{head} {column} GENERATED {n} AS IDENTITY"));
        }
        _ => {}
    }
    if identity(new).is_none() && new.default != old.default {
        let value = new.default.as_deref().unwrap_or("NULL");
        b.step(Mode::Both, (COLUMN, 3), item, format!("{head} ({column} DEFAULT {value})"));
    }
    if new.nullable != old.nullable && identity(new).is_none() {
        let word = if new.nullable { "NULL" } else { "NOT NULL" };
        b.step(Mode::Both, (COLUMN, 4), item, format!("{head} ({column} {word})"));
    }
}

fn names<'a, K: Ord, V>(a: &'a BTreeMap<K, V>, b: &'a BTreeMap<K, V>) -> BTreeSet<&'a K> {
    a.keys().chain(b.keys()).collect()
}

/// The `NOT NULL` of a table's columns, which its `ddl` comes without.
fn mandatory<'a>(name: &'a str, t: &'a Table) -> impl Iterator<Item = String> + 'a {
    t.columns.iter().filter(|c| !c.nullable && identity(c).is_none()).map(move |c| ora::set_not_null(name, &c.name, "", true))
}

fn table_text(name: &str, t: &Table) -> String {
    let mut s = format!("{};\n", t.ddl);
    mandatory(name, t).for_each(|m| s.push_str(&format!("{m};\n")));
    for c in &t.constraints {
        s.push_str(&format!("ALTER TABLE {} ADD {};\n", q(name), c.clause()));
    }
    for i in t.indexes.values() {
        s.push_str(&format!("{i};\n"));
    }
    if !t.comment.is_empty() {
        s.push_str(&format!("COMMENT ON TABLE {} IS {};\n", q(name), lit(&t.comment)));
    }
    s
}

fn comment_sql(table: &str, column: Option<&str>, comment: &str) -> String {
    match column {
        Some(c) => format!("COMMENT ON COLUMN {}.{} IS {}", q(table), q(c), lit(comment)),
        None => format!("COMMENT ON TABLE {} IS {}", q(table), lit(comment)),
    }
}

fn add_constraint(b: &mut Builder, item: usize, table: &str, c: &Constraint) {
    let phase = if c.kind == "R" { FOREIGN_KEY } else { KEY };
    b.step(Mode::Both, (phase, 0), item, format!("ALTER TABLE {} ADD {}", q(table), c.clause()));
}

fn drop_constraint(b: &mut Builder, mode: Mode, item: usize, table: &str, c: &Constraint) {
    let phase = if c.kind == "R" { DROP_FOREIGN_KEY } else { DROP_CONSTRAINT };
    b.step(mode, (phase, 0), item, format!("ALTER TABLE {} DROP CONSTRAINT {}", q(table), q(&c.actual)));
}

fn tables(b: &mut Builder, a: &Side, z: &Side, opts: &SchemaCompareOptions) {
    // Items first, so that a key's change can touch the tables that use it.
    let mut items: BTreeMap<&String, usize> = BTreeMap::new();
    for name in names(&a.tables, &z.tables) {
        let (s, t) = (a.tables.get(name), z.tables.get(name));
        let item = b.item(DiffKind::Table, name, s.map(|s| table_text(name, s)), t.map(|t| table_text(name, t)));
        items.insert(name, item);
    }
    for (name, &item) in &items {
        let name = name.as_str();
        match (a.tables.get(name), z.tables.get(name)) {
            (Some(s), None) => {
                b.step(Mode::Both, (TABLE, 0), item, &s.ddl);
                mandatory(name, s).for_each(|m| b.step(Mode::Both, (TABLE, 0), item, m));
                s.constraints.iter().for_each(|c| add_constraint(b, item, name, c));
                for i in s.indexes.values() {
                    b.step(Mode::Both, (INDEX, 0), item, i);
                }
                if !opts.ignore_comments {
                    if !s.comment.is_empty() {
                        b.step(Mode::Both, (COMMENT, 0), item, comment_sql(name, None, &s.comment));
                    }
                    for c in s.columns.iter().filter(|c| !c.comment.is_empty()) {
                        b.step(Mode::Both, (COMMENT, 0), item, comment_sql(name, Some(&c.name), &c.comment));
                    }
                }
            }
            (None, Some(t)) => {
                // Foreign keys first, so that tables can go in any order.
                for c in t.constraints.iter().filter(|c| c.kind == "R") {
                    drop_constraint(b, Mode::Full, item, name, c);
                }
                let sql = format!("DROP TABLE {} CASCADE CONSTRAINTS PURGE", q(name));
                b.lossy_step(Mode::Full, (DROP_TABLE, 0), item, sql, Some(&format!("drops table {name} and its rows")));
            }
            (Some(s), Some(t)) => table_changes(b, item, name, s, t, z, &items, opts),
            (None, None) => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn table_changes(
    b: &mut Builder,
    item: usize,
    name: &str,
    s: &Table,
    t: &Table,
    target: &Side,
    items: &BTreeMap<&String, usize>,
    opts: &SchemaCompareOptions,
) {
    if s.temporary != t.temporary {
        b.refuse(Mode::Both, item, "one is a temporary table and the other is not");
        return;
    }
    let mut kids = Vec::new();
    let part = |c: &ColumnInfo| {
        let comment = if opts.ignore_comments { String::new() } else { c.comment.clone() };
        let shown = if comment.is_empty() { column_def(c) } else { format!("{} -- {comment}", column_def(c)) };
        Part { key: c.name.clone(), name: c.name.clone(), cmp: shown.clone(), text: shown }
    };
    let (sc, tc): (Vec<Part>, Vec<Part>) = (s.columns.iter().map(part).collect(), t.columns.iter().map(part).collect());
    children(&mut kids, "Column", &sc, &tc);
    for c in &s.columns {
        match t.columns.iter().find(|x| x.name == c.name) {
            None => {
                b.step(Mode::Both, (COLUMN, 0), item, format!("ALTER TABLE {} ADD ({})", q(name), column_def(c)));
                if !opts.ignore_comments && !c.comment.is_empty() {
                    b.step(Mode::Both, (COMMENT, 0), item, comment_sql(name, Some(&c.name), &c.comment));
                }
            }
            Some(old) => {
                alter_column(b, item, name, c, old);
                if !opts.ignore_comments && c.comment != old.comment {
                    b.step(Mode::Both, (COMMENT, 0), item, comment_sql(name, Some(&c.name), &c.comment));
                }
            }
        }
    }
    for c in t.columns.iter().filter(|c| !s.columns.iter().any(|x| x.name == c.name)) {
        let sql = format!("ALTER TABLE {} DROP COLUMN {}", q(name), q(&c.name));
        b.lossy_step(Mode::Full, (COLUMN, 5), item, sql, Some(&format!("drops column {} and its values", c.name)));
    }
    if !opts.ignore_comments && s.comment != t.comment {
        b.step(Mode::Both, (COMMENT, 0), item, comment_sql(name, None, &s.comment));
    }

    let cpart = |c: &Constraint| Part { key: c.key(), name: c.key(), cmp: canonical(&c.body(), false), text: c.clause() };
    for label in ["Key", "Foreign key", "Check"] {
        let list = |t: &Table| t.constraints.iter().filter(|c| c.label() == label).map(cpart).collect::<Vec<_>>();
        children(&mut kids, label, &list(s), &list(t));
    }
    for c in &s.constraints {
        match t.constraints.iter().find(|x| x.key() == c.key()) {
            None => add_constraint(b, item, name, c),
            Some(old) if canonical(&old.body(), false) != canonical(&c.body(), false) => {
                drop_key(b, Mode::Both, item, name, old, target, items);
                add_constraint(b, item, name, c);
            }
            Some(_) => {}
        }
    }
    for c in t.constraints.iter().filter(|c| !s.constraints.iter().any(|x| x.key() == c.key())) {
        drop_key(b, Mode::Full, item, name, c, target, items);
    }

    let ipart = |(n, sql): (&String, &String)| Part::new(n.clone(), sql.clone());
    children(&mut kids, "Index", &s.indexes.iter().map(ipart).collect::<Vec<_>>(), &t.indexes.iter().map(ipart).collect::<Vec<_>>());
    for (n, sql) in &s.indexes {
        match t.indexes.get(n) {
            None => b.step(Mode::Both, (INDEX, 0), item, sql),
            Some(old) if old != sql => {
                b.step(Mode::Both, (DROP_INDEX, 0), item, format!("DROP INDEX {}", q(n)));
                b.step(Mode::Both, (INDEX, 0), item, sql);
            }
            Some(_) => {}
        }
    }
    for n in t.indexes.keys().filter(|n| !s.indexes.contains_key(*n)) {
        b.step(Mode::Full, (DROP_INDEX, 0), item, format!("DROP INDEX {}", q(n)));
    }
    b.items[item].children = kids;
}

/// Drop a constraint; a key takes the foreign keys that use it down first and
/// puts them back afterwards.
fn drop_key(b: &mut Builder, mode: Mode, item: usize, table: &str, c: &Constraint, target: &Side, items: &BTreeMap<&String, usize>) {
    if matches!(c.kind.as_str(), "P" | "U") {
        for (other, t) in &target.tables {
            if !items.contains_key(other) {
                continue;
            }
            for f in t.constraints.iter().filter(|f| f.kind == "R" && f.references == (table.to_string(), c.actual.clone())) {
                drop_constraint(b, mode, item, other, f);
                // Put back as it was; a changed one is added by its table.
                let sql = format!("ALTER TABLE {} ADD {}", q(other), f.clause());
                b.step(mode, (FOREIGN_KEY, 0), item, sql);
            }
        }
    }
    drop_constraint(b, mode, item, table, c);
}

/// An object replaced as a whole. `drop` removes one that only the target has.
#[allow(clippy::too_many_arguments)]
fn replace(
    b: &mut Builder,
    kind: DiffKind,
    name: &str,
    source: Option<&[String]>,
    target: Option<&[String]>,
    create: (u16, u32),
    drop: (u16, u32),
    drop_sql: String,
) -> usize {
    let show = |p: &[String]| p.iter().map(|s| format!("{s}\n/\n")).collect::<String>();
    let item = b.item(kind, name, source.map(show), target.map(show));
    match (source, target) {
        (Some(s), t) => {
            for (i, sql) in s.iter().enumerate() {
                let same = t.and_then(|t| t.get(i)).is_some_and(|old| canonical(old, true) == canonical(sql, true));
                if !same {
                    b.step(Mode::Both, (create.0, create.1 + i as u32), item, sql);
                }
            }
            // A body the source does not have goes.
            if t.is_some_and(|t| t.len() > s.len()) {
                let word = kind.keyword();
                b.step(Mode::Full, drop, item, format!("DROP {word} BODY {}", q(name)));
            }
        }
        (None, Some(_)) => b.step(Mode::Full, drop, item, drop_sql),
        (None, None) => {}
    }
    item
}

fn build(a: &Side, z: &Side, source: &str, db: &str, opts: &SchemaCompareOptions) -> SchemaDiff {
    let mut b = Builder::default();
    let nodes: Vec<String> = a.depends.iter().flat_map(|(x, y)| [x.clone(), y.clone()]).collect::<BTreeSet<_>>().into_iter().collect();
    let order = topo(&nodes, &a.depends);
    let rank = |n: &str| order.get(n).copied().unwrap_or(0) * 2;

    for name in names(&a.types, &z.types) {
        let parts = |s: &Side| s.types.get(name).map(|u| u.parts.clone());
        let (s, t) = (parts(a), parts(z));
        let drop = format!("DROP TYPE {}", q(name));
        let item = replace(&mut b, DiffKind::Type, name, s.as_deref(), t.as_deref(), (TYPE, rank(name)), (DROP_TYPE, 0), drop);
        let changed =
            matches!((&s, &t), (Some(s), Some(t)) if s.first().map(|p| canonical(p, true)) != t.first().map(|p| canonical(p, true)));
        if changed && z.used_types.contains(name) {
            b.refuse(Mode::Both, item, "tables use this type, so it cannot be replaced");
        }
    }
    for name in names(&a.sequences, &z.sequences) {
        let (s, t) = (a.sequences.get(name), z.sequences.get(name));
        let sql = |s: &Sequence| format!("CREATE SEQUENCE {} START WITH {} {}", q(name), s.next, s.options);
        let show = |s: &Sequence| format!("CREATE SEQUENCE {} {};\n", q(name), s.options);
        let item = b.item(DiffKind::Sequence, name, s.map(show), t.map(show));
        match (s, t) {
            (Some(s), None) => b.step(Mode::Both, (SEQUENCE, 0), item, sql(s)),
            (None, Some(_)) => b.step(Mode::Full, (DROP_CODE, 0), item, format!("DROP SEQUENCE {}", q(name))),
            (Some(s), Some(t)) if s.options != t.options => {
                b.step(Mode::Both, (SEQUENCE, 0), item, format!("ALTER SEQUENCE {} {}", q(name), s.options));
            }
            (Some(s), Some(t)) if !opts.ignore_auto_increment && s.next != t.next => {
                b.step(Mode::Both, (SEQUENCE, 0), item, format!("ALTER SEQUENCE {} RESTART START WITH {}", q(name), s.next));
            }
            _ => {}
        }
    }
    for name in names(&a.synonyms, &z.synonyms) {
        let sql = |s: &Side| s.synonyms.get(name).map(|t| vec![format!("CREATE OR REPLACE SYNONYM {} FOR {t}", q(name))]);
        let (s, t) = (sql(a), sql(z));
        let drop = format!("DROP SYNONYM {}", q(name));
        replace(&mut b, DiffKind::Synonym, name, s.as_deref(), t.as_deref(), (SYNONYM, 0), (DROP_CODE, 0), drop);
    }
    tables(&mut b, a, z, opts);
    for name in names(&a.views, &z.views) {
        let sql = |s: &Side| s.views.get(name).map(|v| vec![v.clone()]);
        let (s, t) = (sql(a), sql(z));
        let drop = format!("DROP VIEW {}", q(name));
        replace(&mut b, DiffKind::View, name, s.as_deref(), t.as_deref(), (VIEW, rank(name)), (DROP_VIEW, 0), drop);
    }
    for name in names(&a.mviews, &z.mviews) {
        let (s, t) = (a.mviews.get(name), z.mviews.get(name));
        let item = b.item(DiffKind::MaterializedView, name, s.map(|v| v.0.clone()), t.map(|v| v.0.clone()));
        let drop = format!("DROP MATERIALIZED VIEW {}", q(name));
        match (s, t) {
            (Some(s), None) => b.step(Mode::Both, (VIEW, rank(name)), item, &s.0),
            (None, Some(_)) => b.step(Mode::Full, (DROP_VIEW, 0), item, drop),
            (Some(s), Some(t)) if s.1 != t.1 => {
                b.step(Mode::Both, (DROP_VIEW, 0), item, drop);
                b.step(Mode::Both, (VIEW, rank(name)), item, &s.0);
            }
            _ => {}
        }
    }
    for key in names(&a.code, &z.code) {
        let (kind, name) = key;
        let kind = match *kind {
            FUNCTION => DiffKind::Function,
            PROCEDURE => DiffKind::Procedure,
            _ => DiffKind::Package,
        };
        let parts = |s: &Side| s.code.get(key).map(|u| u.parts.clone());
        let (s, t) = (parts(a), parts(z));
        let drop = format!("DROP {} {}", kind.keyword(), q(name));
        replace(&mut b, kind, name, s.as_deref(), t.as_deref(), (CODE, rank(name)), (DROP_CODE, 1), drop);
    }
    for name in names(&a.triggers, &z.triggers) {
        let (s, t) = (a.triggers.get(name), z.triggers.get(name));
        let show = |v: &(String, bool)| format!("{}\n/\n{}", v.0, if v.1 { "" } else { "-- disabled\n" });
        let item = b.item(DiffKind::Trigger, name, s.map(show), t.map(show));
        let state = |on: bool| format!("ALTER TRIGGER {} {}", q(name), if on { "ENABLE" } else { "DISABLE" });
        match (s, t) {
            (Some(s), t) => {
                let replaced = t.is_none_or(|t| canonical(&t.0, true) != canonical(&s.0, true));
                if replaced {
                    b.step(Mode::Both, (TRIGGER, 0), item, &s.0);
                }
                if t.map_or(!s.1, |t| t.1 != s.1 || (replaced && !s.1)) {
                    b.step(Mode::Both, (TRIGGER, 1), item, state(s.1));
                }
            }
            (None, Some(_)) => b.step(Mode::Full, (DROP_TRIGGER, 0), item, format!("DROP TRIGGER {}", q(name))),
            (None, None) => {}
        }
    }
    b.finish(Dialect::Oracle, source, db)
}

pub(super) async fn compare(src: &Session, src_db: &str, dst: &Session, dst_db: &str, opts: &SchemaCompareOptions) -> Result<SchemaDiff> {
    let (Some(sa), Some(sb)) = (src.as_oracle(), dst.as_oracle()) else {
        return Err(Error::invalid("Not an Oracle connection"));
    };
    let (mut ca, mut cb) = tokio::try_join!(sa.conn(), sb.conn())?;
    let a = load(&mut ca, src_db, opts).await?;
    let z = load(&mut cb, dst_db, opts).await?;
    Ok(build(&a, &z, src_db, dst_db, opts))
}

/// Run the statements in the schema `db`. Each commits on its own; what is
/// left invalid afterwards is reported as a failure.
pub(super) async fn apply(target: &Session, db: &str, steps: &[&Step], stop_on_error: bool, cancel: &CancelToken) -> Result<ApplyReport> {
    let Some(session) = target.as_oracle() else {
        return Err(Error::invalid("Not an Oracle connection"));
    };
    let conn = session.conn().await?;
    conn.run(format!("ALTER SESSION SET CURRENT_SCHEMA = {}", q(db))).await?;
    let mut report = ApplyReport::default();
    for step in steps {
        if cancel.is_cancelled() {
            report.cancelled = true;
            break;
        }
        match conn.run(&step.sql).await {
            Ok(()) => report.statements_executed += 1,
            Err(e) if e.is_connection_lost() => return Err(e),
            Err(e) => {
                report.failures.push(ApplyFailure { item: step.owners[0], sql: step.sql.clone(), error: e.to_string() });
                if stop_on_error {
                    break;
                }
            }
        }
    }
    for object in ora::compile_invalid(&conn).await? {
        // Blame the statement that made the object, when one of ours did.
        let name = object.rsplit(' ').next().map(q).unwrap_or_default();
        if let Some(step) = steps.iter().find(|s| s.sql.starts_with("CREATE") && s.sql.contains(&name)) {
            report.failures.push(ApplyFailure {
                item: step.owners[0],
                sql: object.clone(),
                error: format!("{object} is invalid: see USER_ERRORS"),
            });
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn widening_types() {
        for (a, b) in [
            ("VARCHAR2(10 BYTE)", "VARCHAR2(20 BYTE)"),
            ("VARCHAR2(10 BYTE)", "VARCHAR2(10 CHAR)"),
            ("NUMBER(8,2)", "NUMBER(10,2)"),
            ("NUMBER(5)", "NUMBER"),
        ] {
            assert!(widens(a, b) && !widens(b, a), "{a} {b}");
        }
        assert!(!widens("VARCHAR2(10 CHAR)", "VARCHAR2(20 BYTE)"));
        assert!(!widens("NUMBER(10,2)", "NUMBER(10,4)"));
        assert!(!widens("VARCHAR2(10 BYTE)", "NUMBER"));
    }
}
