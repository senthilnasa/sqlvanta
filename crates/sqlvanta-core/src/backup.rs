//! Backup (SQL dump) and restore for MySQL and MariaDB.
//!
//! [`dump`] writes a self-contained SQL script that [`restore`] (or the
//! `mysql` client) can replay. The format follows `mysqldump` conventions:
//! `SET` header, `DROP`/`CREATE` per table, extended `INSERT`s, and routines,
//! triggers and events wrapped in `DELIMITER ;;`.
//!
//! Both functions take a [`Session`] and open their own dedicated
//! connection, so they can run in the background next to query tabs.
//!
//! ## Cancellation
//!
//! `dump` returns [`Error::Cancelled`] (the output is incomplete). `restore`
//! returns normally with [`RestoreStats::cancelled`] set, because the
//! statements already executed stay applied and the caller needs the counts.

use std::io::{BufRead, Read, Write};
use std::path::Path;
use std::time::{Duration, Instant};

use mysql_async::prelude::*;
use mysql_async::{Conn, Row};
use serde::{Deserialize, Serialize};

use crate::db::meta::{self, ColumnInfo, ObjectKind};
use crate::db::value::{value_to_string, Cell, ColumnMeta};
use crate::db::{CancelToken, Session};
use crate::sql::classify::leading_keywords;
use crate::sql::splitter::StreamSplitter;
use crate::sql::{qualified, quote_ident, quote_literal};
use crate::{Error, Result};

/// What to put into a dump.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DumpOptions {
    /// Databases to dump (at least one).
    pub databases: Vec<String>,
    /// Restrict tables (and views) to these names. Only valid together with
    /// exactly one database.
    pub tables: Option<Vec<String>>,
    pub structure: bool,
    pub data: bool,
    pub routines: bool,
    pub triggers: bool,
    pub events: bool,
    pub views: bool,
    /// Emit `DROP ... IF EXISTS` before every `CREATE`.
    pub add_drop: bool,
    /// Emit `CREATE DATABASE` + `USE` (otherwise the dump is database
    /// agnostic and is restored into the connection's current database).
    pub create_database: bool,
    /// Maximum rows per extended `INSERT`.
    pub rows_per_insert: usize,
    /// Maximum size of one extended `INSERT` statement in bytes.
    pub max_insert_bytes: usize,
    /// Read all tables from one consistent snapshot (InnoDB).
    pub single_transaction: bool,
    /// Remove `DEFINER=...` from views, routines, triggers and events.
    pub strip_definer: bool,
    /// Used by [`dump_to_file`]: gzip-compress the output.
    pub gzip: bool,
}

impl Default for DumpOptions {
    fn default() -> Self {
        Self {
            databases: Vec::new(),
            tables: None,
            structure: true,
            data: true,
            routines: true,
            triggers: true,
            events: true,
            views: true,
            add_drop: true,
            create_database: true,
            rows_per_insert: 500,
            max_insert_bytes: 1 << 20,
            single_transaction: true,
            strip_definer: true,
            gzip: false,
        }
    }
}

