//! Schema metadata from `information_schema` and `SHOW` statements.
//!
//! All user-provided names are passed as bound parameters; where MySQL does
//! not allow parameters (`SHOW CREATE ...`) identifiers are quoted with
//! [`crate::sql::quote_ident`].

use std::collections::BTreeMap;

use mysql_async::prelude::*;
use mysql_async::{Conn, Row, Value};
use serde::{Deserialize, Serialize};

use super::value::value_to_string;
use crate::sql::{qualified, quote_ident};
use crate::{Error, Result};

/// System schemas that are hidden by default in the explorer.
/// Schemas/databases hidden unless "show system databases" is on: MySQL and
/// MariaDB, PostgreSQL catalogs, SQL Server system databases and schemas.
pub const SYSTEM_SCHEMAS: [&str; 11] =
    ["information_schema", "mysql", "performance_schema", "sys", "pg_catalog", "pg_toast", "master", "model", "msdb", "tempdb", "temp"];

pub fn is_system_schema(name: &str) -> bool {
    let l = name.to_ascii_lowercase();
    SYSTEM_SCHEMAS.iter().any(|s| *s == l) || l.starts_with("pg_temp_") || l.starts_with("pg_toast_temp_")
}

/// Schemas Oracle creates and looks after (also flagged by
/// `ALL_USERS.ORACLE_MAINTAINED`, which only some screens can ask).
pub fn is_oracle_system(name: &str) -> bool {
    const NAMES: [&str; 34] = [
        "ANONYMOUS",
        "APPQOSSYS",
        "AUDSYS",
        "BAASSYS",
        "CTXSYS",
        "DBSFWUSER",
        "DBSNMP",
        "DGPDB_INT",
        "DIP",
        "DVF",
        "DVSYS",
        "GGSHAREDCAP",
        "GGSYS",
        "GSMADMIN_INTERNAL",
        "GSMCATUSER",
        "GSMUSER",
        "LBACSYS",
        "MDDATA",
        "MDSYS",
        "OJVMSYS",
        "OLAPSYS",
        "ORACLE_OCM",
        "ORDDATA",
        "ORDPLUGINS",
        "ORDSYS",
        "OUTLN",
        "REMOTE_SCHEDULER_AGENT",
        "SI_INFORMTN_SCHEMA",
        "SYS",
        "SYSTEM",
        "SYSBACKUP",
        "WMSYS",
        "XDB",
        "XS$NULL",
    ];
    NAMES.contains(&name) || name.starts_with("APEX_") || matches!(name, "SYSDG" | "SYSKM" | "SYSRAC" | "SYS$UMF" | "VECSYS")
}

fn s(row: &Row, idx: usize) -> String {
    row.as_ref(idx).and_then(value_to_string).unwrap_or_default()
}

fn opt(row: &Row, idx: usize) -> Option<String> {
    row.as_ref(idx).and_then(value_to_string)
}

