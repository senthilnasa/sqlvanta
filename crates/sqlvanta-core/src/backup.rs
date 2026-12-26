//! Backup (SQL dump) and restore.
//!
//! The MySQL / MariaDB dump lives here; PostgreSQL, SQL Server and SQLite have
//! their own modules. [`dump_session_to_file`] and [`restore_session_file`]
//! work with any engine.
//!
//! For MySQL and MariaDB,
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

use std::collections::BTreeSet;
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use flate2::write::GzEncoder;
use mysql_async::prelude::*;
use mysql_async::{Conn, Row};
use serde::{Deserialize, Serialize};

use crate::db::meta::{self, ColumnInfo, ObjectKind};
use crate::db::value::{value_to_string, Cell, ColumnMeta};
use crate::db::{CancelToken, Session};
use crate::engine::Session as AnySession;
use crate::profile::EngineKind;
use crate::sql::classify::leading_keywords;
use crate::sql::classify::strip_leading_comments;
use crate::sql::splitter::{before_delimiter, check_statement_size, comment_text, read_line_capped, StreamSplitter, MAX_STATEMENT_BYTES};
use crate::sql::{qualified, quote_ident, quote_literal};
use crate::{Error, Result};

mod mssql;
pub(crate) mod oracle;
mod postgres;
mod restore;
mod shared;
mod split;
mod sqlite;

/// One object to dump, when only some objects are chosen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DumpObject {
    pub kind: ObjectKind,
    pub name: String,
}

/// What to put into a dump, and how to write it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DumpOptions {
    /// Databases to dump (at least one).
    pub databases: Vec<String>,
    /// Restrict tables (and views) to these names. Only valid together with
    /// exactly one database.
    pub tables: Option<Vec<String>>,
    /// Restrict every object type to this list (exactly one database).
    pub objects: Option<Vec<DumpObject>>,
    pub structure: bool,
    pub data: bool,
    pub routines: bool,
    pub triggers: bool,
    pub events: bool,
    pub views: bool,
    /// Emit `DROP ... IF EXISTS` before every table and object.
    pub add_drop: bool,
    /// Emit `DROP DATABASE IF EXISTS`: everything in the database is lost on
    /// restore. Off unless asked for.
    pub drop_database: bool,
    /// Emit `CREATE DATABASE IF NOT EXISTS`.
    pub create_database: bool,
    /// Emit `USE` (otherwise the dump is restored into the connection's
    /// current database).
    pub use_database: bool,
    /// Several rows per `INSERT`.
    pub bulk_insert: bool,
    /// Maximum rows per extended `INSERT`.
    pub rows_per_insert: usize,
    /// Maximum size of one extended `INSERT` statement in bytes.
    pub max_insert_bytes: usize,
    /// Read all tables from one consistent snapshot (InnoDB).
    pub single_transaction: bool,
    /// `LOCK TABLES ... READ` on each table while its rows are read.
    pub lock_tables: bool,
    /// Run `FLUSH LOGS` / `FLUSH BINARY LOGS` / `FLUSH RELAY LOGS` first.
    pub flush_logs: bool,
    pub flush_master_logs: bool,
    pub flush_slave_logs: bool,
    /// Write `SET FOREIGN_KEY_CHECKS = 0` into the file.
    pub fk_checks_off: bool,
    /// `LOCK TABLES ... WRITE` around the `INSERT`s of each table.
    pub lock_inserts: bool,
    /// `DISABLE KEYS` / `ENABLE KEYS` around the `INSERT`s of each table.
    pub disable_keys: bool,
    /// Write the tool version and the date as comments.
    pub version_comment: bool,
    /// Remove `DEFINER=...` from views, routines, triggers and events.
    pub strip_definer: bool,
    /// Fail on an object that cannot be read instead of skipping it.
    pub abort_on_error: bool,
    /// The rest is used by [`dump_to_file`]: one file per object in a folder.
    pub file_per_object: bool,
    /// Prefix the file (or folder) name with the date and time.
    pub timestamp: bool,
    /// Add to an existing file instead of replacing it.
    pub append: bool,
    /// gzip-compress the output.
    pub gzip: bool,
    /// Write a zip archive.
    pub zip: bool,
    /// Collations the receiving server knows; others are replaced (copy
    /// between MySQL and MariaDB).
    #[serde(skip)]
    pub known_collations: Option<BTreeSet<String>>,
    /// Oracle: write `CREATE`, not `CREATE OR REPLACE`, so that nothing in
    /// the receiving schema is overwritten.
    #[serde(skip)]
    pub no_replace: bool,
}

impl Default for DumpOptions {
    fn default() -> Self {
        Self {
            databases: Vec::new(),
            tables: None,
            objects: None,
            structure: true,
            data: true,
            routines: true,
            triggers: true,
            events: true,
            views: true,
            add_drop: true,
            drop_database: false,
            create_database: true,
            use_database: true,
            bulk_insert: true,
            rows_per_insert: 500,
            max_insert_bytes: 1 << 20,
            single_transaction: true,
            lock_tables: false,
            flush_logs: false,
            flush_master_logs: false,
            flush_slave_logs: false,
            fk_checks_off: true,
            lock_inserts: false,
            disable_keys: false,
            version_comment: true,
            strip_definer: true,
            abort_on_error: false,
            file_per_object: false,
            timestamp: false,
            append: false,
            gzip: false,
            zip: false,
            known_collations: None,
            no_replace: false,
        }
    }
}

impl DumpOptions {
    /// Options for dumping one whole database with the defaults.
    pub fn for_database(db: impl Into<String>) -> Self {
        Self { databases: vec![db.into()], ..Default::default() }
    }

    /// Is every object of the databases part of the dump?
    fn whole_databases(&self) -> bool {
        self.tables.is_none() && self.objects.is_none() && self.structure && self.views && self.routines && self.triggers && self.events
    }