impl DumpOptions {
    /// Options for dumping one whole database with the defaults.
    pub fn for_database(db: impl Into<String>) -> Self {
        Self {
            databases: vec![db.into()],
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DumpPhase {
    Tables,
    Routines,
    Views,
    Triggers,
    Events,
    Done,
}

/// Progress callback payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DumpProgress {
    pub phase: DumpPhase,
    pub database: String,
    /// Object being written (empty for `Done`).
    pub object: String,
    /// Objects of this phase finished so far / in total for this database.
    pub objects_done: usize,
    pub objects_total: usize,
    /// Rows written so far (all tables, all databases).
    pub rows: u64,
    pub bytes: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DumpStats {
    pub databases: usize,
    pub tables: usize,
    pub rows: u64,
    pub views: usize,
    pub routines: usize,
    pub triggers: usize,
    pub events: usize,
    pub bytes: u64,
    /// Non-fatal problems (e.g. an object the user may not read).
    pub warnings: Vec<String>,
    pub duration: Duration,
}

struct Sink<'a> {
    out: &'a mut (dyn Write + Send),
    bytes: u64,
}

impl Sink<'_> {
    fn w(&mut self, s: &str) -> Result<()> {
        self.out.write_all(s.as_bytes())?;
        self.bytes += s.len() as u64;
        Ok(())
    }
}

fn find_ci(hay: &str, needle: &str) -> Option<usize> {
    hay.to_ascii_uppercase().find(needle)
}

/// Remove the `DEFINER=user@host` clause from a `CREATE` statement.
pub fn strip_definer(sql: &str) -> String {
    let upper = sql.to_ascii_uppercase();
    let bytes = sql.as_bytes();
    let mut from = 0;
    while let Some(rel) = upper[from..].find("DEFINER") {
        let pos = from + rel;
        if pos > 400 {
            break;
        }
        let mut i = pos + "DEFINER".len();
        while i < bytes.len() && bytes[i] == b' ' {
            i += 1;
        }
        if bytes.get(i) != Some(&b'=') {
            from = pos + 1;
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i] == b' ' {
            i += 1;
        }
        // CURRENT_USER or CURRENT_USER()
        if upper[i..].starts_with("CURRENT_USER") {
            i += "CURRENT_USER".len();
            if sql[i..].starts_with("()") {
                i += 2;
            }
        } else {
            i = skip_account_part(bytes, i);
            if bytes.get(i) == Some(&b'@') {
                i = skip_account_part(bytes, i + 1);
            }
        }
        while i < bytes.len() && bytes[i] == b' ' {
            i += 1;
        }
        let mut out = String::with_capacity(sql.len());
        out.push_str(&sql[..pos]);
        out.push_str(&sql[i..]);
        return out;
    }
    sql.to_string()
}

fn skip_account_part(b: &[u8], mut i: usize) -> usize {
    match b.get(i) {
        Some(&q) if q == b'`' || q == b'\'' || q == b'"' => {
            i += 1;
            while i < b.len() {
                if b[i] == q {
                    if b.get(i + 1) == Some(&q) {
                        i += 2;
                        continue;
                    }
                    return i + 1;
                }
                i += 1;
            }
            i
        }
        _ => {
            while i < b.len() && b[i] != b'@' && !b[i].is_ascii_whitespace() {
                i += 1;
            }
            i
        }
    }
}

/// Remove `` `db`. `` qualifiers (as emitted by `SHOW CREATE VIEW`) so that a
/// definition can be replayed into a database with a different name.
pub fn strip_db_qualifier(sql: &str, db: &str) -> String {
    let q = format!("{}.`", quote_ident(db));
    sql.replace(&q, "`")
}

/// Collapse whitespace so that definitions can be compared.
pub fn collapse_whitespace(sql: &str) -> String {
    sql.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Remove ` AUTO_INCREMENT=n` from the table options of a `CREATE TABLE`.
pub fn strip_auto_increment_option(create: &str) -> String {
    let Some(close) = create.rfind("\n)") else {
        return create.to_string();
    };
    let (head, tail) = create.split_at(close);
    let upper = tail.to_ascii_uppercase();
    match upper.find(" AUTO_INCREMENT=") {
        Some(p) => {
            let digits = tail[p + " AUTO_INCREMENT=".len()..]
                .bytes()
                .take_while(u8::is_ascii_digit)
                .count();
            format!("{head}{}{}", &tail[..p], &tail[p + " AUTO_INCREMENT=".len() + digits..])
        }
        None => create.to_string(),
    }
}

/// `SHOW CREATE` returning the statement and, for stored programs, the
/// `sql_mode` it was created with.
pub(crate) async fn show_create_full(
    conn: &mut Conn,
    kind: ObjectKind,
    db: &str,
    name: &str,
) -> Result<(String, Option<String>)> {
    let sql = format!("SHOW CREATE {} {}", kind.keyword(), qualified(db, name));
    let row: Option<Row> = conn.query_first(sql).await?;
    let row = row.ok_or_else(|| Error::invalid(format!("{} {name} not found", kind.keyword())))?;
    let wanted: &[&str] = match kind {
        ObjectKind::Table => &["Create Table", "Create View", "Create Sequence"],
        ObjectKind::View => &["Create View"],
        ObjectKind::Procedure => &["Create Procedure"],
        ObjectKind::Function => &["Create Function"],
        ObjectKind::Trigger => &["SQL Original Statement"],
        ObjectKind::Event => &["Create Event"],
    };
    let cols = row.columns_ref();
    let mode_idx = cols.iter().position(|c| c.name_str().eq_ignore_ascii_case("sql_mode"));
    for w in wanted {
        if let Some(idx) = cols.iter().position(|c| c.name_str().eq_ignore_ascii_case(w)) {
            let text = row.as_ref(idx).and_then(value_to_string).ok_or_else(|| {
                Error::invalid(format!(
                    "The server did not return the definition of {} {name}: you may lack the privileges to view it",
                    kind.keyword()
                ))
            })?;
            let mode = mode_idx.and_then(|i| row.as_ref(i)).and_then(value_to_string);
            return Ok((text, mode));
        }
    }
    Err(Error::invalid("Unexpected SHOW CREATE result"))
}

fn check_cancel(cancel: &CancelToken) -> Result<()> {
    if cancel.is_cancelled() {
        Err(Error::Cancelled)
    } else {
        Ok(())
    }
}

/// Order views so that a view comes after the views it selects from.
fn order_views(defs: Vec<(String, String)>) -> Vec<(String, String)> {
    let mut remaining = defs;
    let mut out = Vec::with_capacity(remaining.len());
    while !remaining.is_empty() {
        let names: Vec<String> = remaining.iter().map(|(n, _)| quote_ident(n)).collect();
        let pick = remaining.iter().enumerate().position(|(i, (_, text))| {
            // The header `VIEW `name`` mentions the view itself; only look at
            // the part after ` AS `.
            let body = find_ci(text, " AS ").map(|p| &text[p..]).unwrap_or(text);
            names.iter().enumerate().all(|(j, n)| j == i || !body.contains(n.as_str()))
        });
        out.push(remaining.remove(pick.unwrap_or(0)));
    }
    out
}

const HEADER: &str = "SET NAMES utf8mb4;\n\
SET time_zone = '+00:00';\n\
SET FOREIGN_KEY_CHECKS = 0;\n\
SET UNIQUE_CHECKS = 0;\n\
SET SQL_MODE = 'NO_AUTO_VALUE_ON_ZERO';\n\n";

const FOOTER: &str = "\nSET SQL_MODE = DEFAULT;\nSET UNIQUE_CHECKS = 1;\nSET FOREIGN_KEY_CHECKS = 1;\n";

/// Write a dump of the selected databases to `out`.
///
/// Returns [`Error::Cancelled`] when `cancel` is triggered.
pub async fn dump(
    session: &Session,
    opts: &DumpOptions,
    out: &mut (dyn Write + Send),
    progress: &mut (dyn FnMut(DumpProgress) + Send),
    cancel: &CancelToken,
) -> Result<DumpStats> {
    if opts.databases.is_empty() {
        return Err(Error::invalid("Select at least one database to back up"));
    }
    if opts.tables.is_some() && opts.databases.len() != 1 {
        return Err(Error::invalid(
            "A table list can only be used when backing up exactly one database",
        ));
    }
    let started = Instant::now();
    let mut conn = session.dedicated().await?;
    conn.query_drop("SET NAMES utf8mb4").await?;
    conn.query_drop("SET time_zone = '+00:00'").await?;
    conn.query_drop("SET SESSION group_concat_max_len = 1048576").await.ok();
    if opts.single_transaction {
        conn.query_drop("SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ").await?;
        conn.query_drop("START TRANSACTION WITH CONSISTENT SNAPSHOT").await?;
    }
    let mut sink = Sink { out, bytes: 0 };
    let mut stats = DumpStats::default();
    let result = dump_inner(session, &mut conn, opts, &mut sink, progress, cancel, &mut stats).await;
    if opts.single_transaction {
        let _ = conn.query_drop("COMMIT").await;
    }
    let _ = conn.disconnect().await;
    result?;
    sink.out.flush()?;
    stats.bytes = sink.bytes;
    stats.duration = started.elapsed();
    Ok(stats)
}

async fn dump_inner(
    session: &Session,
    conn: &mut Conn,
    opts: &DumpOptions,
    sink: &mut Sink<'_>,
    progress: &mut (dyn FnMut(DumpProgress) + Send),
    cancel: &CancelToken,
    stats: &mut DumpStats,
) -> Result<()> {
    sink.w(&format!(
        "-- SQLvanta dump\n-- Server: {}\n-- Date: {}\n\n",
        session.info.version,
        chrono::Utc::now().format("%Y-%m-%d %H:%M:%S UTC")
    ))?;
    sink.w(HEADER)?;
    let all_dbs = meta::list_databases(conn).await?;
    for db in &opts.databases {
        check_cancel(cancel)?;
        let info = all_dbs
            .iter()
            .find(|d| &d.name == db)
            .ok_or_else(|| Error::invalid(format!("Database '{db}' does not exist")))?;
        stats.databases += 1;
        sink.w(&format!("--\n-- Database: {db}\n--\n\n"))?;
        if opts.create_database {
            if opts.add_drop {
                sink.w(&format!("DROP DATABASE IF EXISTS {};\n", quote_ident(db)))?;
            }
            sink.w(&format!(
                "CREATE DATABASE IF NOT EXISTS {} DEFAULT CHARACTER SET {} COLLATE {};\nUSE {};\n\n",
                quote_ident(db),
                info.charset,
                info.collation,
                quote_ident(db)
            ))?;
        }
        dump_database(conn, db, opts, sink, progress, cancel, stats).await?;
    }
    sink.w(FOOTER)?;
    progress(DumpProgress {
        phase: DumpPhase::Done,
        database: String::new(),
        object: String::new(),
        objects_done: 0,
        objects_total: 0,
        rows: stats.rows,
        bytes: sink.bytes,
    });
    Ok(())
}

fn wanted(filter: &Option<Vec<String>>, name: &str) -> bool {
    filter.as_ref().map(|f| f.iter().any(|n| n == name)).unwrap_or(true)
}

#[allow(clippy::too_many_arguments)]
async fn dump_database(
    conn: &mut Conn,
    db: &str,
    opts: &DumpOptions,
    sink: &mut Sink<'_>,
    progress: &mut (dyn FnMut(DumpProgress) + Send),
    cancel: &CancelToken,
    stats: &mut DumpStats,
) -> Result<()> {
    let objects = meta::list_objects(conn, db).await?;
    let tables: Vec<_> = objects.tables.iter().filter(|t| wanted(&opts.tables, &t.name)).collect();
    if let Some(list) = &opts.tables {
        let known: Vec<&str> = objects
            .tables
            .iter()
            .map(|t| t.name.as_str())
            .chain(objects.views.iter().map(String::as_str))
            .collect();
        for t in list {
            if !known.contains(&t.as_str()) {
                return Err(Error::invalid(format!("Table '{t}' does not exist in '{db}'")));
            }
        }
    }
    let mut prog = |phase, object: &str, done, total, stats: &DumpStats, bytes| {
        progress(DumpProgress {
            phase,
            database: db.to_string(),
            object: object.to_string(),
            objects_done: done,
            objects_total: total,
            rows: stats.rows,
            bytes,
        })
    };

    // ---- tables: structure + data
    if opts.structure || opts.data {
        for (i, t) in tables.iter().enumerate() {
            check_cancel(cancel)?;
            prog(DumpPhase::Tables, &t.name, i, tables.len(), stats, sink.bytes);
            if opts.structure {
                let (create, _) = show_create_full(conn, ObjectKind::Table, db, &t.name).await?;
                sink.w(&format!("--\n-- Table structure for {}\n--\n\n", quote_ident(&t.name)))?;
                if opts.add_drop {
                    sink.w(&format!("DROP TABLE IF EXISTS {};\n", quote_ident(&t.name)))?;
                }
                sink.w(&strip_db_qualifier(&create, db))?;
                sink.w(";\n\n")?;
            }
            if opts.data {
                let cols = meta::columns(conn, db, &t.name).await?;
                let cols: Vec<&ColumnInfo> = cols.iter().filter(|c| !c.is_generated()).collect::<Vec<_>>();
                if !cols.is_empty() {
                    let before = stats.rows;
                    dump_table_data(conn, db, &t.name, &cols, opts, sink, cancel, stats, &mut |s, b| {
                        prog(DumpPhase::Tables, &t.name, i, tables.len(), s, b)
                    })
                    .await?;
                    if stats.rows > before {
                        sink.w("\n")?;
                    }
                }
            }
            stats.tables += 1;
        }
    }
    let structure_only_objects = opts.structure;

    // ---- routines (before views: a view may call a function)
    if opts.routines && structure_only_objects {
        let mut list: Vec<(ObjectKind, &str)> = objects.functions.iter().map(|r| (ObjectKind::Function, r.name.as_str())).collect();
        list.extend(objects.procedures.iter().map(|r| (ObjectKind::Procedure, r.name.as_str())));
        for (i, (kind, name)) in list.iter().enumerate() {
            check_cancel(cancel)?;
            prog(DumpPhase::Routines, name, i, list.len(), stats, sink.bytes);
            match show_create_full(conn, *kind, db, name).await {
                Ok((text, mode)) => {
                    write_program(sink, opts, db, *kind, name, &text, mode.as_deref())?;
                    stats.routines += 1;
                }
                Err(e) => stats.warnings.push(format!("{} {db}.{name} skipped: {e}", kind.keyword())),
            }
        }
    }

    // ---- views
    if opts.views && structure_only_objects {
        let mut defs = Vec::new();
        for v in objects.views.iter().filter(|v| wanted(&opts.tables, v)) {
            check_cancel(cancel)?;
            match show_create_full(conn, ObjectKind::View, db, v).await {
                Ok((text, _)) => defs.push((v.clone(), text)),
                Err(e) => stats.warnings.push(format!("VIEW {db}.{v} skipped: {e}")),
            }
        }
        let defs = order_views(defs);
        let total = defs.len();
        for (i, (name, text)) in defs.into_iter().enumerate() {
            prog(DumpPhase::Views, &name, i, total, stats, sink.bytes);
            let mut text = strip_db_qualifier(&text, db);
            if opts.strip_definer {
                text = strip_definer(&text);
            }
            sink.w(&format!("--\n-- View {}\n--\n\n", quote_ident(&name)))?;
            if opts.add_drop {
                sink.w(&format!("DROP VIEW IF EXISTS {};\n", quote_ident(&name)))?;
            }
            sink.w(&text)?;
            sink.w(";\n\n")?;
            stats.views += 1;
        }
    }

    // ---- triggers (after the data, so that the restore does not fire them)
    if opts.triggers && structure_only_objects {
        let list: Vec<_> = objects
            .triggers
            .iter()
            .filter(|t| wanted(&opts.tables, &t.table))
            .collect();
        for (i, t) in list.iter().enumerate() {
            check_cancel(cancel)?;
            prog(DumpPhase::Triggers, &t.name, i, list.len(), stats, sink.bytes);
            match show_create_full(conn, ObjectKind::Trigger, db, &t.name).await {
                Ok((text, mode)) => {
                    write_program(sink, opts, db, ObjectKind::Trigger, &t.name, &text, mode.as_deref())?;
                    stats.triggers += 1;
                }
                Err(e) => stats.warnings.push(format!("TRIGGER {db}.{} skipped: {e}", t.name)),
            }
        }
    }

    // ---- events
    if opts.events && structure_only_objects {
        for (i, ev) in objects.events.iter().enumerate() {
            check_cancel(cancel)?;
            prog(DumpPhase::Events, &ev.name, i, objects.events.len(), stats, sink.bytes);
            match show_create_full(conn, ObjectKind::Event, db, &ev.name).await {
                Ok((text, mode)) => {
                    write_program(sink, opts, db, ObjectKind::Event, &ev.name, &text, mode.as_deref())?;
                    stats.events += 1;
                }
                Err(e) => stats.warnings.push(format!("EVENT {db}.{} skipped: {e}", ev.name)),
            }
        }
    }
    Ok(())
}

fn write_program(
    sink: &mut Sink<'_>,
    opts: &DumpOptions,
    db: &str,
    kind: ObjectKind,
    name: &str,
    text: &str,
    sql_mode: Option<&str>,
) -> Result<()> {
    let mut text = strip_db_qualifier(text, db);
    if opts.strip_definer {
        text = strip_definer(&text);
    }
    sink.w(&format!("--\n-- {} {}\n--\n\nDELIMITER ;;\n", kind.keyword(), quote_ident(name)))?;
    // NO_AUTO_CREATE_USER was removed in MySQL 8.0 and only matters for
    // GRANT; dropping it keeps MariaDB dumps restorable on MySQL.
    let sql_mode = sql_mode.map(|m| {
        m.split(',')
            .filter(|t| !t.is_empty() && *t != "NO_AUTO_CREATE_USER")
            .collect::<Vec<_>>()
            .join(",")
    });
    let sql_mode = sql_mode.as_deref();
    if let Some(m) = sql_mode {
        sink.w(&format!("SET SQL_MODE = {} ;;\n", quote_literal(m)))?;
    }
    if opts.add_drop {
        sink.w(&format!("DROP {} IF EXISTS {} ;;\n", kind.keyword(), quote_ident(name)))?;
    }
    sink.w(&text)?;
    sink.w(" ;;\n")?;
    if sql_mode.is_some() {
        sink.w("SET SQL_MODE = 'NO_AUTO_VALUE_ON_ZERO' ;;\n")?;
    }
    sink.w("DELIMITER ;\n\n")?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn dump_table_data(
    conn: &mut Conn,
    db: &str,
    table: &str,
    cols: &[&ColumnInfo],
    opts: &DumpOptions,
    sink: &mut Sink<'_>,
    cancel: &CancelToken,
    stats: &mut DumpStats,
    progress: &mut dyn FnMut(&DumpStats, u64),
) -> Result<()> {
    let col_list = cols.iter().map(|c| quote_ident(&c.name)).collect::<Vec<_>>().join(", ");
    let select = format!("SELECT {col_list} FROM {}", qualified(db, table));
    let insert_head = format!("INSERT INTO {} ({col_list}) VALUES\n", quote_ident(table));
    let rows_per = opts.rows_per_insert.max(1);
    let max_bytes = opts.max_insert_bytes.max(1024);

    let mut res = conn.query_iter(select).await?;
    let metas: Vec<ColumnMeta> = res
        .columns()
        .map(|c| c.iter().map(ColumnMeta::from_column).collect())
        .unwrap_or_default();
    let mut buf = String::new();
    let mut in_stmt = 0usize;
    let mut header_written = false;
    while let Some(row) = res.next().await? {
        if stats.rows % 1024 == 0 {
            check_cancel(cancel)?;
        }
        if !header_written {
            sink.w(&format!("--\n-- Data for table {}\n--\n\n", quote_ident(table)))?;
            header_written = true;
        }
        let values = row.unwrap();
        if in_stmt == 0 {
            buf.push_str(&insert_head);
        } else {
            buf.push_str(",\n");
        }
        buf.push('(');
        for (i, (v, m)) in values.into_iter().zip(metas.iter()).enumerate() {
            if i > 0 {
                buf.push(',');
            }
            buf.push_str(&Cell::from_value(v, m.binary).to_sql_literal(m.numeric));
        }
        buf.push(')');
        in_stmt += 1;
        stats.rows += 1;
        if in_stmt >= rows_per || buf.len() >= max_bytes {
            buf.push_str(";\n");
            sink.w(&buf)?;
            buf.clear();
            in_stmt = 0;
        }
        if stats.rows % 5000 == 0 {
            progress(stats, sink.bytes);
        }
    }
    if in_stmt > 0 {
        buf.push_str(";\n");
        sink.w(&buf)?;
    }
    Ok(())
}

// ---------------------------------------------------------------- files

/// `<label>_<YYYYmmdd_HHMMSS>.sql[.gz]` with the label made filesystem safe.
pub fn backup_file_name(label: &str, gzip: bool) -> String {
    let safe: String = label
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    let safe = if safe.is_empty() { "backup".to_string() } else { safe };
    format!(
        "{safe}_{}.sql{}",
        chrono::Local::now().format("%Y%m%d_%H%M%S"),
        if gzip { ".gz" } else { "" }
    )
}

/// Dump to a file; gzip-compressed when `opts.gzip` is set.
pub async fn dump_to_file(
    session: &Session,
    opts: &DumpOptions,
    path: &Path,
    progress: &mut (dyn FnMut(DumpProgress) + Send),
    cancel: &CancelToken,
) -> Result<DumpStats> {
    let file = std::fs::File::create(path)?;
    let result = if opts.gzip {
        let mut enc = flate2::write::GzEncoder::new(std::io::BufWriter::new(file), flate2::Compression::default());
        let r = dump(session, opts, &mut enc, progress, cancel).await;
        if r.is_ok() {
            enc.finish()?.flush()?;
        }
        r
    } else {
        let mut w = std::io::BufWriter::new(file);
        let r = dump(session, opts, &mut w, progress, cancel).await;
        if r.is_ok() {
            w.flush()?;
        }
        r
    };
    if result.is_err() {
        let _ = std::fs::remove_file(path);
    }
    result
}

/// Open a `.sql` or gzip-compressed `.sql.gz` file for [`restore`]. Gzip is
/// detected from the file's magic bytes, not its name.
pub fn open_backup_reader(path: &Path) -> Result<Box<dyn BufRead + Send>> {
    let mut f = std::fs::File::open(path)?;
    let mut magic = [0u8; 2];
    let n = f.read(&mut magic)?;
    std::io::Seek::seek(&mut f, std::io::SeekFrom::Start(0))?;
    if n == 2 && magic == [0x1f, 0x8b] {
        Ok(Box::new(std::io::BufReader::new(flate2::read::MultiGzDecoder::new(f))))
    } else {
        Ok(Box::new(std::io::BufReader::new(f)))
    }
}

// -------------------------------------------------------------- restore

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreOptions {
    /// Replay into this database (created if missing). `CREATE DATABASE`,
    /// `DROP DATABASE` and `USE` statements of the script are skipped.
    /// Only sensible for dumps of one database.
    pub target_database: Option<String>,
    /// Keep going after a failing statement.
    pub continue_on_error: bool,
    /// Size of the input if known, for progress percentages.
    pub total_bytes: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreProgress {
    pub statements: u64,
    pub errors: u64,
    pub bytes_read: u64,
    pub total_bytes: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailedStatement {
    /// 1-based index of the statement in the script.
    pub index: u64,
    /// The statement, truncated to 300 characters.
    pub sql: String,
    pub error: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreStats {
    pub statements: u64,
    pub skipped: u64,
    pub failed: Vec<FailedStatement>,
    /// Total number of failures (`failed` keeps at most 100).
    pub error_count: u64,
    /// Stopped at the first error (`continue_on_error` was off).
    pub aborted: bool,
    pub cancelled: bool,
    pub bytes_read: u64,
    pub duration: Duration,
}

impl RestoreStats {
    pub fn ok(&self) -> bool {
        self.error_count == 0 && !self.cancelled
    }
}

fn truncate_sql(sql: &str) -> String {
    let one_line = collapse_whitespace(sql);
    if one_line.chars().count() > 300 {
        let cut: String = one_line.chars().take(300).collect();
        format!("{cut}...")
    } else {
        one_line
    }
}

fn is_database_statement(sql: &str) -> bool {
    let kws = leading_keywords(sql, 2);
    match kws.first().map(String::as_str) {
        Some("USE") => true,
        Some("CREATE" | "DROP") => matches!(kws.get(1).map(String::as_str), Some("DATABASE" | "SCHEMA")),
        _ => false,
    }
}

/// Replay a SQL script, statement by statement, from `reader`.
pub async fn restore(
    session: &Session,
    mut reader: impl BufRead + Send,
    opts: RestoreOptions,
    progress: &mut (dyn FnMut(RestoreProgress) + Send),
    cancel: &CancelToken,
) -> Result<RestoreStats> {
    let started = Instant::now();
    let mut conn = session.dedicated().await?;
    let mut stats = RestoreStats::default();
    if let Some(db) = &opts.target_database {
        conn.query_drop(format!("CREATE DATABASE IF NOT EXISTS {}", quote_ident(db))).await?;
        conn.query_drop(format!("USE {}", quote_ident(db))).await?;
    }
    let mut splitter = StreamSplitter::new();
    let mut line = Vec::new();
    let mut ended = false;
    while !ended && !stats.aborted {
        line.clear();
        let n = reader.read_until(b'\n', &mut line)?;
        let statements = if n == 0 {
            ended = true;
            splitter.finish().into_iter().collect::<Vec<_>>()
        } else {
            stats.bytes_read += n as u64;
            let text = match std::str::from_utf8(&line) {
                Ok(s) => std::borrow::Cow::Borrowed(s),
                Err(_) => String::from_utf8_lossy(&line),
            };
            splitter.push_line(&text)
        };
        for sql in statements {
            if cancel.is_cancelled() {
                stats.cancelled = true;
                break;
            }
            if opts.target_database.is_some() && is_database_statement(&sql) {
                stats.skipped += 1;
                continue;
            }
            stats.statements += 1;
            match conn.query_drop(&sql).await {
                Ok(()) => {}
                Err(e) => {
                    let err = Error::from(e);
                    if err.is_connection_lost() {
                        return Err(err);
                    }
                    stats.error_count += 1;
                    if stats.failed.len() < 100 {
                        stats.failed.push(FailedStatement {
                            index: stats.statements,
                            sql: truncate_sql(&sql),
                            error: err.to_string(),
                        });
                    }
                    if !opts.continue_on_error {
                        stats.aborted = true;
                        break;
                    }
                }
            }
            if stats.statements % 200 == 0 {
                progress(RestoreProgress {
                    statements: stats.statements,
                    errors: stats.error_count,
                    bytes_read: stats.bytes_read,
                    total_bytes: opts.total_bytes,
                });
            }
        }
        if stats.cancelled {
            break;
        }
    }
    progress(RestoreProgress {
        statements: stats.statements,
        errors: stats.error_count,
        bytes_read: stats.bytes_read,
        total_bytes: opts.total_bytes,
    });
    let _ = conn.disconnect().await;
    stats.duration = started.elapsed();
    Ok(stats)
}

/// Restore from a `.sql` / `.sql.gz` file.
pub async fn restore_file(
    session: &Session,
    path: &Path,
    mut opts: RestoreOptions,
    progress: &mut (dyn FnMut(RestoreProgress) + Send),
    cancel: &CancelToken,
) -> Result<RestoreStats> {
    if opts.total_bytes.is_none() {
        opts.total_bytes = std::fs::metadata(path).ok().map(|m| m.len());
    }
    let reader = open_backup_reader(path)?;
    restore(session, reader, opts, progress, cancel).await
}

/// The MySQL session behind an engine-independent session, or
/// [`Error::Unsupported`] for other engines.
pub fn mysql_session(session: &crate::engine::Session) -> Result<&Session> {
    match session {
        crate::engine::Session::MySql(s) => Ok(s),
        other => Err(crate::engine::unsupported(other.kind(), "SQL dump backup and restore")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_definers() {
        assert_eq!(
            strip_definer("CREATE DEFINER=`root`@`%` PROCEDURE `p`() BEGIN END"),
            "CREATE PROCEDURE `p`() BEGIN END"
        );
        assert_eq!(
            strip_definer("CREATE ALGORITHM=UNDEFINED DEFINER=`ro``ot`@`local host` SQL SECURITY DEFINER VIEW `v` AS select 1"),
            "CREATE ALGORITHM=UNDEFINED SQL SECURITY DEFINER VIEW `v` AS select 1"
        );
        assert_eq!(
            strip_definer("CREATE DEFINER=CURRENT_USER() EVENT e ON SCHEDULE EVERY 1 DAY DO SELECT 1"),
            "CREATE EVENT e ON SCHEDULE EVERY 1 DAY DO SELECT 1"
        );
        assert_eq!(
            strip_definer("CREATE DEFINER = 'a'@'b' TRIGGER t BEFORE INSERT ON x FOR EACH ROW SET NEW.a = 1"),
            "CREATE TRIGGER t BEFORE INSERT ON x FOR EACH ROW SET NEW.a = 1"
        );
        assert_eq!(strip_definer("CREATE TABLE t (a int)"), "CREATE TABLE t (a int)");
    }

    #[test]
    fn strips_qualifiers() {
        assert_eq!(
            strip_db_qualifier("select `d`.`t`.`a` AS `a` from `d`.`t`", "d"),
            "select `t`.`a` AS `a` from `t`"
        );
        assert_eq!(strip_db_qualifier("select `x`.`t`.`a`", "d"), "select `x`.`t`.`a`");
    }

    #[test]
    fn strips_auto_increment() {
        let c = "CREATE TABLE `t` (\n  `id` int NOT NULL AUTO_INCREMENT,\n  PRIMARY KEY (`id`)\n) ENGINE=InnoDB AUTO_INCREMENT=42 DEFAULT CHARSET=utf8mb4";
        assert_eq!(
            strip_auto_increment_option(c),
            "CREATE TABLE `t` (\n  `id` int NOT NULL AUTO_INCREMENT,\n  PRIMARY KEY (`id`)\n) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4"
        );
    }

    #[test]
    fn orders_views_by_dependency() {
        let defs = vec![
            ("b".to_string(), "CREATE VIEW `b` AS select * from `a`".to_string()),
            ("a".to_string(), "CREATE VIEW `a` AS select * from `t`".to_string()),
            ("c".to_string(), "CREATE VIEW `c` AS select * from `b`".to_string()),
        ];
        let names: Vec<String> = order_views(defs).into_iter().map(|d| d.0).collect();
        assert_eq!(names, ["a", "b", "c"]);
    }

    #[test]
    fn file_names() {
        let n = backup_file_name("my db/x", true);
        assert!(n.starts_with("my_db_x_") && n.ends_with(".sql.gz"), "{n}");
        assert!(backup_file_name("", false).starts_with("backup_"));
    }

    #[test]
    fn database_statements_detected() {
        assert!(is_database_statement("USE `x`"));
        assert!(is_database_statement("create database if not exists x"));
        assert!(is_database_statement("DROP SCHEMA x"));
        assert!(!is_database_statement("DROP TABLE x"));
        assert!(!is_database_statement("CREATE TABLE x (a int)"));
    }
}