fn u(row: &Row, idx: usize) -> u64 {
    match row.as_ref(idx) {
        Some(Value::Int(i)) => (*i).max(0) as u64,
        Some(Value::UInt(u)) => *u,
        Some(v) => value_to_string(v).and_then(|s| s.parse().ok()).unwrap_or(0),
        None => 0,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DatabaseInfo {
    pub name: String,
    pub charset: String,
    pub collation: String,
}

pub async fn list_databases(conn: &mut Conn) -> Result<Vec<DatabaseInfo>> {
    let rows: Vec<Row> = conn
        .query(
            "SELECT SCHEMA_NAME, DEFAULT_CHARACTER_SET_NAME, DEFAULT_COLLATION_NAME \
             FROM information_schema.SCHEMATA ORDER BY SCHEMA_NAME",
        )
        .await?;
    Ok(rows.iter().map(|r| DatabaseInfo { name: s(r, 0), charset: s(r, 1), collation: s(r, 2) }).collect())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum ObjectKind {
    Table,
    View,
    Procedure,
    Function,
    Trigger,
    Event,
    MaterializedView,
    Package,
    Sequence,
    Synonym,
}

impl ObjectKind {
    pub fn keyword(self) -> &'static str {
        match self {
            ObjectKind::Table => "TABLE",
            ObjectKind::View => "VIEW",
            ObjectKind::Procedure => "PROCEDURE",
            ObjectKind::Function => "FUNCTION",
            ObjectKind::Trigger => "TRIGGER",
            ObjectKind::Event => "EVENT",
            ObjectKind::MaterializedView => "MATERIALIZED VIEW",
            ObjectKind::Package => "PACKAGE",
            ObjectKind::Sequence => "SEQUENCE",
            ObjectKind::Synonym => "SYNONYM",
        }
    }

    pub fn plural(self) -> &'static str {
        match self {
            ObjectKind::Table => "Tables",
            ObjectKind::View => "Views",
            ObjectKind::Procedure => "Stored Procedures",
            ObjectKind::Function => "Functions",
            ObjectKind::Trigger => "Triggers",
            ObjectKind::Event => "Events",
            ObjectKind::MaterializedView => "Materialized Views",
            ObjectKind::Package => "Packages",
            ObjectKind::Sequence => "Sequences",
            ObjectKind::Synonym => "Synonyms",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TableInfo {
    pub name: String,
    pub engine: String,
    pub rows: u64,
    pub data_length: u64,
    pub index_length: u64,
    pub auto_increment: Option<u64>,
    pub collation: String,
    pub comment: String,
    pub create_time: String,
    pub update_time: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RoutineInfo {
    pub name: String,
    pub returns: String,
    pub definer: String,
    pub comment: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TriggerInfo {
    pub name: String,
    pub table: String,
    pub timing: String,
    pub event: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct EventInfo {
    pub name: String,
    pub status: String,
    pub schedule: String,
}

/// Every object of a database, as shown in the explorer tree.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DbObjects {
    pub tables: Vec<TableInfo>,
    pub views: Vec<String>,
    pub procedures: Vec<RoutineInfo>,
    pub functions: Vec<RoutineInfo>,
    pub triggers: Vec<TriggerInfo>,
    pub events: Vec<EventInfo>,
    /// Oracle only, as are the three below.
    pub materialized_views: Vec<String>,
    pub packages: Vec<String>,
    pub sequences: Vec<String>,
    pub synonyms: Vec<String>,
}

pub async fn list_tables(conn: &mut Conn, db: &str) -> Result<Vec<TableInfo>> {
    let rows: Vec<Row> = conn
        .exec(
            "SELECT TABLE_NAME, COALESCE(ENGINE,''), COALESCE(TABLE_ROWS,0), COALESCE(DATA_LENGTH,0), \
             COALESCE(INDEX_LENGTH,0), AUTO_INCREMENT, COALESCE(TABLE_COLLATION,''), COALESCE(TABLE_COMMENT,''), \
             COALESCE(CAST(CREATE_TIME AS CHAR),''), COALESCE(CAST(UPDATE_TIME AS CHAR),'') \
             FROM information_schema.TABLES WHERE TABLE_SCHEMA = ? AND TABLE_TYPE IN ('BASE TABLE','SYSTEM VERSIONED','SEQUENCE') \
             ORDER BY TABLE_NAME",
            (db,),
        )
        .await?;
    Ok(rows
        .iter()
        .map(|r| TableInfo {
            name: s(r, 0),
            engine: s(r, 1),
            rows: u(r, 2),
            data_length: u(r, 3),
            index_length: u(r, 4),
            auto_increment: opt(r, 5).and_then(|v| v.parse().ok()),
            collation: s(r, 6),
            comment: s(r, 7),
            create_time: s(r, 8),
            update_time: s(r, 9),
        })
        .collect())
}

pub async fn list_objects(conn: &mut Conn, db: &str) -> Result<DbObjects> {
    let tables = list_tables(conn, db).await?;
    let views: Vec<String> =
        conn.exec("SELECT TABLE_NAME FROM information_schema.VIEWS WHERE TABLE_SCHEMA = ? ORDER BY TABLE_NAME", (db,)).await?;
    let routines: Vec<Row> = conn
        .exec(
            "SELECT ROUTINE_NAME, ROUTINE_TYPE, COALESCE(DTD_IDENTIFIER,''), COALESCE(DEFINER,''), COALESCE(ROUTINE_COMMENT,'') \
             FROM information_schema.ROUTINES WHERE ROUTINE_SCHEMA = ? ORDER BY ROUTINE_NAME",
            (db,),
        )
        .await?;
    let mut procedures = Vec::new();
    let mut functions = Vec::new();
    for r in &routines {
        let info = RoutineInfo { name: s(r, 0), returns: s(r, 2), definer: s(r, 3), comment: s(r, 4) };
        if s(r, 1).eq_ignore_ascii_case("FUNCTION") {
            functions.push(info);
        } else {
            procedures.push(info);
        }
    }
    let triggers: Vec<Row> = conn
        .exec(
            "SELECT TRIGGER_NAME, EVENT_OBJECT_TABLE, ACTION_TIMING, EVENT_MANIPULATION \
             FROM information_schema.TRIGGERS WHERE TRIGGER_SCHEMA = ? ORDER BY TRIGGER_NAME",
            (db,),
        )
        .await?;
    let triggers = triggers.iter().map(|r| TriggerInfo { name: s(r, 0), table: s(r, 1), timing: s(r, 2), event: s(r, 3) }).collect();
    // EVENTS is readable without the EVENT privilege but may be empty.
    let events: Vec<Row> = conn
        .exec(
            "SELECT EVENT_NAME, STATUS, COALESCE(INTERVAL_VALUE,''), COALESCE(INTERVAL_FIELD,''), \
             COALESCE(CAST(EXECUTE_AT AS CHAR),'') FROM information_schema.EVENTS WHERE EVENT_SCHEMA = ? ORDER BY EVENT_NAME",
            (db,),
        )
        .await
        .unwrap_or_default();
    let events = events
        .iter()
        .map(|r| {
            let at = s(r, 4);
            EventInfo {
                name: s(r, 0),
                status: s(r, 1),
                schedule: if at.is_empty() { format!("EVERY {} {}", s(r, 2), s(r, 3)) } else { format!("AT {at}") },
            }
        })
        .collect();
    Ok(DbObjects { tables, views, procedures, functions, triggers, events, ..Default::default() })
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnInfo {
    pub name: String,
    /// Full type, e.g. `varchar(255)` or `int unsigned`.
    pub column_type: String,
    /// Base type, e.g. `varchar`.
    pub data_type: String,
    pub nullable: bool,
    /// `COLUMN_DEFAULT` exactly as reported by the server.
    pub default: Option<String>,
    pub extra: String,
    /// `PRI`, `UNI`, `MUL` or empty.
    pub key: String,
    pub comment: String,
    pub charset: String,
    pub collation: String,
    pub generation_expression: String,
    pub ordinal: u32,
}

impl ColumnInfo {
    pub fn is_generated(&self) -> bool {
        let e = self.extra.to_ascii_uppercase();
        (e.contains("VIRTUAL") || e.contains("STORED") || e.contains("PERSISTENT")) && !self.generation_expression.is_empty()
    }
    pub fn is_auto_increment(&self) -> bool {
        self.extra.to_ascii_lowercase().contains("auto_increment")
    }
}

const COLUMNS_SQL: &str = "SELECT TABLE_NAME, COLUMN_NAME, COLUMN_TYPE, DATA_TYPE, IS_NULLABLE, COLUMN_DEFAULT, EXTRA, COLUMN_KEY, \
     COALESCE(COLUMN_COMMENT,''), COALESCE(CHARACTER_SET_NAME,''), COALESCE(COLLATION_NAME,''), \
     COALESCE(GENERATION_EXPRESSION,''), ORDINAL_POSITION FROM information_schema.COLUMNS ";

fn column_from_row(r: &Row) -> ColumnInfo {
    ColumnInfo {
        name: s(r, 1),
        column_type: s(r, 2),
        data_type: s(r, 3),
        nullable: s(r, 4).eq_ignore_ascii_case("YES"),
        default: opt(r, 5),
        extra: s(r, 6),
        key: s(r, 7),
        comment: s(r, 8),
        charset: s(r, 9),
        collation: s(r, 10),
        generation_expression: s(r, 11),
        ordinal: u(r, 12) as u32,
    }
}

pub async fn columns(conn: &mut Conn, db: &str, table: &str) -> Result<Vec<ColumnInfo>> {
    let rows: Vec<Row> =
        conn.exec(format!("{COLUMNS_SQL} WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? ORDER BY ORDINAL_POSITION"), (db, table)).await?;
    Ok(rows.iter().map(column_from_row).collect())
}

/// Columns of every table and view in a database, keyed by table name.
pub async fn all_columns(conn: &mut Conn, db: &str) -> Result<BTreeMap<String, Vec<ColumnInfo>>> {
    let rows: Vec<Row> = conn.exec(format!("{COLUMNS_SQL} WHERE TABLE_SCHEMA = ? ORDER BY TABLE_NAME, ORDINAL_POSITION"), (db,)).await?;
    let mut map: BTreeMap<String, Vec<ColumnInfo>> = BTreeMap::new();
    for r in &rows {
        map.entry(s(r, 0)).or_default().push(column_from_row(r));
    }
    Ok(map)
}

#[derive(Debug, Clone, PartialEq, Default, Eq, Serialize, Deserialize)]
pub struct IndexColumn {
    pub name: String,
    /// Prefix length for partial indexes.
    pub sub_part: Option<u32>,
    pub descending: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexInfo {
    pub name: String,
    pub unique: bool,
    /// BTREE, HASH, FULLTEXT, SPATIAL...
    pub index_type: String,
    pub columns: Vec<IndexColumn>,
    pub comment: String,
}

impl IndexInfo {
    pub fn is_primary(&self) -> bool {
        self.name == "PRIMARY"
    }
}

const INDEX_SQL: &str = "SELECT TABLE_NAME, INDEX_NAME, NON_UNIQUE, INDEX_TYPE, COLUMN_NAME, SUB_PART, \
     COALESCE(COLLATION,'A'), COALESCE(INDEX_COMMENT,''), SEQ_IN_INDEX FROM information_schema.STATISTICS ";

fn group_indexes(rows: &[Row]) -> BTreeMap<String, Vec<IndexInfo>> {
    let mut map: BTreeMap<String, Vec<IndexInfo>> = BTreeMap::new();
    for r in rows {
        let table = s(r, 0);
        let name = s(r, 1);
        let col = IndexColumn {
            // Functional index parts have a NULL column name.
            name: s(r, 4),
            sub_part: opt(r, 5).and_then(|v| v.parse().ok()),
            descending: s(r, 6) == "D",
        };
        let list = map.entry(table).or_default();
        if let Some(ix) = list.iter_mut().find(|i| i.name == name) {
            ix.columns.push(col);
        } else {
            list.push(IndexInfo { unique: u(r, 2) == 0, index_type: s(r, 3), columns: vec![col], comment: s(r, 7), name });
        }
    }
    for list in map.values_mut() {
        // PRIMARY first, then by name.
        list.sort_by(|a, b| b.is_primary().cmp(&a.is_primary()).then(a.name.cmp(&b.name)));
    }
    map
}

pub async fn indexes(conn: &mut Conn, db: &str, table: &str) -> Result<Vec<IndexInfo>> {
    let rows: Vec<Row> =
        conn.exec(format!("{INDEX_SQL} WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? ORDER BY INDEX_NAME, SEQ_IN_INDEX"), (db, table)).await?;
    Ok(group_indexes(&rows).remove(table).unwrap_or_default())
}

pub async fn all_indexes(conn: &mut Conn, db: &str) -> Result<BTreeMap<String, Vec<IndexInfo>>> {
    let rows: Vec<Row> =
        conn.exec(format!("{INDEX_SQL} WHERE TABLE_SCHEMA = ? ORDER BY TABLE_NAME, INDEX_NAME, SEQ_IN_INDEX"), (db,)).await?;
    Ok(group_indexes(&rows))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForeignKeyInfo {
    pub name: String,
    pub table: String,
    pub columns: Vec<String>,
    pub ref_schema: String,
    pub ref_table: String,
    pub ref_columns: Vec<String>,
    pub on_update: String,
    pub on_delete: String,
}

const FK_SQL: &str = "SELECT k.TABLE_NAME, k.CONSTRAINT_NAME, k.COLUMN_NAME, k.REFERENCED_TABLE_SCHEMA, \
     k.REFERENCED_TABLE_NAME, k.REFERENCED_COLUMN_NAME, r.UPDATE_RULE, r.DELETE_RULE \
     FROM information_schema.KEY_COLUMN_USAGE k \
     JOIN information_schema.REFERENTIAL_CONSTRAINTS r \
       ON r.CONSTRAINT_SCHEMA = k.CONSTRAINT_SCHEMA AND r.CONSTRAINT_NAME = k.CONSTRAINT_NAME AND r.TABLE_NAME = k.TABLE_NAME \
     WHERE k.TABLE_SCHEMA = ? AND k.REFERENCED_TABLE_NAME IS NOT NULL ";

fn group_fks(rows: &[Row]) -> Vec<ForeignKeyInfo> {
    let mut out: Vec<ForeignKeyInfo> = Vec::new();
    for r in rows {
        let table = s(r, 0);
        let name = s(r, 1);
        if let Some(fk) = out.iter_mut().find(|f| f.name == name && f.table == table) {
            fk.columns.push(s(r, 2));
            fk.ref_columns.push(s(r, 5));
        } else {
            out.push(ForeignKeyInfo {
                table,
                name,
                columns: vec![s(r, 2)],
                ref_schema: s(r, 3),
                ref_table: s(r, 4),
                ref_columns: vec![s(r, 5)],
                on_update: s(r, 6),
                on_delete: s(r, 7),
            });
        }
    }
    out
}

pub async fn foreign_keys(conn: &mut Conn, db: &str, table: &str) -> Result<Vec<ForeignKeyInfo>> {
    let rows: Vec<Row> =
        conn.exec(format!("{FK_SQL} AND k.TABLE_NAME = ? ORDER BY k.CONSTRAINT_NAME, k.ORDINAL_POSITION"), (db, table)).await?;
    Ok(group_fks(&rows))
}

/// All foreign keys of a database (for the relationship diagram).
pub async fn all_foreign_keys(conn: &mut Conn, db: &str) -> Result<Vec<ForeignKeyInfo>> {
    let rows: Vec<Row> = conn.exec(format!("{FK_SQL} ORDER BY k.TABLE_NAME, k.CONSTRAINT_NAME, k.ORDINAL_POSITION"), (db,)).await?;
    Ok(group_fks(&rows))
}

/// Foreign keys in other tables that point at `table`.
pub async fn referencing_keys(conn: &mut Conn, db: &str, table: &str) -> Result<Vec<ForeignKeyInfo>> {
    Ok(all_foreign_keys(conn, db).await?.into_iter().filter(|f| f.ref_table == table && f.ref_schema == db).collect())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckInfo {
    pub name: String,
    pub clause: String,
}

/// CHECK constraints of a table. Returns an empty list on servers without
/// CHECK support.
pub async fn check_constraints(conn: &mut Conn, db: &str, table: &str) -> Result<Vec<CheckInfo>> {
    let res: std::result::Result<Vec<Row>, _> = conn
        .exec(
            "SELECT c.CONSTRAINT_NAME, c.CHECK_CLAUSE FROM information_schema.CHECK_CONSTRAINTS c \
             JOIN information_schema.TABLE_CONSTRAINTS t ON t.CONSTRAINT_SCHEMA = c.CONSTRAINT_SCHEMA \
             AND t.CONSTRAINT_NAME = c.CONSTRAINT_NAME AND t.CONSTRAINT_TYPE = 'CHECK' \
             WHERE c.CONSTRAINT_SCHEMA = ? AND t.TABLE_NAME = ? ORDER BY c.CONSTRAINT_NAME",
            (db, table),
        )
        .await;
    match res {
        Ok(rows) => Ok(rows.iter().map(|r| CheckInfo { name: s(r, 0), clause: s(r, 1) }).collect()),
        // 1109: unknown table (old servers without CHECK_CONSTRAINTS)
        Err(mysql_async::Error::Server(e)) if e.code == 1109 => Ok(Vec::new()),
        Err(e) => Err(e.into()),
    }
}

/// Indexes the optimizer ignores. Empty on servers without that feature
/// (MySQL before 8.0, MariaDB before 10.6).
pub async fn invisible_indexes(conn: &mut Conn, db: &str, table: &str, mariadb: bool) -> Result<std::collections::BTreeSet<String>> {
    let cond = if mariadb { "IGNORED = 'YES'" } else { "IS_VISIBLE = 'NO'" };
    let sql = format!("SELECT DISTINCT INDEX_NAME FROM information_schema.STATISTICS WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? AND {cond}");
    match conn.exec::<String, _, _>(sql, (db, table)).await {
        Ok(v) => Ok(v.into_iter().collect()),
        // 1054: unknown column
        Err(mysql_async::Error::Server(e)) if e.code == 1054 => Ok(Default::default()),
        Err(e) => Err(e.into()),
    }
}

/// The `CREATE` statement of an object, as returned by `SHOW CREATE ...`.
pub async fn show_create(conn: &mut Conn, kind: ObjectKind, db: &str, name: &str) -> Result<String> {
    let sql = format!("SHOW CREATE {} {}", kind.keyword(), qualified(db, name));
    let row: Option<Row> = conn.query_first(sql).await?;
    let row = row.ok_or_else(|| Error::invalid(format!("{} {name} not found", kind.keyword())))?;
    let wanted = match kind {
        ObjectKind::Table => &["Create Table", "Create View", "Create Sequence"][..],
        ObjectKind::View => &["Create View"][..],
        ObjectKind::Procedure => &["Create Procedure"][..],
        ObjectKind::Function => &["Create Function"][..],
        ObjectKind::Trigger => &["SQL Original Statement"][..],
        ObjectKind::Event => &["Create Event"][..],
        // Oracle kinds.
        _ => &[][..],
    };
    let cols = row.columns_ref();
    for w in wanted {
        if let Some(idx) = cols.iter().position(|c| c.name_str().eq_ignore_ascii_case(w)) {
            return match row.as_ref(idx).and_then(value_to_string) {
                Some(text) => Ok(text),
                None => Err(Error::invalid(format!(
                    "The server did not return the definition of {} {name}: you may lack the privileges to view it",
                    kind.keyword()
                ))),
            };
        }
    }
    Err(Error::invalid("Unexpected SHOW CREATE result"))
}

/// Character sets and their default collation.
pub async fn charsets(conn: &mut Conn) -> Result<Vec<(String, String)>> {
    let rows: Vec<Row> = conn
        .query("SELECT CHARACTER_SET_NAME, DEFAULT_COLLATE_NAME FROM information_schema.CHARACTER_SETS ORDER BY CHARACTER_SET_NAME")
        .await?;
    Ok(rows.iter().map(|r| (s(r, 0), s(r, 1))).collect())
}

/// Collations as `(collation, charset)`.
pub async fn collations(conn: &mut Conn) -> Result<Vec<(String, String)>> {
    let rows: Vec<Row> =
        conn.query("SELECT COLLATION_NAME, CHARACTER_SET_NAME FROM information_schema.COLLATIONS ORDER BY COLLATION_NAME").await?;
    Ok(rows.iter().map(|r| (s(r, 0), s(r, 1))).collect())
}

/// Storage engines that can be used for new tables.
pub async fn engines(conn: &mut Conn) -> Result<Vec<String>> {
    let rows: Vec<Row> =
        conn.query("SELECT ENGINE FROM information_schema.ENGINES WHERE SUPPORT IN ('YES','DEFAULT') ORDER BY ENGINE").await?;
    Ok(rows.iter().map(|r| s(r, 0)).collect())
}

/// Primary key columns of a table (empty if it has none).
pub async fn primary_key(conn: &mut Conn, db: &str, table: &str) -> Result<Vec<String>> {
    let ix = indexes(conn, db, table).await?;
    if let Some(pk) = ix.iter().find(|i| i.is_primary()) {
        return Ok(pk.columns.iter().map(|c| c.name.clone()).collect());
    }
    // Fall back to the first unique index whose columns are all NOT NULL.
    let cols = columns(conn, db, table).await?;
    for i in ix.iter().filter(|i| i.unique) {
        let all_not_null = i.columns.iter().all(|ic| cols.iter().find(|c| c.name == ic.name).map(|c| !c.nullable).unwrap_or(false));
        if all_not_null && i.columns.iter().all(|c| c.sub_part.is_none() && !c.name.is_empty()) {
            return Ok(i.columns.iter().map(|c| c.name.clone()).collect());
        }
    }
    Ok(Vec::new())
}

/// Row count (exact, `COUNT(*)`).
pub async fn count_rows(conn: &mut Conn, db: &str, table: &str) -> Result<u64> {
    let n: Option<u64> = conn.query_first(format!("SELECT COUNT(*) FROM {}", qualified(db, table))).await?;
    Ok(n.unwrap_or(0))
}

/// Quote helper re-exported for UI code building simple statements.
pub fn q(name: &str) -> String {
    quote_ident(name)
}