    /// Reject combinations that would give a wrong or destructive script.
    pub fn validate(&self) -> Result<()> {
        let err = |m: &str| Err(Error::invalid(m));
        if self.databases.is_empty() {
            return err("Select at least one database to back up");
        }
        if (self.tables.is_some() || self.objects.is_some()) && self.databases.len() != 1 {
            return err("Choosing objects works only when backing up exactly one database");
        }
        if self.drop_database {
            if !(self.create_database && self.use_database) {
                return err("Dropping the database needs both \"CREATE DATABASE\" and \"USE database\"");
            }
            if !self.whole_databases() {
                return err(
                    "Dropping the database would lose the objects that are not in the backup: back up everything, or switch it off",
                );
            }
            if let Some(d) = self.databases.iter().find(|d| is_system_database(d)) {
                return Err(Error::invalid(format!("The system database '{d}' cannot be dropped")));
            }
        }
        if self.lock_tables && self.single_transaction {
            return err("\"Lock all tables for read\" and \"Single transaction\" exclude each other");
        }
        if self.zip && self.gzip {
            return err("Choose either zip or gzip");
        }
        if self.zip && self.append {
            return err("Appending to a zip file is not supported");
        }
        Ok(())
    }
}

/// `information_schema`, `performance_schema`, `mysql` and `sys`.
pub fn is_system_database(name: &str) -> bool {
    matches!(name.to_ascii_lowercase().as_str(), "information_schema" | "performance_schema" | "mysql" | "sys")
}

/// Databases (schemas for PostgreSQL) that belong to the server.
pub fn is_system_database_for(kind: EngineKind, name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    match kind {
        EngineKind::MySql => is_system_database(name),
        EngineKind::Postgres => n == "information_schema" || n.starts_with("pg_"),
        EngineKind::SqlServer => matches!(n.as_str(), "master" | "model" | "msdb" | "tempdb"),
        EngineKind::Sqlite => n == "temp",
        EngineKind::Oracle => crate::db::meta::is_oracle_system(name),
        EngineKind::MongoDb => matches!(n.as_str(), "admin" | "local" | "config"),
        EngineKind::Redis => false,
    }
}

/// Replace collations in a `CREATE` statement that the receiving server does
/// not know. Returns the statement and the names that were replaced.
pub fn map_collations(sql: &str, known: &BTreeSet<String>) -> (String, Vec<String>) {
    let lower = sql.to_ascii_lowercase();
    let b = lower.as_bytes();
    let (mut out, mut copied, mut replaced) = (String::new(), 0, Vec::new());
    let mut quote = None;
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if let Some(q) = quote {
            if c == b'\\' {
                i += 1;
            } else if c == q {
                quote = None;
            }
        } else if matches!(c, b'\'' | b'"' | b'`') {
            quote = Some(c);
        } else if b[i..].starts_with(b"collate") {
            let mut s = i + 7;
            while s < b.len() && matches!(b[s], b' ' | b'=') {
                s += 1;
            }
            let mut e = s;
            while e < b.len() && (b[e].is_ascii_alphanumeric() || b[e] == b'_') {
                e += 1;
            }
            let name = &lower[s..e];
            if !name.is_empty() && !known.contains(name) {
                let charset = name.split('_').next().unwrap_or("utf8mb4");
                let charset = if charset == "uca1400" { "utf8mb4" } else { charset };
                let candidates = if name.ends_with("_bin") || name.ends_with("_cs") {
                    vec![format!("{charset}_bin")]
                } else {
                    ["unicode_520_ci", "unicode_ci", "general_ci"].iter().map(|x| format!("{charset}_{x}")).collect()
                };
                if let Some(new) = candidates.into_iter().find(|n| known.contains(n)) {
                    out.push_str(&sql[copied..s]);
                    out.push_str(&new);
                    copied = e;
                    replaced.push(name.to_string());
                }
            }
            i = e.max(i + 1);
            continue;
        }
        i += 1;
    }
    out.push_str(&sql[copied..]);
    (out, replaced)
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
    /// The file or folder [`dump_to_file`] wrote.
    pub path: PathBuf,
}

/// Session settings written at the top of every script file.
fn header(opts: &DumpOptions) -> String {
    let fk = if opts.fk_checks_off { "SET FOREIGN_KEY_CHECKS = 0;\n" } else { "" };
    format!("SET NAMES utf8mb4;\nSET time_zone = '+00:00';\n{fk}SET UNIQUE_CHECKS = 0;\nSET SQL_MODE = 'NO_AUTO_VALUE_ON_ZERO';\n\n")
}

fn footer(opts: &DumpOptions) -> String {
    let fk = if opts.fk_checks_off { "SET FOREIGN_KEY_CHECKS = 1;\n" } else { "" };
    format!("\nSET SQL_MODE = DEFAULT;\nSET UNIQUE_CHECKS = 1;\n{fk}")
}

/// Where a dump goes: one stream, or one file per object.
trait DumpOut: Write + Send {
    /// Whether every object gets its own file.
    fn split(&self) -> bool {
        false
    }
    /// Start the file of the next object.
    fn next_file(&mut self, _name: &str) -> Result<()> {
        Ok(())
    }
}

struct Stream<'a>(&'a mut (dyn Write + Send));

impl Write for Stream<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

impl DumpOut for Stream<'_> {}

struct Sink<'a> {
    out: &'a mut dyn DumpOut,
    bytes: u64,
    header: String,
    footer: String,
    /// A per-object file is open.
    open: bool,
}

impl Sink<'_> {
    fn w(&mut self, s: &str) -> Result<()> {
        self.out.write_all(s.as_bytes())?;
        self.bytes += s.len() as u64;
        Ok(())
    }

    /// With one file per object: finish the current file and start `name`,
    /// selecting `use_db` inside it.
    fn file(&mut self, name: &str, use_db: Option<&str>) -> Result<()> {
        if !self.out.split() {
            return Ok(());
        }
        let context = use_db.map(|db| format!("USE {};\n\n", quote_ident(db))).unwrap_or_default();
        self.file_with(name, &context)
    }

    /// As [`Sink::file`], with the statements that set the context.
    fn file_with(&mut self, name: &str, context: &str) -> Result<()> {
        if !self.out.split() {
            return Ok(());
        }
        self.finish_file()?;
        self.out.next_file(name)?;
        self.open = true;
        let header = self.header.clone();
        self.w(&header)?;
        self.w(context)
    }

    fn finish_file(&mut self) -> Result<()> {
        if self.open {
            let footer = self.footer.clone();
            self.w(&footer)?;
            self.open = false;
        }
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
            let digits = tail[p + " AUTO_INCREMENT=".len()..].bytes().take_while(u8::is_ascii_digit).count();
            format!("{head}{}{}", &tail[..p], &tail[p + " AUTO_INCREMENT=".len() + digits..])
        }
        None => create.to_string(),
    }
}

/// `SHOW CREATE` returning the statement and, for stored programs, the
/// `sql_mode` it was created with.
pub(crate) async fn show_create_full(conn: &mut Conn, kind: ObjectKind, db: &str, name: &str) -> Result<(String, Option<String>)> {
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
        // Oracle kinds.
        _ => &[],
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
    dump_into(Source::MySql(session), opts, &mut Stream(out), progress, cancel).await
}

/// Write a dump of a connection of any engine to `out`.
pub async fn dump_session(
    session: &AnySession,
    opts: &DumpOptions,
    out: &mut (dyn Write + Send),
    progress: &mut (dyn FnMut(DumpProgress) + Send),
    cancel: &CancelToken,
) -> Result<DumpStats> {
    dump_into(Source::of(session), opts, &mut Stream(out), progress, cancel).await
}

/// What a dump reads from.
#[derive(Clone, Copy)]
enum Source<'a> {
    MySql(&'a Session),
    /// PostgreSQL, SQL Server or SQLite.
    Other(&'a AnySession),
}

impl<'a> Source<'a> {
    fn of(session: &'a AnySession) -> Self {
        session.as_mysql().map_or(Source::Other(session), Source::MySql)
    }
}

async fn dump_into(
    source: Source<'_>,
    opts: &DumpOptions,
    out: &mut dyn DumpOut,
    progress: &mut (dyn FnMut(DumpProgress) + Send),
    cancel: &CancelToken,
) -> Result<DumpStats> {
    opts.validate()?;
    let session = match source {
        Source::MySql(s) => s,
        Source::Other(s) => return dump_other(s, opts, out, progress, cancel).await,
    };
    let started = Instant::now();
    let mut conn = session.dedicated().await?;
    conn.query_drop("SET NAMES utf8mb4").await?;
    conn.query_drop("SET time_zone = '+00:00'").await?;
    // `SHOW CREATE` follows the session's mode; the dump is restored without
    // ANSI_QUOTES or NO_BACKSLASH_ESCAPES, so it has to be read without them.
    conn.query_drop("SET SESSION sql_mode = ''").await?;
    conn.query_drop("SET SESSION group_concat_max_len = 1048576").await.ok();
    let mut stats = DumpStats::default();
    for (on, sql) in
        [(opts.flush_logs, "FLUSH LOGS"), (opts.flush_master_logs, "FLUSH BINARY LOGS"), (opts.flush_slave_logs, "FLUSH RELAY LOGS")]
    {
        if on {
            if let Err(e) = conn.query_drop(sql).await {
                if opts.abort_on_error {
                    return Err(e.into());
                }
                stats.warnings.push(format!("{sql} failed: {e}"));
            }
        }
    }
    if opts.single_transaction {
        conn.query_drop("SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ").await?;
        conn.query_drop("START TRANSACTION WITH CONSISTENT SNAPSHOT").await?;
    }
    let mut sink = Sink { out, bytes: 0, header: header(opts), footer: footer(opts), open: false };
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

/// The PostgreSQL, SQL Server and SQLite dumps.
async fn dump_other(
    session: &AnySession,
    opts: &DumpOptions,
    out: &mut dyn DumpOut,
    progress: &mut (dyn FnMut(DumpProgress) + Send),
    cancel: &CancelToken,
) -> Result<DumpStats> {
    let started = Instant::now();
    let kind = session.kind();
    let (header, footer) = match kind {
        EngineKind::Postgres => (postgres::HEADER, ""),
        EngineKind::SqlServer => (mssql::HEADER, ""),
        EngineKind::Sqlite => (sqlite::HEADER, sqlite::FOOTER),
        EngineKind::Oracle => (oracle::HEADER, oracle::FOOTER),
        EngineKind::MySql => return Err(Error::invalid("MySQL connections use the MySQL dump")),
        EngineKind::MongoDb | EngineKind::Redis => return Err(crate::engine::unsupported(session.kind(), "SQL dumps")),
    };
    let mut intro = String::new();
    if opts.version_comment {
        intro = format!(
            "-- SQLvanta {} dump\n-- Server: {} {}\n-- Date: {}\n\n",
            env!("CARGO_PKG_VERSION"),
            kind.label(),
            comment_text(&session.info().version),
            chrono::Utc::now().format("%Y-%m-%d %H:%M:%S UTC")
        );
    }
    let mut stats = DumpStats::default();
    let mut sink = Sink { out, bytes: 0, header: header.to_string(), footer: footer.to_string(), open: false };
    if sink.out.split() {
        sink.header.insert_str(0, &intro);
    } else {
        sink.w(&intro)?;
        sink.w(header)?;
    }
    let mut dump = shared::Dump::new(opts, &mut sink, progress, cancel, &mut stats);
    // Boxed: these futures are large, and Windows gives the main thread 1 MB.
    match kind {
        EngineKind::Postgres => Box::pin(postgres::dump(session, &mut dump)).await?,
        EngineKind::SqlServer => Box::pin(mssql::dump(session, &mut dump)).await?,
        EngineKind::Oracle => Box::pin(oracle::dump(session, &mut dump)).await?,
        _ => Box::pin(sqlite::dump(session, &mut dump)).await?,
    }
    dump.progress(DumpPhase::Done, "", 0, 0);
    if sink.out.split() {
        sink.finish_file()?;
    } else {
        sink.w(footer)?;
    }
    sink.out.flush()?;
    stats.bytes = sink.bytes;
    stats.duration = started.elapsed();
    Ok(stats)
}

/// Apply the collation mapping of `opts` to a definition.
fn adapt(opts: &DumpOptions, sql: String, stats: &mut DumpStats) -> String {
    let Some(known) = &opts.known_collations else { return sql };
    let (sql, replaced) = map_collations(&sql, known);
    for name in replaced {
        let note = format!("Collation {name} does not exist on the target; a close one is used");
        if !stats.warnings.contains(&note) {
            stats.warnings.push(note);
        }
    }
    sql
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
    let mut intro = String::new();
    if opts.version_comment {
        intro = format!(
            "-- SQLvanta {} dump\n-- Server: {}\n-- Date: {}\n\n",
            env!("CARGO_PKG_VERSION"),
            comment_text(&session.info.version),
            chrono::Utc::now().format("%Y-%m-%d %H:%M:%S UTC")
        );
    }
    if sink.out.split() {
        sink.header.insert_str(0, &intro);
    } else {
        sink.w(&intro)?;
        let header = sink.header.clone();
        sink.w(&header)?;
    }
    let all_dbs = meta::list_databases(conn).await?;
    for db in &opts.databases {
        check_cancel(cancel)?;
        let info = all_dbs.iter().find(|d| &d.name == db).ok_or_else(|| Error::invalid(format!("Database '{db}' does not exist")))?;
        stats.databases += 1;
        if opts.create_database || opts.use_database {
            sink.file(&format!("database_{db}"), None)?;
        }
        sink.w(&format!("--\n-- Database: {}\n--\n\n", comment_text(db)))?;
        if opts.drop_database {
            sink.w(&format!("DROP DATABASE IF EXISTS {};\n", quote_ident(db)))?;
        }
        if opts.create_database {
            let create = format!(
                "CREATE DATABASE IF NOT EXISTS {} DEFAULT CHARACTER SET {} COLLATE {};\n",
                quote_ident(db),
                info.charset,
                info.collation
            );
            sink.w(&adapt(opts, create, stats))?;
        }
        if opts.use_database {
            sink.w(&format!("USE {};\n", quote_ident(db)))?;
        }
        sink.w("\n")?;
        dump_database(conn, db, opts, sink, progress, cancel, stats).await?;
    }
    if sink.out.split() {
        sink.finish_file()?;
    } else {
        let footer = sink.footer.clone();
        sink.w(&footer)?;
    }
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

/// Is `name` of `kind` part of the dump? `table` is the table a trigger
/// belongs to.
fn wanted(opts: &DumpOptions, kind: ObjectKind, name: &str, table: Option<&str>) -> bool {
    if let Some(list) = &opts.objects {
        if !list.iter().any(|o| o.kind == kind && o.name == name) {
            return false;
        }
    }
    let by_table = matches!(kind, ObjectKind::Table | ObjectKind::View | ObjectKind::Trigger);
    match &opts.tables {
        Some(list) if by_table => list.iter().any(|n| n == table.unwrap_or(name)),
        _ => true,
    }
}

/// An object that cannot be read: a warning, or the end of the dump.
fn skip(opts: &DumpOptions, stats: &mut DumpStats, what: String, e: Error) -> Result<()> {
    if opts.abort_on_error {
        return Err(Error::invalid(format!("{what}: {e}")));
    }
    stats.warnings.push(format!("{what} skipped: {e}"));
    Ok(())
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
    let tables: Vec<_> = objects.tables.iter().filter(|t| wanted(opts, ObjectKind::Table, &t.name, None)).collect();
    if let Some(list) = &opts.tables {
        let known: Vec<&str> = objects.tables.iter().map(|t| t.name.as_str()).chain(objects.views.iter().map(String::as_str)).collect();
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
    let use_db = opts.use_database.then_some(db);
    // With several databases, file names carry the database.
    let prefix = if opts.databases.len() > 1 { format!("{db}.") } else { String::new() };

    // ---- tables: structure + data
    if opts.structure || opts.data {
        for (i, t) in tables.iter().enumerate() {
            check_cancel(cancel)?;
            prog(DumpPhase::Tables, &t.name, i, tables.len(), stats, sink.bytes);
            sink.file(&format!("{prefix}tbl_{}", t.name), use_db)?;
            if opts.structure {
                let (create, _) = show_create_full(conn, ObjectKind::Table, db, &t.name).await?;
                sink.w(&format!("--\n-- Table structure for {}\n--\n\n", comment_text(&quote_ident(&t.name))))?;
                if opts.add_drop {
                    sink.w(&format!("DROP TABLE IF EXISTS {};\n", quote_ident(&t.name)))?;
                }
                sink.w(&adapt(opts, strip_db_qualifier(&create, db), stats))?;
                sink.w(";\n\n")?;
            }
            if opts.data {
                let cols = meta::columns(conn, db, &t.name).await?;
                let cols: Vec<&ColumnInfo> = cols.iter().filter(|c| !c.is_generated()).collect::<Vec<_>>();
                if !cols.is_empty() {
                    let lock = format!("LOCK TABLES {} READ", qualified(db, &t.name));
                    if opts.lock_tables {
                        conn.query_drop(lock).await?;
                    }
                    let result = dump_table_data(conn, db, &t.name, &cols, opts, sink, cancel, stats, &mut |s, b| {
                        prog(DumpPhase::Tables, &t.name, i, tables.len(), s, b)
                    })
                    .await;
                    if opts.lock_tables {
                        conn.query_drop("UNLOCK TABLES").await?;
                    }
                    result?;
                }
            }
            stats.tables += 1;
        }
    }

    // ---- routines (before views: a view may call a function)
    if opts.routines && opts.structure {
        let mut list: Vec<(ObjectKind, &str)> = objects.functions.iter().map(|r| (ObjectKind::Function, r.name.as_str())).collect();
        list.extend(objects.procedures.iter().map(|r| (ObjectKind::Procedure, r.name.as_str())));
        list.retain(|(k, n)| wanted(opts, *k, n, None));
        for (i, (kind, name)) in list.iter().enumerate() {
            check_cancel(cancel)?;
            prog(DumpPhase::Routines, name, i, list.len(), stats, sink.bytes);
            match show_create_full(conn, *kind, db, name).await {
                Ok((text, mode)) => {
                    let file = if *kind == ObjectKind::Function { "func_" } else { "sp_" };
                    sink.file(&format!("{prefix}{file}{name}"), use_db)?;
                    write_program(sink, opts, db, *kind, name, &adapt(opts, text, stats), mode.as_deref())?;
                    stats.routines += 1;
                }
                Err(e) => skip(opts, stats, format!("{} {db}.{name}", kind.keyword()), e)?,
            }
        }
    }

    // ---- views
    if opts.views && opts.structure {
        let mut defs = Vec::new();
        for v in objects.views.iter().filter(|v| wanted(opts, ObjectKind::View, v, None)) {
            check_cancel(cancel)?;
            match show_create_full(conn, ObjectKind::View, db, v).await {
                Ok((text, _)) => defs.push((v.clone(), text)),
                Err(e) => skip(opts, stats, format!("VIEW {db}.{v}"), e)?,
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
            sink.file(&format!("{prefix}view_{name}"), use_db)?;
            sink.w(&format!("--\n-- View {}\n--\n\n", comment_text(&quote_ident(&name))))?;
            if opts.add_drop {
                sink.w(&format!("DROP VIEW IF EXISTS {};\n", quote_ident(&name)))?;
            }
            sink.w(&adapt(opts, text, stats))?;
            sink.w(";\n\n")?;
            stats.views += 1;
        }
    }

    // ---- triggers (after the data, so that the restore does not fire them)
    if opts.triggers && opts.structure {
        let list: Vec<_> = objects.triggers.iter().filter(|t| wanted(opts, ObjectKind::Trigger, &t.name, Some(&t.table))).collect();
        for (i, t) in list.iter().enumerate() {
            check_cancel(cancel)?;
            prog(DumpPhase::Triggers, &t.name, i, list.len(), stats, sink.bytes);
            match show_create_full(conn, ObjectKind::Trigger, db, &t.name).await {
                Ok((text, mode)) => {
                    sink.file(&format!("{prefix}trg_{}", t.name), use_db)?;
                    write_program(sink, opts, db, ObjectKind::Trigger, &t.name, &text, mode.as_deref())?;
                    stats.triggers += 1;
                }
                Err(e) => skip(opts, stats, format!("TRIGGER {db}.{}", t.name), e)?,
            }
        }
    }

    // ---- events
    if opts.events && opts.structure {
        let list: Vec<_> = objects.events.iter().filter(|e| wanted(opts, ObjectKind::Event, &e.name, None)).collect();
        for (i, ev) in list.iter().enumerate() {
            check_cancel(cancel)?;
            prog(DumpPhase::Events, &ev.name, i, list.len(), stats, sink.bytes);
            match show_create_full(conn, ObjectKind::Event, db, &ev.name).await {
                Ok((text, mode)) => {
                    sink.file(&format!("{prefix}event_{}", ev.name), use_db)?;
                    write_program(sink, opts, db, ObjectKind::Event, &ev.name, &text, mode.as_deref())?;
                    stats.events += 1;
                }
                Err(e) => skip(opts, stats, format!("EVENT {db}.{}", ev.name), e)?,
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
    sink.w(&format!("--\n-- {} {}\n--\n\nDELIMITER ;;\n", kind.keyword(), comment_text(&quote_ident(name))))?;
    // NO_AUTO_CREATE_USER was removed in MySQL 8.0 and only matters for
    // GRANT; dropping it keeps MariaDB dumps restorable on MySQL.
    let sql_mode = sql_mode.map(|m| m.split(',').filter(|t| !t.is_empty() && *t != "NO_AUTO_CREATE_USER").collect::<Vec<_>>().join(","));
    let sql_mode = sql_mode.as_deref();
    if let Some(m) = sql_mode {
        sink.w(&format!("SET SQL_MODE = {} ;;\n", quote_literal(m)))?;
    }
    if opts.add_drop {
        sink.w(&format!("DROP {} IF EXISTS {} ;;\n", kind.keyword(), quote_ident(name)))?;
    }
    sink.w(&text)?;
    sink.w(&format!("{};;\n", before_delimiter(&text)))?;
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
    progress: &mut (dyn FnMut(&DumpStats, u64) + Send),
) -> Result<()> {
    let col_list = cols.iter().map(|c| quote_ident(&c.name)).collect::<Vec<_>>().join(", ");
    let select = format!("SELECT {col_list} FROM {}", qualified(db, table));
    let insert_head = format!("INSERT INTO {} ({col_list}) VALUES\n", quote_ident(table));
    let rows_per = if opts.bulk_insert { opts.rows_per_insert.max(1) } else { 1 };
    let max_bytes = opts.max_insert_bytes.clamp(1024, 16 << 20);

    let mut res = conn.query_iter(select).await?;
    let metas: Vec<ColumnMeta> = res.columns().map(|c| c.iter().map(ColumnMeta::from_column).collect()).unwrap_or_default();
    let mut buf = String::new();
    let mut in_stmt = 0usize;
    let mut header_written = false;
    while let Some(row) = res.next().await? {
        if stats.rows % 1024 == 0 {
            check_cancel(cancel)?;
        }
        if !header_written {
            sink.w(&format!("--\n-- Data for table {}\n--\n\n", comment_text(&quote_ident(table))))?;
            if opts.lock_inserts {
                sink.w(&format!("LOCK TABLES {} WRITE;\n", quote_ident(table)))?;
            }
            if opts.disable_keys {
                sink.w(&format!("/*!40000 ALTER TABLE {} DISABLE KEYS */;\n", quote_ident(table)))?;
            }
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
    if header_written {
        if opts.disable_keys {
            sink.w(&format!("/*!40000 ALTER TABLE {} ENABLE KEYS */;\n", quote_ident(table)))?;
        }
        if opts.lock_inserts {
            sink.w("UNLOCK TABLES;\n")?;
        }
        sink.w("\n")?;
    }
    Ok(())
}

// ---------------------------------------------------------------- files

/// `<label>_<YYYYmmdd_HHMMSS>.sql[.gz]` with the label made filesystem safe.
pub fn backup_file_name(label: &str, gzip: bool) -> String {
    let safe: String = label.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect();
    let safe = if safe.is_empty() { "backup".to_string() } else { safe };
    format!("{safe}_{}.sql{}", chrono::Local::now().format("%Y%m%d_%H%M%S"), if gzip { ".gz" } else { "" })
}

/// An object name as part of a file name.
fn safe_file_part(name: &str) -> String {
    name.chars().map(|c| if c.is_control() || "<>:\"/\\|?*".contains(c) { '_' } else { c }).collect()
}

/// `path` without `.sql`, `.gz` and `.zip` endings.
fn file_stem(path: &Path) -> String {
    let mut name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    for ext in [".zip", ".gz", ".sql"] {
        if name.to_ascii_lowercase().ends_with(ext) {
            name.truncate(name.len() - ext.len());
        }
    }
    if name.is_empty() {
        name = "backup".into();
    }
    name
}

/// A writer that is plain or gzip.
enum FileOut {
    Plain(BufWriter<File>),
    Gzip(Box<GzEncoder<BufWriter<File>>>),
}

impl FileOut {
    fn new(file: File, gzip: bool) -> Self {
        if gzip {
            FileOut::Gzip(Box::new(GzEncoder::new(BufWriter::new(file), flate2::Compression::default())))
        } else {
            FileOut::Plain(BufWriter::new(file))
        }
    }
    fn finish(self) -> std::io::Result<()> {
        match self {
            FileOut::Plain(mut w) => w.flush(),
            FileOut::Gzip(w) => w.finish()?.flush(),
        }
    }
    fn writer(&mut self) -> &mut dyn Write {
        match self {
            FileOut::Plain(w) => w,
            FileOut::Gzip(w) => w,
        }
    }
}

/// One file per object in a folder.
struct Folder {
    dir: PathBuf,
    prefix: String,
    gzip: bool,
    append: bool,
    current: Option<FileOut>,
    used: BTreeSet<String>,
    /// Files this run created, removed again if it fails.
    created: Vec<PathBuf>,
}

impl Folder {
    fn close(&mut self) -> std::io::Result<()> {
        match self.current.take() {
            Some(f) => f.finish(),
            None => Ok(()),
        }
    }
}

impl Write for Folder {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match &mut self.current {
            Some(f) => f.writer().write(buf),
            None => Err(std::io::Error::other("no file is open")),
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// `name` made unique (ignoring case, for Windows) among the files written.
fn unique(used: &mut BTreeSet<String>, name: &str) -> String {
    let base = safe_file_part(name);
    let mut name = base.clone();
    let mut n = 2;
    while !used.insert(name.to_lowercase()) {
        name = format!("{base}_{n}");
        n += 1;
    }
    name
}

impl DumpOut for Folder {
    fn split(&self) -> bool {
        true
    }
    fn next_file(&mut self, name: &str) -> Result<()> {
        self.close()?;
        let name = unique(&mut self.used, name);
        let path = self.dir.join(format!("{}{name}.sql{}", self.prefix, if self.gzip { ".gz" } else { "" }));
        let new = !path.exists();
        let file = std::fs::OpenOptions::new().create(true).write(true).append(self.append).truncate(!self.append).open(&path)?;
        if new {
            self.created.push(path);
        }
        self.current = Some(FileOut::new(file, self.gzip));
        Ok(())
    }
}

/// A zip archive with one entry, or one entry per object.
struct Zip {
    zip: zip::ZipWriter<File>,
    per_object: bool,
    prefix: String,
    used: BTreeSet<String>,
}

impl Zip {
    fn start(&mut self, name: &str) -> Result<()> {
        let options = zip::write::SimpleFileOptions::default().large_file(true);
        self.zip.start_file(format!("{name}.sql"), options).map_err(zip_error)
    }
}

fn zip_error(e: zip::result::ZipError) -> Error {
    Error::invalid(format!("Zip file: {e}"))
}

impl Write for Zip {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.zip.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl DumpOut for Zip {
    fn split(&self) -> bool {
        self.per_object
    }
    fn next_file(&mut self, name: &str) -> Result<()> {
        let name = unique(&mut self.used, name);
        let name = format!("{}{name}", self.prefix);
        self.start(&name)
    }
}

/// Dump to a file (or, with [`DumpOptions::file_per_object`], into a folder
/// named after it). [`DumpStats::path`] tells what was written.
pub async fn dump_to_file(
    session: &Session,
    opts: &DumpOptions,
    path: &Path,
    progress: &mut (dyn FnMut(DumpProgress) + Send),
    cancel: &CancelToken,
) -> Result<DumpStats> {
    write_dump_file(Source::MySql(session), opts, path, progress, cancel).await
}

/// [`dump_to_file`] for a connection of any engine.
pub async fn dump_session_to_file(
    session: &AnySession,
    opts: &DumpOptions,
    path: &Path,
    progress: &mut (dyn FnMut(DumpProgress) + Send),
    cancel: &CancelToken,
) -> Result<DumpStats> {
    write_dump_file(Source::of(session), opts, path, progress, cancel).await
}

async fn write_dump_file(
    session: Source<'_>,
    opts: &DumpOptions,
    path: &Path,
    progress: &mut (dyn FnMut(DumpProgress) + Send),
    cancel: &CancelToken,
) -> Result<DumpStats> {
    opts.validate()?;
    let stamp = chrono::Local::now().format("%Y%m%d_%H%M%S").to_string();
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new(".")).to_path_buf();
    let file_name = path.file_name().map(|n| n.to_string_lossy().into_owned()).ok_or_else(|| Error::invalid("Choose an output file"))?;

    if opts.file_per_object && !opts.zip {
        let stem = file_stem(path);
        let dir = parent.join(if opts.timestamp { format!("{stem}_{stamp}") } else { stem });
        let new_dir = !dir.exists();
        std::fs::create_dir_all(&dir)?;
        let prefix = if opts.timestamp { format!("{stamp}_") } else { String::new() };
        let mut out = Folder {
            dir: dir.clone(),
            prefix,
            gzip: opts.gzip,
            append: opts.append,
            current: None,
            used: BTreeSet::new(),
            created: Vec::new(),
        };
        let mut result = dump_into(session, opts, &mut out, progress, cancel).await;
        if let (Ok(_), Err(e)) = (&result, out.close()) {
            result = Err(e.into());
        }
        if result.is_err() {
            drop(out.current.take());
            for f in &out.created {
                let _ = std::fs::remove_file(f);
            }
            if new_dir {
                let _ = std::fs::remove_dir(&dir);
            }
        }
        return result.map(|mut s| {
            s.path = dir;
            s
        });
    }

    let target = if opts.timestamp { parent.join(format!("{stamp}_{file_name}")) } else { path.to_path_buf() };
    if opts.append && target.exists() {
        let file = std::fs::OpenOptions::new().append(true).open(&target)?;
        let before = file.metadata()?.len();
        let undo = file.try_clone()?;
        let mut out = FileOut::new(file, opts.gzip);
        let mut result = dump_into(session, opts, &mut Stream(&mut SendWrite(&mut out)), progress, cancel).await;
        if let (Ok(_), Err(e)) = (&result, out.finish()) {
            result = Err(e.into());
        }
        if result.is_err() {
            let _ = undo.set_len(before);
        }
        return result.map(|mut s| {
            s.path = target;
            s
        });
    }

    // Write next to the target and rename, so that a failed run does not
    // destroy the previous backup.
    let part = PathBuf::from(format!("{}.part", target.display()));
    let result = async {
        let file = File::create(&part)?;
        let stats = if opts.zip {
            let mut out =
                Zip { zip: zip::ZipWriter::new(file), per_object: opts.file_per_object, prefix: String::new(), used: BTreeSet::new() };
            if opts.file_per_object && opts.timestamp {
                out.prefix = format!("{stamp}_");
            }
            if !opts.file_per_object {
                out.start(&file_stem(&target))?;
            }
            let stats = dump_into(session, opts, &mut out, progress, cancel).await?;
            out.zip.finish().map_err(zip_error)?.flush()?;
            stats
        } else {
            let mut out = FileOut::new(file, opts.gzip);
            let stats = dump_into(session, opts, &mut Stream(&mut SendWrite(&mut out)), progress, cancel).await?;
            out.finish()?;
            stats
        };
        std::fs::rename(&part, &target)?;
        Ok::<_, Error>(stats)
    }
    .await;
    if result.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    result.map(|mut s| {
        s.path = target;
        s
    })
}

struct SendWrite<'a>(&'a mut FileOut);

impl Write for SendWrite<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.writer().write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.0.writer().flush()
    }
}

/// Open a `.sql`, gzip or zip file for [`restore`]. The format is detected
/// from the file's first bytes, not its name. The `.sql` entries of a zip
/// file are read one after another.
pub fn open_backup_reader(path: &Path) -> Result<Box<dyn BufRead + Send>> {
    let mut f = File::open(path)?;
    let mut magic = [0u8; 4];
    let n = f.read(&mut magic)?;
    f.seek(SeekFrom::Start(0))?;
    if n >= 2 && magic[..2] == [0x1f, 0x8b] {
        Ok(Box::new(BufReader::new(flate2::read::MultiGzDecoder::new(f))))
    } else if n == 4 && magic == *b"PK\x03\x04" {
        let mut archive = zip::ZipArchive::new(f).map_err(zip_error)?;
        let mut entries = Vec::new();
        for i in 0..archive.len() {
            let e = archive.by_index(i).map_err(zip_error)?;
            if !e.name().map_err(zip_error)?.to_ascii_lowercase().ends_with(".sql") {
                continue;
            }
            let stored = e.compression() == zip::CompressionMethod::Stored;
            let start = e.data_start().ok_or_else(|| Error::invalid("Zip file: unreadable entry"))?;
            entries.push((start, e.compressed_size(), stored));
        }
        if entries.is_empty() {
            return Err(Error::invalid("The zip file holds no .sql file"));
        }
        let mut all: Box<dyn Read + Send> = Box::new(std::io::empty());
        for (start, size, stored) in entries {
            let mut f = File::open(path)?;
            f.seek(SeekFrom::Start(start))?;
            let part = f.take(size);
            let part: Box<dyn Read + Send> = if stored { Box::new(part) } else { Box::new(flate2::read::DeflateDecoder::new(part)) };
            all = Box::new(all.chain(part).chain(&b"\n"[..]));
        }
        Ok(Box::new(BufReader::new(all)))
    } else {
        Ok(Box::new(BufReader::new(f)))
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
    /// Append every failing statement and its error to this file.
    pub error_log: Option<PathBuf>,
    /// Oracle: `target_database` is a schema's exact name, not one to be read
    /// as an unquoted name.
    #[serde(default)]
    pub exact_schema: bool,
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
    /// SQLite: the script's transaction was undone, so nothing changed.
    pub rolled_back: bool,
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
    // mysqldump puts `DROP DATABASE` inside `/*!40000 ... */`.
    let mut code = strip_leading_comments(sql);
    while let Some(rest) = code.strip_prefix("/*!") {
        let rest = rest.trim_start_matches(|c: char| c.is_ascii_digit()).trim_start();
        code = strip_leading_comments(rest.strip_prefix("*/").unwrap_or(rest));
    }
    let kws = leading_keywords(code, 2);
    match kws.first().map(String::as_str) {
        Some("USE") => true,
        Some("CREATE" | "DROP") => matches!(kws.get(1).map(String::as_str), Some("DATABASE" | "SCHEMA")),
        _ => false,
    }
}

fn log_failure(path: &Path, index: u64, sql: &str, error: &Error) -> Result<()> {
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
    let time = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
    writeln!(f, "-- {time}  statement {index}\n-- {}\n{sql};\n", comment_text(&error.to_string()))?;
    Ok(())
}

/// Record a failed statement. `false` when the restore has to stop.
fn fail_statement(stats: &mut RestoreStats, opts: &RestoreOptions, sql: &str, error: &Error) -> Result<bool> {
    stats.error_count += 1;
    if let Some(path) = &opts.error_log {
        log_failure(path, stats.statements, sql, error)?;
    }
    if stats.failed.len() < 100 {
        stats.failed.push(FailedStatement { index: stats.statements, sql: truncate_sql(sql), error: error.to_string() });
    }
    stats.aborted = !opts.continue_on_error;
    Ok(!stats.aborted)
}

/// [`restore`] for a connection of any engine. The target database is a schema
/// on PostgreSQL; SQLite has none.
pub async fn restore_session(
    session: &AnySession,
    reader: impl BufRead + Send,
    opts: RestoreOptions,
    progress: &mut (dyn FnMut(RestoreProgress) + Send),
    cancel: &CancelToken,
) -> Result<RestoreStats> {
    match session.as_mysql() {
        Some(my) => restore(my, reader, opts, progress, cancel).await,
        None => Box::pin(restore::restore(session, reader, opts, progress, cancel)).await,
    }
}

/// [`restore_file`] for a connection of any engine.
pub async fn restore_session_file(
    session: &AnySession,
    path: &Path,
    mut opts: RestoreOptions,
    progress: &mut (dyn FnMut(RestoreProgress) + Send),
    cancel: &CancelToken,
) -> Result<RestoreStats> {
    if opts.total_bytes.is_none() {
        opts.total_bytes = std::fs::metadata(path).ok().map(|m| m.len());
    }
    let reader = open_backup_reader(path)?;
    restore_session(session, reader, opts, progress, cancel).await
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
    // Dumps write backslashes as escapes; a file that wants them taken as they
    // are says so itself.
    conn.query_drop(crate::sql::BACKSLASH_ESCAPES_ON).await?;
    let mut stats = RestoreStats::default();
    if let Some(db) = &opts.target_database {
        conn.query_drop(format!("CREATE DATABASE IF NOT EXISTS {}", quote_ident(db))).await?;
        conn.query_drop(format!("USE {}", quote_ident(db))).await?;
    }
    let mut splitter = StreamSplitter::new();
    let mode: Option<String> = conn.query_first("SELECT @@sql_mode").await?;
    splitter.set_sql_mode(&mode.unwrap_or_default());
    let mut line = Vec::new();
    let mut ended = false;
    while !ended && !stats.aborted {
        line.clear();
        let n = read_line_capped(&mut reader, &mut line, MAX_STATEMENT_BYTES)?;
        let statements = if n == 0 {
            ended = true;
            splitter.finish().into_iter().collect::<Vec<_>>()
        } else {
            stats.bytes_read += n as u64;
            let text = match std::str::from_utf8(&line) {
                Ok(s) => std::borrow::Cow::Borrowed(s),
                Err(_) => String::from_utf8_lossy(&line),
            };
            let done = splitter.push_line(&text);
            check_statement_size(splitter.buffered(), MAX_STATEMENT_BYTES)?;
            done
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
                    if !fail_statement(&mut stats, &opts, &sql, &err)? {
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
    session.as_mysql().ok_or_else(|| crate::engine::unsupported(session.kind(), "SQL dump backup and restore"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_definers() {
        assert_eq!(strip_definer("CREATE DEFINER=`root`@`%` PROCEDURE `p`() BEGIN END"), "CREATE PROCEDURE `p`() BEGIN END");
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
        assert_eq!(strip_db_qualifier("select `d`.`t`.`a` AS `a` from `d`.`t`", "d"), "select `t`.`a` AS `a` from `t`");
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
    fn drop_database_is_off_and_guarded() {
        let o = DumpOptions::for_database("shop");
        assert!(!o.drop_database && o.add_drop && o.create_database && o.use_database);
        assert!(o.validate().is_ok());
        let drop = DumpOptions { drop_database: true, ..o };
        assert!(drop.validate().is_ok());
        for bad in [
            DumpOptions { tables: Some(vec!["a".into()]), ..drop.clone() },
            DumpOptions { views: false, ..drop.clone() },
            DumpOptions { use_database: false, ..drop.clone() },
            DumpOptions { databases: vec!["mysql".into()], ..drop.clone() },
        ] {
            assert!(bad.validate().is_err(), "{bad:?}");
        }
        // Options saved by an older version load with the safe default.
        let old: DumpOptions = serde_json::from_str(r#"{"databases":["x"],"add_drop":true,"create_database":true}"#).unwrap();
        assert!(!old.drop_database && old.use_database);
    }

    #[test]
    fn maps_unknown_collations() {
        let known: BTreeSet<String> = ["utf8mb4_unicode_520_ci", "utf8mb4_bin", "latin1_swedish_ci"].map(String::from).into();
        let (sql, replaced) = map_collations(
            "`a` varchar(5) COLLATE utf8mb4_0900_ai_ci COMMENT 'collate nothing', `b` text COLLATE utf8mb4_0900_as_cs) COLLATE=latin1_swedish_ci",
            &known,
        );
        assert_eq!(
            sql,
            "`a` varchar(5) COLLATE utf8mb4_unicode_520_ci COMMENT 'collate nothing', `b` text COLLATE utf8mb4_bin) COLLATE=latin1_swedish_ci"
        );
        assert_eq!(replaced, ["utf8mb4_0900_ai_ci", "utf8mb4_0900_as_cs"]);
    }

    #[test]
    fn reads_zip_entries_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.zip");
        let mut z =
            Zip { zip: zip::ZipWriter::new(File::create(&path).unwrap()), per_object: true, prefix: String::new(), used: BTreeSet::new() };
        z.next_file("tbl_a").unwrap();
        z.write_all(b"SELECT 1;").unwrap();
        z.next_file("tbl_A").unwrap();
        z.write_all(b"SELECT 2;").unwrap();
        z.zip.finish().unwrap();
        let mut text = String::new();
        open_backup_reader(&path).unwrap().read_to_string(&mut text).unwrap();
        assert_eq!(text, "SELECT 1;\nSELECT 2;\n");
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
