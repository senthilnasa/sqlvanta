//! SQLite driver (`rusqlite`, bundled SQLite).
//!
//! Contract: see `engine/mod.rs`.
//!
//! * `profile.host` is the database file path (or `:memory:`). The file is
//!   created on connect when it does not exist but its directory does.
//! * rusqlite is blocking, so every call runs on `spawn_blocking`. A session
//!   owns **one** connection behind a mutex; every [`LiteConn`] handed out by
//!   [`LiteSession::conn`] / `dedicated` shares it. That means query tabs
//!   share one transaction state, and a long running statement delays other
//!   calls until it finishes or is cancelled ([`LiteSession::cancel`] uses
//!   SQLite's interrupt handle, which does not need the lock).
//! * "database" = a schema from `PRAGMA database_list` (`main`, `temp`,
//!   attached databases).
//! * Not supported: procedures, functions, events, process list, killing
//!   connections, JSON execution plans, users.
//! * `check_constraints` are parsed from the `CREATE TABLE` text on a best
//!   effort basis (SQLite has no catalogue for them). Foreign keys have no
//!   stored names in SQLite; the names reported are derived
//!   (`fk_<table>_<columns>`).
//! * Altering tables: `ADD/RENAME/DROP COLUMN`, `CREATE/DROP INDEX` and
//!   `RENAME TO` are used when SQLite supports them; everything else (type,
//!   nullability, default, primary key, foreign key, check changes, column
//!   reordering) uses the documented 12 step table rebuild. Run the
//!   statements of a rebuild with [`LiteConn::apply_ddl`], which rolls back
//!   and restores `foreign_keys` if a step fails.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
use std::time::{Duration, Instant};

use rusqlite::types::{Value as SqlValue, ValueRef};
use rusqlite::{Connection, OpenFlags, OptionalExtension};

use super::Dialect;
use crate::db::data::{ApplyReport, BrowseRequest, FilterOp, Page, RowChange};
use crate::db::ddl::{CheckDef, ColumnDef, DefaultValue, ForeignKeyDef, IndexDef, IndexKind, IndexPart, TableDesign, FK_ACTIONS};
use crate::db::meta::{
    CheckInfo, ColumnInfo, DatabaseInfo, DbObjects, ForeignKeyInfo, IndexColumn, IndexInfo, ObjectKind, TableInfo, TriggerInfo,
};
use crate::db::{CancelToken, Cell, ColumnMeta, ExecOptions, Flavor, ResultSet, ServerInfo, StatementOutcome, TestReport};
use crate::profile::{ConnectionProfile, EngineKind};
use crate::sql::classify::{is_read_only, leading_keywords};
use crate::sql::ident::{validate_data_type, validate_ident};
use crate::sql::splitter::Statement;
use crate::sql::text::name_tokens;
use crate::{Error, Result};

impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        match e {
            rusqlite::Error::SqliteFailure(f, msg) => Error::Server {
                code: (f.extended_code.get() & 0xFFFF) as u16,
                state: format!("{:?}", f.code),
                message: msg.unwrap_or_else(|| f.to_string()),
            },
            other => Error::Driver(other.to_string()),
        }
    }
}

/// SQLite's `SQLITE_INTERRUPT` primary result code.
const SQLITE_INTERRUPT: u16 = 9;

fn join_err(e: tokio::task::JoinError) -> Error {
    Error::Driver(format!("database worker failed: {e}"))
}

fn unsupported(what: &str) -> Error {
    super::unsupported(EngineKind::Sqlite, what)
}

type Shared = Arc<Mutex<Connection>>;

fn lock(db: &Shared) -> MutexGuard<'_, Connection> {
    db.lock().unwrap_or_else(|p| p.into_inner())
}

/// Run `f` on the blocking pool with the connection locked.
async fn blocking<T, F>(db: &Shared, f: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce(&mut Connection) -> Result<T> + Send + 'static,
{
    let db = db.clone();
    tokio::task::spawn_blocking(move || {
        let mut g = lock(&db);
        f(&mut g)
    })
    .await
    .map_err(join_err)?
}

fn q(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn qt(db: &str, table: &str) -> String {
    format!("{}.{}", q(db), q(table))
}

fn literal(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

// ---------------------------------------------------------------------------
// Connecting
// ---------------------------------------------------------------------------

fn dir_exists_for(path: &Path) -> bool {
    match path.parent() {
        None => true,
        Some(p) if p.as_os_str().is_empty() => true,
        Some(p) => p.is_dir(),
    }
}

fn open_connection(profile: &ConnectionProfile) -> Result<Connection> {
    let path = profile.host.trim();
    let target = if path.is_empty() { "(no file)" } else { path };
    let fail = |reason: String| Error::Connect { target: target.to_string(), reason };
    if path.is_empty() {
        return Err(fail("no database file path given".into()));
    }
    let conn = if path == ":memory:" {
        Connection::open_in_memory().map_err(|e| fail(e.to_string()))?
    } else {
        let p = Path::new(path);
        let flags = if profile.read_only {
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX
        } else if p.exists() {
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX
        } else if dir_exists_for(p) {
            // Creates the file.
            OpenFlags::default()
        } else {
            return Err(fail("the directory of the database file does not exist".into()));
        };
        Connection::open_with_flags(p, flags).map_err(|e| fail(e.to_string()))?
    };
    conn.busy_timeout(Duration::from_secs(5)).map_err(|e| fail(e.to_string()))?;
    conn.pragma_update(None, "foreign_keys", true).map_err(|e| fail(e.to_string()))?;
    Ok(conn)
}

fn server_info(conn: &Connection) -> Result<ServerInfo> {
    let version: String = conn.query_row("SELECT sqlite_version()", [], |r| r.get(0))?;
    let (_, major, minor, patch) = ServerInfo::parse_version(&version);
    Ok(ServerInfo { version, flavor: Flavor::Sqlite, major, minor, patch, tls: false, current_user: String::new() })
}

/// An open SQLite database.
pub struct LiteSession {
    pub profile: ConnectionProfile,
    pub info: ServerInfo,
    db: Shared,
    interrupt: rusqlite::InterruptHandle,
}

impl LiteSession {
    pub async fn test(profile: &ConnectionProfile) -> Result<TestReport> {
        let profile = profile.clone();
        tokio::task::spawn_blocking(move || {
            let started = Instant::now();
            let path = profile.host.trim().to_string();
            // A file that does not exist yet is fine (connect creates it),
            // but testing must not create it.
            let conn = if path != ":memory:" && !path.is_empty() && !Path::new(&path).exists() {
                if !dir_exists_for(Path::new(&path)) {
                    return Err(Error::Connect { target: path, reason: "the directory of the database file does not exist".into() });
                }
                Connection::open_in_memory()?
            } else {
                open_connection(&profile)?
            };
            let connect_time = started.elapsed();
            let ping = Instant::now();
            let info = server_info(&conn)?;
            Ok(TestReport { info, connect_time, ping_time: ping.elapsed() })
        })
        .await
        .map_err(join_err)?
    }

    pub async fn connect(profile: ConnectionProfile) -> Result<Self> {
        let p = profile.clone();
        let (conn, info) = tokio::task::spawn_blocking(move || -> Result<(Connection, ServerInfo)> {
            let conn = open_connection(&p)?;
            if !p.init_sql.trim().is_empty() {
                conn.execute_batch(&p.init_sql)?;
            }
            let info = server_info(&conn)?;
            Ok((conn, info))
        })
        .await
        .map_err(join_err)??;
        let interrupt = conn.get_interrupt_handle();
        Ok(LiteSession { profile, info, db: Arc::new(Mutex::new(conn)), interrupt })
    }

    /// A handle to the session's connection (all handles share it).
    pub async fn conn(&self) -> Result<LiteConn> {
        let version = (self.info.major, self.info.minor, self.info.patch);
        Ok(LiteConn { db: self.db.clone(), current: "main".into(), version, timeout: None })
    }

    /// A connection of its own on the same file, so that a dump or restore has
    /// its own transaction and does not block the query tabs.
    pub(crate) async fn separate(&self) -> Result<Connection> {
        if self.profile.host.trim() == ":memory:" {
            return Err(Error::invalid("An in-memory database cannot be dumped or restored"));
        }
        let profile = self.profile.clone();
        tokio::task::spawn_blocking(move || open_connection(&profile)).await.map_err(join_err)?
    }

    /// Interrupt the running statement. `id` is ignored: there is one
    /// connection per session.
    pub async fn cancel(&self, id: u64) -> Result<()> {
        let _ = id;
        self.interrupt.interrupt();
        Ok(())
    }

    pub async fn disconnect(self) {
        drop(self);
    }

    /// Copy the `main` database to `path` with SQLite's online backup API.
    /// The destination file is created or **overwritten**. Safe while other
    /// statements are running.
    pub async fn backup_to(&self, path: &Path) -> Result<()> {
        let dst = path.to_path_buf();
        blocking(&self.db, move |c| {
            if let Some(src) = c.path() {
                if let (Ok(a), Ok(b)) = (Path::new(src).canonicalize(), dst.canonicalize()) {
                    if a == b {
                        return Err(Error::invalid("The backup target is the database itself"));
                    }
                }
            }
            c.backup("main", &dst, None::<fn(rusqlite::backup::Progress)>)?;
            Ok(())
        })
        .await
    }

    /// Replace the content of the `main` database with the backup file at
    /// `path` (online restore). Everything currently in the database is lost.
    pub async fn restore_from(&self, path: &Path) -> Result<()> {
        let src = path.to_path_buf();
        if !src.is_file() {
            return Err(Error::invalid(format!("Backup file '{}' does not exist", src.display())));
        }
        blocking(&self.db, move |c| {
            c.restore("main", &src, None::<fn(rusqlite::backup::Progress)>)?;
            Ok(())
        })
        .await
    }
}

/// A handle to the session's shared connection.
pub struct LiteConn {
    db: Shared,
    current: String,
    version: (u16, u16, u16),
    /// How long a statement of a script may run.
    timeout: Option<Duration>,
}

/// Run `f`, interrupting the connection when it takes longer than `limit`.
/// Returns whether that happened. Call it with the connection locked: the
/// watching thread has ended when it returns, so it cannot stop a later
/// statement.
fn within<T>(c: &Connection, limit: Option<Duration>, f: impl FnOnce() -> Result<T>) -> (Result<T>, bool) {
    let Some(limit) = limit else { return (f(), false) };
    let interrupt = c.get_interrupt_handle();
    let (done, finished) = std::sync::mpsc::channel::<()>();
    std::thread::scope(|scope| {
        let watcher = scope.spawn(move || {
            let mut wait = limit;
            let mut fired = false;
            // Repeated: an interrupt between two steps is lost.
            while finished.recv_timeout(wait) == Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
                interrupt.interrupt();
                fired = true;
                wait = Duration::from_millis(50);
            }
            fired
        });
        let result = f();
        drop(done);
        let fired = watcher.join().unwrap_or(false);
        (result, fired)
    })
}

/// What to say about a statement stopped by its time limit.
fn timed_out(limit: Duration, rolled_back: bool) -> Error {
    let note = if rolled_back { " The open transaction was rolled back." } else { "" };
    Error::invalid(format!("The statement timed out after {} s and was stopped.{note}", limit.as_secs()))
}

// ---------------------------------------------------------------------------
// Small SQL tokenizer (for parsing the stored CREATE statements)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tk {
    Word,
    Ident,
    Str,
    Sym,
}

#[derive(Debug, Clone)]
struct Token {
    kind: Tk,
    /// Unquoted text for identifiers and strings.
    text: String,
    start: usize,
    end: usize,
}

fn tokenize(s: &str) -> Vec<Token> {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if c == b'-' && b.get(i + 1) == Some(&b'-') {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if c == b'/' && b.get(i + 1) == Some(&b'*') {
            i += 2;
            while i < b.len() && !(b[i] == b'*' && b.get(i + 1) == Some(&b'/')) {
                i += 1;
            }
            i = (i + 2).min(b.len());
            continue;
        }
        let start = i;
        if matches!(c, b'"' | b'`' | b'\'' | b'[') {
            let close = if c == b'[' { b']' } else { c };
            i += 1;
            let mut text = Vec::new();
            while i < b.len() {
                if b[i] == close {
                    if close != b']' && b.get(i + 1) == Some(&close) {
                        text.push(close);
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                text.push(b[i]);
                i += 1;
            }
            out.push(Token {
                kind: if c == b'\'' { Tk::Str } else { Tk::Ident },
                text: String::from_utf8_lossy(&text).into_owned(),
                start,
                end: i,
            });
        } else if c.is_ascii_alphanumeric() || c == b'_' || c == b'$' || c >= 0x80 {
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] == b'$' || b[i] >= 0x80) {
                i += 1;
            }
            out.push(Token { kind: Tk::Word, text: s[start..i].to_string(), start, end: i });
        } else {
            i += 1;
            out.push(Token { kind: Tk::Sym, text: (c as char).to_string(), start, end: i });
        }
    }
    out
}

fn is_word(t: &Token, w: &str) -> bool {
    t.kind == Tk::Word && t.text.eq_ignore_ascii_case(w)
}

fn is_sym(t: &Token, c: char) -> bool {
    t.kind == Tk::Sym && t.text.starts_with(c)
}

fn match_paren(tokens: &[Token], open: usize) -> Option<usize> {
    let mut depth = 0i32;
    for (i, t) in tokens.iter().enumerate().skip(open) {
        if is_sym(t, '(') {
            depth += 1;
        } else if is_sym(t, ')') {
            depth -= 1;
            if depth == 0 {
                return Some(i);
            }
        }
    }
    None
}

/// The column and constraint definitions of a `CREATE TABLE` statement and
/// the options after the closing parenthesis.
pub(crate) fn table_parts(sql: &str) -> Option<(Vec<String>, String)> {
    let p = parse_table(sql)?;
    let text = |a: usize, b: usize| sql[a..b].trim().to_string();
    let defs = p.defs.iter().filter(|d| !d.is_empty()).map(|d| text(p.tokens[d.start].start, p.tokens[d.end - 1].end)).collect();
    let after = p.tokens.get(p.after.saturating_sub(1)).map_or(sql.len(), |t| t.end);
    Some((defs, text(after, sql.len())))
}

struct ParsedTable {
    tokens: Vec<Token>,
    /// Token ranges of the comma separated definitions inside the
    /// parentheses.
    defs: Vec<std::ops::Range<usize>>,
    /// Token index just after the closing parenthesis.
    after: usize,
}

fn parse_table(sql: &str) -> Option<ParsedTable> {
    let tokens = tokenize(sql);
    let open = tokens.iter().position(|t| is_sym(t, '('))?;
    let close = match_paren(&tokens, open)?;
    let mut defs = Vec::new();
    let mut depth = 0i32;
    let mut s = open + 1;
    for (i, tok) in tokens.iter().enumerate().take(close).skip(open + 1) {
        if is_sym(tok, '(') {
            depth += 1;
        } else if is_sym(tok, ')') {
            depth -= 1;
        } else if depth == 0 && is_sym(tok, ',') {
            defs.push(s..i);
            s = i + 1;
        }
    }
    if s < close {
        defs.push(s..close);
    }
    Some(ParsedTable { tokens, defs, after: close + 1 })
}

/// `(without_rowid, strict)`
fn table_options_of(sql: &str) -> (bool, bool) {
    let Some(p) = parse_table(sql) else { return (false, false) };
    let rest = &p.tokens[p.after.min(p.tokens.len())..];
    let strict = rest.iter().any(|t| is_word(t, "STRICT"));
    let without = rest.windows(2).any(|w| is_word(&w[0], "WITHOUT") && is_word(&w[1], "ROWID"));
    (without, strict)
}

fn parse_checks(sql: &str) -> Vec<CheckInfo> {
    let Some(p) = parse_table(sql) else { return Vec::new() };
    let mut out = Vec::new();
    let mut n = 0;
    for def in &p.defs {
        let mut i = def.start;
        while i < def.end {
            let t = &p.tokens[i];
            if is_word(t, "CHECK") && i + 1 < def.end && is_sym(&p.tokens[i + 1], '(') {
                if let Some(close) = match_paren(&p.tokens, i + 1) {
                    let clause = sql[p.tokens[i + 1].end..p.tokens[close].start].trim().to_string();
                    let name = if i >= def.start + 2 && is_word(&p.tokens[i - 2], "CONSTRAINT") {
                        p.tokens[i - 1].text.clone()
                    } else {
                        n += 1;
                        format!("check_{n}")
                    };
                    out.push(CheckInfo { name, clause });
                    i = close + 1;
                    continue;
                }
            }
            i += 1;
        }
    }
    out
}

/// Generation expression and whether it is STORED, for a generated column.
fn parse_generated(sql: &str, column: &str) -> Option<(String, bool)> {
    let p = parse_table(sql)?;
    for def in &p.defs {
        let first = &p.tokens[def.start];
        if first.kind == Tk::Sym || !first.text.eq_ignore_ascii_case(column) {
            continue;
        }
        let mut i = def.start + 1;
        while i + 1 < def.end {
            if is_word(&p.tokens[i], "AS") && is_sym(&p.tokens[i + 1], '(') {
                let close = match_paren(&p.tokens, i + 1)?;
                let expr = sql[p.tokens[i + 1].end..p.tokens[close].start].trim().to_string();
                let stored = p.tokens.get(close + 1).map(|t| is_word(t, "STORED")).unwrap_or(false);
                return Some((expr, stored));
            }
            i += 1;
        }
    }
    None
}

/// `(timing, event)` of a `CREATE TRIGGER` statement.
fn parse_trigger(sql: &str) -> (String, String) {
    let tokens = tokenize(sql);
    let Some(mut i) = tokens.iter().position(|t| is_word(t, "TRIGGER")) else {
        return Default::default();
    };
    i += 1;
    if tokens.get(i).map(|t| is_word(t, "IF")).unwrap_or(false) {
        i += 3; // IF NOT EXISTS
    }
    i += 1; // name
    if tokens.get(i).map(|t| is_sym(t, '.')).unwrap_or(false) {
        i += 2;
    }
    let mut timing = String::new();
    if let Some(t) = tokens.get(i) {
        if is_word(t, "INSTEAD") {
            timing = "INSTEAD OF".into();
            i += 2;
        } else if is_word(t, "BEFORE") || is_word(t, "AFTER") {
            timing = t.text.to_ascii_uppercase();
            i += 1;
        }
    }
    let event = tokens.get(i).filter(|t| t.kind == Tk::Word).map(|t| t.text.to_ascii_uppercase()).unwrap_or_default();
    (timing, event)
}

// ---------------------------------------------------------------------------
// Metadata
// ---------------------------------------------------------------------------

fn schema_names(c: &Connection) -> Result<Vec<String>> {
    let mut st = c.prepare("PRAGMA database_list")?;
    let rows = st.query_map([], |r| r.get::<_, String>(1))?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

/// Validate `db` against `PRAGMA database_list`; returns the canonical name.
fn check_schema(c: &Connection, db: &str) -> Result<String> {
    schema_names(c)?.into_iter().find(|n| n.eq_ignore_ascii_case(db)).ok_or_else(|| Error::invalid(format!("Unknown database '{db}'")))
}

fn master(db: &str) -> String {
    format!("{}.sqlite_master", q(db))
}

struct RawCol {
    name: String,
    ty: String,
    notnull: bool,
    dflt: Option<String>,
    pk: i64,
    hidden: i64,
}

fn raw_columns(c: &Connection, db: &str, table: &str) -> Result<Vec<RawCol>> {
    let mut st = c.prepare("SELECT name, type, \"notnull\", dflt_value, pk, hidden FROM pragma_table_xinfo(?1, ?2)")?;
    let rows = st.query_map(rusqlite::params![table, db], |r| {
        Ok(RawCol {
            name: r.get(0)?,
            ty: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
            notnull: r.get::<_, i64>(2)? != 0,
            dflt: r.get(3)?,
            pk: r.get(4)?,
            hidden: r.get(5)?,
        })
    })?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

fn create_sql(c: &Connection, db: &str, table: &str) -> Result<Option<String>> {
    let sql = format!("SELECT sql FROM {} WHERE type IN ('table','view') AND name = ?1 COLLATE NOCASE", master(db));
    let v: Option<Option<String>> = c.query_row(&sql, [table], |r| r.get(0)).optional()?;
    Ok(v.flatten())
}

fn is_rowid_alias(raw: &[RawCol], col: &RawCol, without_rowid: bool) -> bool {
    !without_rowid && col.pk == 1 && col.ty.eq_ignore_ascii_case("integer") && raw.iter().filter(|r| r.pk > 0).count() == 1
}

fn columns_impl(c: &Connection, db: &str, table: &str) -> Result<Vec<ColumnInfo>> {
    let db = check_schema(c, db)?;
    let raw = raw_columns(c, &db, table)?;
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    let sql = create_sql(c, &db, table)?.unwrap_or_default();
    let is_view = sql.trim_start().to_ascii_uppercase().starts_with("CREATE VIEW")
        || sql.trim_start().to_ascii_uppercase().starts_with("CREATE TEMP VIEW");
    let (without_rowid, _) = if is_view { (false, false) } else { table_options_of(&sql) };
    let mut out = Vec::new();
    for (i, r) in raw.iter().enumerate() {
        if r.hidden == 1 {
            continue;
        }
        let alias = is_rowid_alias(&raw, r, without_rowid);
        let generated = matches!(r.hidden, 2 | 3);
        let mut extra = String::new();
        let mut generation_expression = String::new();
        if alias {
            extra = "auto_increment".into();
        }
        if generated {
            extra = if r.hidden == 3 { "STORED GENERATED" } else { "VIRTUAL GENERATED" }.into();
            if let Some((e, _)) = parse_generated(&sql, &r.name) {
                generation_expression = e;
            }
        }
        out.push(ColumnInfo {
            name: r.name.clone(),
            column_type: r.ty.trim().to_string(),
            data_type: r.ty.split('(').next().unwrap_or("").trim().to_ascii_lowercase(),
            nullable: !r.notnull && !(r.pk > 0 && (alias || without_rowid)),
            default: r.dflt.clone(),
            extra,
            key: if r.pk > 0 { "PRI".into() } else { String::new() },
            comment: String::new(),
            charset: String::new(),
            collation: String::new(),
            generation_expression,
            ordinal: (i + 1) as u32,
        });
    }
    Ok(out)
}

fn object_names(c: &Connection, db: &str, kinds: &str) -> Result<Vec<String>> {
    let sql = format!("SELECT name FROM {} WHERE type IN ({kinds}) AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' ORDER BY name", master(db));
    let mut st = c.prepare(&sql)?;
    let rows = st.query_map([], |r| r.get::<_, String>(0))?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

fn list_objects_impl(c: &Connection, db: &str) -> Result<DbObjects> {
    let db = check_schema(c, db)?;
    let m = master(&db);
    // Row estimates from ANALYZE, when it has been run.
    let mut estimates: HashMap<String, u64> = HashMap::new();
    let has_stat: bool = c.query_row(&format!("SELECT count(*) FROM {m} WHERE name = 'sqlite_stat1'"), [], |r| r.get::<_, i64>(0))? > 0;
    if has_stat {
        let mut st = c.prepare(&format!("SELECT tbl, stat FROM {}.sqlite_stat1", q(&db)))?;
        let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        for row in rows {
            let (tbl, stat) = row?;
            let n = stat.split_whitespace().next().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
            let e = estimates.entry(tbl).or_insert(0);
            *e = (*e).max(n);
        }
    }
    let mut out = DbObjects::default();
    let mut st = c.prepare(&format!(
        "SELECT type, name, tbl_name, COALESCE(sql, '') FROM {m} \
         WHERE type IN ('table','view','trigger') AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' ORDER BY name"
    ))?;
    let rows =
        st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?)))?;
    for row in rows {
        let (kind, name, tbl, sql) = row?;
        match kind.as_str() {
            "table" => out.tables.push(TableInfo {
                rows: estimates.get(&name).copied().unwrap_or(0),
                name,
                engine: "SQLite".into(),
                collation: "BINARY".into(),
                ..Default::default()
            }),
            "view" => out.views.push(name),
            _ => {
                let (timing, event) = parse_trigger(&sql);
                out.triggers.push(TriggerInfo { name, table: tbl, timing, event });
            }
        }
    }
    Ok(out)
}

fn indexes_impl(c: &Connection, db: &str, table: &str) -> Result<Vec<IndexInfo>> {
    let db = check_schema(c, db)?;
    let raw = raw_columns(c, &db, table)?;
    let mut out = Vec::new();
    let mut pk: Vec<&RawCol> = raw.iter().filter(|r| r.pk > 0).collect();
    pk.sort_by_key(|r| r.pk);
    if !pk.is_empty() {
        out.push(IndexInfo {
            name: "PRIMARY".into(),
            unique: true,
            index_type: "BTREE".into(),
            columns: pk.iter().map(|r| IndexColumn { name: r.name.clone(), sub_part: None, descending: false }).collect(),
            comment: String::new(),
        });
    }
    let mut st = c.prepare("SELECT name, \"unique\", origin, partial FROM pragma_index_list(?1, ?2) ORDER BY name")?;
    let lists: Vec<(String, bool, String, bool)> = st
        .query_map(rusqlite::params![table, db], |r| Ok((r.get(0)?, r.get::<_, i64>(1)? != 0, r.get(2)?, r.get::<_, i64>(3)? != 0)))?
        .collect::<std::result::Result<_, _>>()?;
    let mut cols = c.prepare("SELECT name, \"desc\" FROM pragma_index_xinfo(?1, ?2) WHERE key = 1 ORDER BY seqno")?;
    for (name, unique, origin, partial) in lists {
        if origin == "pk" {
            continue;
        }
        let columns: Vec<IndexColumn> = cols
            .query_map(rusqlite::params![name, db], |r| {
                Ok(IndexColumn {
                    name: r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                    sub_part: None,
                    descending: r.get::<_, i64>(1)? != 0,
                })
            })?
            .collect::<std::result::Result<_, _>>()?;
        out.push(IndexInfo {
            name,
            unique,
            index_type: "BTREE".into(),
            columns,
            comment: if partial { "partial".into() } else { String::new() },
        });
    }
    Ok(out)
}

fn foreign_keys_impl(c: &Connection, db: &str, table: &str) -> Result<Vec<ForeignKeyInfo>> {
    let db = check_schema(c, db)?;
    let mut st = c.prepare(
        "SELECT id, \"table\", \"from\", \"to\", on_update, on_delete FROM pragma_foreign_key_list(?1, ?2) \
         ORDER BY id, seq",
    )?;
    type Row = (i64, String, String, Option<String>, String, String);
    let rows: Vec<Row> = st
        .query_map(rusqlite::params![table, db], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?
        .collect::<std::result::Result<_, _>>()?;
    let mut out: Vec<ForeignKeyInfo> = Vec::new();
    let mut last_id = None;
    for (id, ref_table, from, to, on_update, on_delete) in rows {
        if last_id == Some(id) {
            let fk = out.last_mut().expect("group started");
            fk.columns.push(from);
            if let Some(t) = to {
                fk.ref_columns.push(t);
            }
        } else {
            last_id = Some(id);
            out.push(ForeignKeyInfo {
                name: String::new(),
                table: table.to_string(),
                columns: vec![from],
                ref_schema: db.clone(),
                ref_table,
                ref_columns: to.into_iter().collect(),
                on_update,
                on_delete,
            });
        }
    }
    for fk in &mut out {
        if fk.ref_columns.len() != fk.columns.len() {
            // `REFERENCES parent` without columns: the parent's primary key.
            let mut pk: Vec<RawCol> = raw_columns(c, &db, &fk.ref_table)?.into_iter().filter(|r| r.pk > 0).collect();
            pk.sort_by_key(|r| r.pk);
            fk.ref_columns = pk.into_iter().map(|r| r.name).collect();
        }
        fk.name = format!("fk_{}_{}", fk.table, fk.columns.join("_"));
    }
    Ok(out)
}

fn primary_key_impl(c: &Connection, db: &str, table: &str) -> Result<Vec<String>> {
    let db = check_schema(c, db)?;
    let raw = raw_columns(c, &db, table)?;
    let mut pk: Vec<&RawCol> = raw.iter().filter(|r| r.pk > 0).collect();
    if !pk.is_empty() {
        pk.sort_by_key(|r| r.pk);
        return Ok(pk.into_iter().map(|r| r.name.clone()).collect());
    }
    for ix in indexes_impl(c, &db, table)?.iter().filter(|i| i.unique && i.comment.is_empty()) {
        let all_not_null =
            ix.columns.iter().all(|ic| !ic.name.is_empty() && raw.iter().find(|r| r.name == ic.name).map(|r| r.notnull).unwrap_or(false));
        if all_not_null {
            return Ok(ix.columns.iter().map(|c| c.name.clone()).collect());
        }
    }
    Ok(Vec::new())
}

fn show_create_impl(c: &Connection, kind: ObjectKind, db: &str, name: &str) -> Result<String> {
    let ty = match kind {
        ObjectKind::Table => "table",
        ObjectKind::View => "view",
        ObjectKind::Trigger => "trigger",
        other => return Err(unsupported(&format!("{} objects", other.keyword().to_ascii_lowercase()))),
    };
    let db = check_schema(c, db)?;
    let sql = format!("SELECT sql FROM {} WHERE type = ?1 AND name = ?2", master(&db));
    let v: Option<Option<String>> = c.query_row(&sql, rusqlite::params![ty, name], |r| r.get(0)).optional()?;
    v.flatten().ok_or_else(|| Error::invalid(format!("{} '{name}' not found", kind.keyword().to_ascii_lowercase())))
}

// ---------------------------------------------------------------------------
// Values and result sets
// ---------------------------------------------------------------------------

fn cell_of(v: ValueRef<'_>) -> Cell {
    match v {
        ValueRef::Null => Cell::Null,
        ValueRef::Integer(i) => Cell::Int(i),
        ValueRef::Real(f) => Cell::Double(f),
        ValueRef::Text(t) => match std::str::from_utf8(t) {
            Ok(s) => Cell::Text(s.to_string()),
            Err(_) => Cell::Bytes(t.to_vec()),
        },
        ValueRef::Blob(b) => Cell::Bytes(b.to_vec()),
    }
}

fn cell_to_sql(c: &Cell) -> SqlValue {
    match c {
        Cell::Null => SqlValue::Null,
        Cell::Int(i) => SqlValue::Integer(*i),
        Cell::UInt(u) => match i64::try_from(*u) {
            Ok(i) => SqlValue::Integer(i),
            Err(_) => SqlValue::Text(u.to_string()),
        },
        Cell::Double(d) => SqlValue::Real(*d),
        // Text is bound as text; SQLite applies the column's affinity.
        Cell::Text(s) => SqlValue::Text(s.clone()),
        Cell::Bytes(b) => SqlValue::Blob(b.clone()),
        Cell::Expr(e) => SqlValue::Text(e.text()),
    }
}

fn value_to_string(v: SqlValue) -> String {
    match v {
        SqlValue::Null => "NULL".into(),
        SqlValue::Integer(i) => i.to_string(),
        SqlValue::Real(f) => f.to_string(),
        SqlValue::Text(s) => s,
        SqlValue::Blob(b) => format!("({} bytes)", b.len()),
    }
}

/// SQLite type affinity rules (section 3.1 of the datatype documentation).
fn numeric_affinity(decl_upper: &str) -> bool {
    if decl_upper.contains("INT") {
        return true;
    }
    let text = decl_upper.contains("CHAR") || decl_upper.contains("CLOB") || decl_upper.contains("TEXT");
    let blob = decl_upper.contains("BLOB") || decl_upper.is_empty();
    !(text || blob)
}

fn metas_of(stmt: &rusqlite::Statement<'_>) -> Vec<ColumnMeta> {
    stmt.columns()
        .zip(stmt.columns_with_metadata())
        .map(|(col, m)| {
            let up = col.decl_type().unwrap_or("").to_ascii_uppercase();
            ColumnMeta {
                name: col.name().to_string(),
                org_name: m.origin_name().unwrap_or("").to_string(),
                table: m.table_name().unwrap_or("").to_string(),
                org_table: m.table_name().unwrap_or("").to_string(),
                schema: m.database_name().unwrap_or("").to_string(),
                numeric: numeric_affinity(&up),
                binary: up.contains("BLOB"),
                type_name: up,
                primary_key: false,
                not_null: false,
                auto_increment: false,
                unsigned: false,
            }
        })
        .collect()
}

/// Fill `primary_key` / `not_null` / `auto_increment` from the catalogue.
fn fill_flags(c: &Connection, metas: &mut [ColumnMeta]) {
    let mut cache: HashMap<(String, String), Vec<RawCol>> = HashMap::new();
    for m in metas.iter_mut() {
        if m.org_table.is_empty() || m.org_name.is_empty() {
            continue;
        }
        let key = (m.schema.clone(), m.org_table.clone());
        let raw = cache.entry(key).or_insert_with(|| raw_columns(c, &m.schema, &m.org_table).unwrap_or_default());
        if let Some(r) = raw.iter().find(|r| r.name.eq_ignore_ascii_case(&m.org_name)) {
            m.primary_key = r.pk > 0;
            m.not_null = r.notnull || is_rowid_alias(raw, r, false);
            m.auto_increment = is_rowid_alias(raw, r, false);
        }
    }
}

/// Whether `sql` may read a view; true when that cannot be ruled out.
fn reads_view(c: &Connection, sql: &str) -> bool {
    let views = || -> rusqlite::Result<Vec<String>> {
        let mut stmt = c.prepare("SELECT name FROM pragma_table_list WHERE type = 'view'")?;
        let names = stmt.query_map([], |r| r.get(0))?;
        names.collect()
    };
    let (Some(tokens), Ok(views)) = (name_tokens(sql), views()) else { return true };
    tokens.iter().any(|t| views.iter().any(|v| v.to_lowercase() == t.to_lowercase()))
}

fn query_rs(
    c: &Connection,
    stmt: &mut rusqlite::Statement<'_>,
    params: &[SqlValue],
    row_limit: usize,
    cancel: &CancelToken,
) -> Result<ResultSet> {
    let mut metas = metas_of(stmt);
    fill_flags(c, &mut metas);
    // Column origins are traced through views, which hides how often a table is
    // read: no alias tells the grid that it cannot know the row.
    if metas.iter().any(|m| m.primary_key) && stmt.expanded_sql().is_none_or(|sql| reads_view(c, &sql)) {
        metas.iter_mut().for_each(|m| m.table.clear());
    }
    let ncols = metas.len();
    let mut rs = ResultSet { columns: metas, ..Default::default() };
    let mut rows = stmt.query(rusqlite::params_from_iter(params.iter()))?;
    while let Some(row) = rows.next()? {
        rs.total_rows += 1;
        if row_limit > 0 && rs.rows.len() >= row_limit {
            rs.truncated = true;
            if cancel.is_cancelled() {
                break;
            }
            continue;
        }
        let mut r = Vec::with_capacity(ncols);
        for i in 0..ncols {
            r.push(cell_of(row.get_ref(i)?));
        }
        rs.rows.push(r);
        if cancel.is_cancelled() {
            rs.truncated = true;
            break;
        }
    }
    Ok(rs)
}

struct Ran {
    sets: Vec<ResultSet>,
    affected: u64,
    last_id: Option<u64>,
}

fn run_one(c: &Connection, sql: &str, row_limit: usize, cancel: &CancelToken, read_only: bool) -> Result<Ran> {
    let mut stmt = c.prepare(sql)?;
    if read_only && !stmt.readonly() {
        return Err(Error::invalid("This connection is read-only: only SELECT, SHOW, DESCRIBE and EXPLAIN are allowed"));
    }
    let kw = leading_keywords(sql, 1).into_iter().next().unwrap_or_default();
    let dml = matches!(kw.as_str(), "INSERT" | "UPDATE" | "DELETE" | "REPLACE");
    let before = c.total_changes();
    let mut ran = Ran { sets: Vec::new(), affected: 0, last_id: None };
    if stmt.column_count() > 0 {
        ran.sets.push(query_rs(c, &mut stmt, &[], row_limit, cancel)?);
        if dml {
            ran.affected = c.changes();
        }
    } else {
        let n = stmt.execute([])?;
        ran.affected = if dml {
            n as u64
        } else if kw == "WITH" {
            c.total_changes().saturating_sub(before)
        } else {
            0
        };
    }
    if matches!(kw.as_str(), "INSERT" | "REPLACE" | "WITH") && ran.affected > 0 {
        let id = c.last_insert_rowid();
        if id > 0 {
            ran.last_id = Some(id as u64);
        }
    }
    Ok(ran)
}

// ---------------------------------------------------------------------------
// Script splitting (knows CREATE TRIGGER ... BEGIN ... END)
// ---------------------------------------------------------------------------

pub(crate) fn split_sqlite(script: &str) -> Vec<Statement> {
    let b = script.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    let mut start = 0;
    let mut words: Vec<String> = Vec::new();
    let mut depth = 0i32;
    let mut line_pos = 0usize;
    let mut line = 1usize;

    let mut emit = |from: usize, to: usize, out: &mut Vec<Statement>| {
        let raw = &script[from..to];
        let t = raw.trim_start();
        let s = from + (raw.len() - t.len());
        let sql = t.trim_end();
        if sql.is_empty() {
            return;
        }
        let st_end = s + sql.len();
        line += script[line_pos..s].bytes().filter(|&c| c == b'\n').count();
        line_pos = s;
        let st = Statement { sql: sql.to_string(), start: s, end: st_end, line };
        if !st.is_comment_only() {
            out.push(st);
        }
    };

    while i < b.len() {
        let c = b[i];
        match c {
            b'\'' | b'"' | b'`' => {
                i += 1;
                while i < b.len() {
                    if b[i] == c {
                        if b.get(i + 1) == Some(&c) {
                            i += 2;
                            continue;
                        }
                        break;
                    }
                    i += 1;
                }
                i += 1;
            }
            b'[' => {
                while i < b.len() && b[i] != b']' {
                    i += 1;
                }
                i += 1;
            }
            b'-' if b.get(i + 1) == Some(&b'-') => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i < b.len() && !(b[i] == b'*' && b.get(i + 1) == Some(&b'/')) {
                    i += 1;
                }
                i += 2;
            }
            b';' => {
                if depth <= 0 {
                    emit(start, i, &mut out);
                    start = i + 1;
                    words.clear();
                    depth = 0;
                }
                i += 1;
            }
            c if c.is_ascii_alphabetic() || c == b'_' => {
                let w0 = i;
                while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] == b'$') {
                    i += 1;
                }
                let w = script[w0..i].to_ascii_uppercase();
                if words.len() < 3 {
                    words.push(w.clone());
                }
                let is_trigger = words.first().map(|x| x == "CREATE").unwrap_or(false)
                    && (words.get(1).map(|x| x == "TRIGGER").unwrap_or(false)
                        || (words.get(1).map(|x| x == "TEMP" || x == "TEMPORARY").unwrap_or(false)
                            && words.get(2).map(|x| x == "TRIGGER").unwrap_or(false)));
                if is_trigger {
                    match w.as_str() {
                        "BEGIN" | "CASE" => depth += 1,
                        "END" => depth -= 1,
                        _ => {}
                    }
                }
            }
            _ => i += 1,
        }
    }
    emit(start, b.len().min(script.len()), &mut out);
    out
}

// ---------------------------------------------------------------------------
// Browsing and editing
// ---------------------------------------------------------------------------

fn like_escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '%' | '_' | '\\') {
            o.push('\\');
        }
        o.push(c);
    }
    o
}

fn where_clause(req: &BrowseRequest) -> (String, Vec<SqlValue>) {
    let mut conds = Vec::new();
    let mut params = Vec::new();
    let mut any = Vec::new();
    let all = req.filters.iter().map(|f| (f, false)).chain(req.any.iter().map(|f| (f, true)));
    for (f, or) in all {
        if f.column.is_empty() {
            continue;
        }
        let col = q(&f.column);
        let cond = match f.op {
            FilterOp::Contains | FilterOp::StartsWith | FilterOp::EndsWith => {
                let e = like_escape(&f.value);
                params.push(SqlValue::Text(match f.op {
                    FilterOp::Contains => format!("%{e}%"),
                    FilterOp::StartsWith => format!("{e}%"),
                    _ => format!("%{e}"),
                }));
                format!("{col} LIKE ? ESCAPE '\\'")
            }
            FilterOp::IsNull => format!("{col} IS NULL"),
            FilterOp::IsNotNull => format!("{col} IS NOT NULL"),
            op => {
                params.push(SqlValue::Text(f.value.clone()));
                let sym = match op {
                    FilterOp::Equals => "=",
                    FilterOp::NotEquals => "<>",
                    FilterOp::Greater => ">",
                    FilterOp::GreaterEq => ">=",
                    FilterOp::Less => "<",
                    _ => "<=",
                };
                format!("{col} {sym} ?")
            }
        };
        if or {
            any.push(cond);
        } else {
            conds.push(cond);
        }
    }
    if !any.is_empty() {
        conds.push(format!("({})", any.join(" OR ")));
    }
    if !req.raw_where.trim().is_empty() {
        conds.push(format!("({})", req.raw_where.trim()));
    }
    if conds.is_empty() {
        (String::new(), params)
    } else {
        (format!(" WHERE {}", conds.join(" AND ")), params)
    }
}

fn browse_impl(c: &Connection, req: &BrowseRequest) -> Result<Page> {
    let db = check_schema(c, &req.db)?;
    let key_columns = primary_key_impl(c, &db, &req.table)?;
    let (w, params) = where_clause(req);
    let t = qt(&db, &req.table);
    let mut sql = format!("SELECT * FROM {t}{w}");
    sql.push_str(&req.order_clause(q));
    if req.limit > 0 {
        sql.push_str(&format!(" LIMIT {} OFFSET {}", req.limit, req.offset));
    }
    let mut stmt = c.prepare(&sql)?;
    let result = query_rs(c, &mut stmt, &params, 0, &CancelToken::new())?;
    let total: i64 = c.query_row(&format!("SELECT COUNT(*) FROM {t}{w}"), rusqlite::params_from_iter(params.iter()), |r| r.get(0))?;
    Ok(Page { result, total: total.max(0) as u64, key_columns })
}

type Placeholder<'a> = &'a mut dyn FnMut(&str, &Cell) -> String;

/// An expression as SQL (`DEFAULT` is resolved by the caller), anything else
/// through `ph`.
fn value_sql(col: &str, v: &Cell, ph: Placeholder<'_>) -> Result<String> {
    match v {
        Cell::Expr(e) => e.sql(Dialect::Sqlite),
        v => Ok(ph(col, v)),
    }
}

/// SQLite has no `DEFAULT` value keyword: leave such columns out of an insert
/// and write the column's default expression in an update.
fn resolve_defaults(columns: &[ColumnInfo], ch: &RowChange) -> (RowChange, Vec<(String, String)>) {
    let is_default = |v: &Cell| matches!(v, Cell::Expr(e) if e.is_default());
    let mut ch = ch.clone();
    let mut inline = Vec::new();
    match &mut ch {
        RowChange::Insert { values } => values.retain(|v| !is_default(&v.1)),
        RowChange::Update { set, .. } => set.retain(|(c, v)| {
            if is_default(v) {
                let d = columns.iter().find(|k| k.name == *c).and_then(|k| k.default.clone());
                inline.push((c.clone(), d.map(|d| format!("({d})")).unwrap_or_else(|| "NULL".into())));
            }
            !is_default(v)
        }),
        RowChange::Delete { .. } => {}
    }
    (ch, inline)
}

fn build_change(db: &str, table: &str, ch: &RowChange, whole_row: bool, ph: Placeholder<'_>) -> Result<String> {
    let t = qt(db, table);
    fn where_of(t: &str, key: &[(String, Cell)], whole_row: bool, ph: Placeholder<'_>) -> Result<String> {
        if key.is_empty() {
            return Err(Error::invalid("Cannot identify the row: no key values"));
        }
        // Without a key, the column's collation must not widen the match.
        let exact = if whole_row { " COLLATE BINARY" } else { "" };
        let mut parts = Vec::new();
        for (c, v) in key {
            // `IS` is NULL-safe equality.
            parts.push(format!("{}{exact} IS {}", q(c), ph(c, v)));
        }
        let cond = parts.join(" AND ");
        if !whole_row {
            return Ok(cond);
        }
        // A column of the table hides the row id that has its name.
        let id = ["rowid", "_rowid_", "oid"].into_iter().find(|id| !key.iter().any(|(c, _)| c.eq_ignore_ascii_case(id)));
        let id = id.ok_or_else(|| Error::invalid("Cannot identify the row: the table hides its row id"))?;
        Ok(format!("{id} IN (SELECT {id} FROM {t} WHERE {cond} LIMIT 1)"))
    }
    Ok(match ch {
        RowChange::Insert { values } => {
            if values.is_empty() {
                format!("INSERT INTO {t} DEFAULT VALUES")
            } else {
                let cols: Vec<String> = values.iter().map(|(c, _)| q(c)).collect();
                let mut marks = Vec::new();
                for (c, v) in values {
                    marks.push(value_sql(c, v, ph)?);
                }
                format!("INSERT INTO {t} ({}) VALUES ({})", cols.join(", "), marks.join(", "))
            }
        }
        RowChange::Update { key, set } => {
            if set.is_empty() {
                return Err(Error::invalid("Nothing to update"));
            }
            let mut assigns = Vec::new();
            for (c, v) in set {
                assigns.push(format!("{} = {}", q(c), value_sql(c, v, ph)?));
            }
            let w = where_of(&t, key, whole_row, ph)?;
            format!("UPDATE {t} SET {} WHERE {w}", assigns.join(", "))
        }
        RowChange::Delete { key } => {
            let w = where_of(&t, key, whole_row, ph)?;
            format!("DELETE FROM {t} WHERE {w}")
        }
    })
}

/// Rows that match a whole-row key must be identical, or nobody can say which
/// one was meant (`1` and `1.0` compare equal).
fn check_identical(c: &Connection, table: &str, key: &[(String, Cell)]) -> Result<()> {
    let cond: Vec<String> = key.iter().map(|(name, _)| format!("{} COLLATE BINARY IS ?", q(name))).collect();
    let mut stmt = c.prepare(&format!("SELECT * FROM {table} WHERE {}", cond.join(" AND ")))?;
    let width = stmt.column_count();
    let mut rows = stmt.query(rusqlite::params_from_iter(key.iter().map(|(_, v)| cell_to_sql(v))))?;
    let mut first: Option<Vec<SqlValue>> = None;
    while let Some(row) = rows.next()? {
        let row = (0..width).map(|i| row.get::<_, SqlValue>(i)).collect::<std::result::Result<Vec<_>, _>>()?;
        if first.as_ref().is_some_and(|f| *f != row) {
            return Err(crate::db::data::ambiguous_row());
        }
        first = Some(row);
    }
    Ok(())
}

fn apply_changes_impl(c: &mut Connection, db: &str, table: &str, changes: &[RowChange], whole_row: bool) -> Result<ApplyReport> {
    let db = check_schema(c, db)?;
    let columns = columns_impl(c, &db, table)?;
    let mut sp = c.savepoint()?;
    let mut report = ApplyReport::default();
    for ch in changes {
        let mut params: Vec<SqlValue> = Vec::new();
        let (resolved, defaults) = resolve_defaults(&columns, ch);
        let mut ph = |_: &str, cell: &Cell| {
            params.push(cell_to_sql(cell));
            "?".to_string()
        };
        let sql = match &resolved {
            // Columns set to their default go first and take no parameter.
            RowChange::Update { key, set } if !defaults.is_empty() => {
                let mut parts: Vec<String> = defaults.iter().map(|(c, d)| format!("{} = {d}", q(c))).collect();
                for (c, v) in set {
                    parts.push(format!("{} = {}", q(c), value_sql(c, v, &mut ph)?));
                }
                let delete = build_change(&db, table, &RowChange::Delete { key: key.clone() }, whole_row, &mut ph)?;
                let w = delete.split_once(" WHERE ").map(|(_, w)| w).unwrap_or_default();
                format!("UPDATE {} SET {} WHERE {w}", qt(&db, table), parts.join(", "))
            }
            other => build_change(&db, table, other, whole_row, &mut ph)?,
        };
        if let (true, RowChange::Update { key, .. } | RowChange::Delete { key }) = (whole_row, &resolved) {
            check_identical(&sp, &qt(&db, table), key)?;
        }
        let n = sp.execute(&sql, rusqlite::params_from_iter(params.iter()))?;
        match ch {
            RowChange::Insert { .. } => {
                report.inserted += n as u64;
                report.insert_ids.push(Some(sp.last_insert_rowid().max(0) as u64));
            }
            RowChange::Update { .. } | RowChange::Delete { .. } => {
                if n != 1 {
                    sp.rollback()?;
                    return Err(Error::invalid(format!(
                        "A row to {} matched {n} rows instead of 1 — it was probably changed or deleted by someone else. Nothing was saved; reload the data and try again.",
                        if matches!(ch, RowChange::Update { .. }) { "update" } else { "delete" }
                    )));
                }
                if matches!(ch, RowChange::Update { .. }) {
                    report.updated += 1;
                } else {
                    report.deleted += 1;
                }
            }
        }
    }
    sp.commit()?;
    Ok(report)
}

// ---------------------------------------------------------------------------
// Table design (DDL generation)
// ---------------------------------------------------------------------------

fn is_autoindex(name: &str) -> bool {
    name.starts_with("sqlite_autoindex_")
}

fn is_plain_number(s: &str) -> bool {
    let t = s.strip_prefix('-').unwrap_or(s);
    let mut parts = t.splitn(2, '.');
    let a = parts.next().unwrap_or("");
    let b = parts.next();
    !a.is_empty()
        && a.bytes().all(|c| c.is_ascii_digit())
        && b.map(|b| !b.is_empty() && b.bytes().all(|c| c.is_ascii_digit())).unwrap_or(true)
}

fn parse_sqlite_default(d: &Option<String>) -> DefaultValue {
    match d {
        None => DefaultValue::None,
        Some(d) if d.eq_ignore_ascii_case("NULL") => DefaultValue::Null,
        Some(d) if d.len() >= 2 && d.starts_with('\'') && d.ends_with('\'') => DefaultValue::Literal(d[1..d.len() - 1].replace("''", "'")),
        Some(d) if is_plain_number(d) => DefaultValue::Literal(d.clone()),
        Some(d) => DefaultValue::Expression(d.clone()),
    }
}

fn default_clause(d: &DefaultValue) -> String {
    match d {
        DefaultValue::None => String::new(),
        DefaultValue::Null => " DEFAULT NULL".into(),
        DefaultValue::Literal(v) => {
            if is_plain_number(v) {
                format!(" DEFAULT {v}")
            } else {
                format!(" DEFAULT {}", literal(v))
            }
        }
        DefaultValue::Expression(e) => {
            let t = e.trim();
            let up = t.to_ascii_uppercase();
            let bare = matches!(up.as_str(), "CURRENT_TIMESTAMP" | "CURRENT_DATE" | "CURRENT_TIME" | "TRUE" | "FALSE" | "NULL")
                || (t.starts_with('(') && t.ends_with(')'))
                || (t.starts_with('\'') && t.ends_with('\'') && t.len() >= 2)
                || is_plain_number(t);
            if bare {
                format!(" DEFAULT {t}")
            } else {
                format!(" DEFAULT ({t})")
            }
        }
    }
}

fn column_sql(col: &ColumnDef, inline_pk: bool) -> Result<String> {
    validate_ident(&col.name).map_err(|e| Error::invalid(format!("Column '{}': {e}", col.name)))?;
    let ty = col.data_type.trim();
    if !ty.is_empty() {
        validate_data_type(ty).map_err(|e| Error::invalid(format!("Column '{}': {e}", col.name)))?;
    }
    let mut s = q(&col.name);
    if !ty.is_empty() {
        s.push(' ');
        s.push_str(ty);
    }
    let gen = col.generated.trim();
    if !gen.is_empty() {
        s.push_str(&format!(" GENERATED ALWAYS AS ({gen}) {}", if col.generated_stored { "STORED" } else { "VIRTUAL" }));
        if !col.nullable {
            s.push_str(" NOT NULL");
        }
        return Ok(s);
    }
    if inline_pk {
        s.push_str(" PRIMARY KEY");
        if col.auto_increment {
            s.push_str(" AUTOINCREMENT");
        }
    }
    if !col.nullable && !(inline_pk && col.auto_increment) {
        s.push_str(" NOT NULL");
    }
    s.push_str(&default_clause(&col.default));
    Ok(s)
}

fn parts_sql(ix: &IndexDef) -> Result<String> {
    if ix.parts.is_empty() {
        return Err(Error::invalid(format!("Index '{}' has no columns", ix.name)));
    }
    let mut v = Vec::new();
    for p in &ix.parts {
        if p.column.is_empty() {
            return Err(Error::invalid(format!("Index '{}' uses an expression and cannot be edited here", ix.name)));
        }
        v.push(format!("{}{}", q(&p.column), if p.descending { " DESC" } else { "" }));
    }
    Ok(v.join(", "))
}

fn check_fk_action(a: &str) -> Result<String> {
    let t = a.trim();
    if t.is_empty() {
        return Ok(String::new());
    }
    FK_ACTIONS
        .iter()
        .find(|x| x.eq_ignore_ascii_case(t))
        .map(|x| x.to_string())
        .ok_or_else(|| Error::invalid(format!("Invalid foreign key action '{t}'")))
}

fn fk_clause(db: &str, f: &ForeignKeyDef) -> Result<String> {
    if f.columns.is_empty() || f.columns.len() != f.ref_columns.len() {
        return Err(Error::invalid(format!("Foreign key '{}' must have the same number of local and referenced columns", f.name)));
    }
    if f.ref_table.is_empty() {
        return Err(Error::invalid(format!("Foreign key '{}' needs a referenced table", f.name)));
    }
    if !f.ref_schema.is_empty() && !f.ref_schema.eq_ignore_ascii_case(db) {
        return Err(Error::invalid("SQLite foreign keys cannot reference a table in another database"));
    }
    let cols = |v: &[String]| v.iter().map(|c| q(c)).collect::<Vec<_>>().join(", ");
    let mut s = String::new();
    if !f.name.is_empty() {
        validate_ident(&f.name).map_err(|e| Error::invalid(format!("Foreign key name: {e}")))?;
        s.push_str(&format!("CONSTRAINT {} ", q(&f.name)));
    }
    s.push_str(&format!("FOREIGN KEY ({}) REFERENCES {} ({})", cols(&f.columns), q(&f.ref_table), cols(&f.ref_columns)));
    let del = check_fk_action(&f.on_delete)?;
    if !del.is_empty() && del != "NO ACTION" {
        s.push_str(&format!(" ON DELETE {del}"));
    }
    let upd = check_fk_action(&f.on_update)?;
    if !upd.is_empty() && upd != "NO ACTION" {
        s.push_str(&format!(" ON UPDATE {upd}"));
    }
    Ok(s)
}

fn check_clause(ck: &CheckDef) -> Result<String> {
    if ck.clause.trim().is_empty() {
        return Err(Error::invalid("CHECK constraint expression is empty"));
    }
    let mut s = String::new();
    if !ck.name.is_empty() {
        validate_ident(&ck.name).map_err(|e| Error::invalid(format!("Check name: {e}")))?;
        s.push_str(&format!("CONSTRAINT {} ", q(&ck.name)));
    }
    s.push_str(&format!("CHECK ({})", ck.clause.trim()));
    Ok(s)
}

/// `(without_rowid, strict)` from the free-form `engine` field of a design.
fn engine_options(engine: &str) -> (bool, bool) {
    let up = engine.to_ascii_uppercase();
    (up.contains("WITHOUT ROWID"), up.contains("STRICT"))
}

fn engine_string(without_rowid: bool, strict: bool) -> String {
    match (strict, without_rowid) {
        (true, true) => "STRICT, WITHOUT ROWID".into(),
        (true, false) => "STRICT".into(),
        (false, true) => "WITHOUT ROWID".into(),
        _ => String::new(),
    }
}

fn validate_design(d: &TableDesign) -> Result<()> {
    validate_ident(&d.name).map_err(|e| Error::invalid(format!("Table name: {e}")))?;
    if d.columns.is_empty() {
        return Err(Error::invalid("A table needs at least one column"));
    }
    let mut seen = HashSet::new();
    for c in &d.columns {
        if !seen.insert(c.name.to_lowercase()) {
            return Err(Error::invalid(format!("Duplicate column name '{}'", c.name)));
        }
    }
    if d.indexes.iter().filter(|i| i.kind == IndexKind::Primary).count() > 1 {
        return Err(Error::invalid("A table can have only one primary key"));
    }
    for ix in &d.indexes {
        if matches!(ix.kind, IndexKind::Fulltext | IndexKind::Spatial) {
            return Err(Error::invalid(format!("SQLite does not support {} indexes (index '{}')", ix.kind.label(), ix.name)));
        }
        for p in &ix.parts {
            if !p.column.is_empty() && !d.columns.iter().any(|c| c.name == p.column) {
                return Err(Error::invalid(format!("Index '{}' uses unknown column '{}'", ix.name, p.column)));
            }
        }
    }
    let pk: Vec<&IndexPart> = d.indexes.iter().find(|i| i.kind == IndexKind::Primary).map(|i| i.parts.iter().collect()).unwrap_or_default();
    for c in d.columns.iter().filter(|c| c.auto_increment) {
        let single = pk.len() == 1 && pk[0].column == c.name;
        if !single || !c.data_type.trim().eq_ignore_ascii_case("integer") {
            return Err(Error::invalid(format!(
                "Column '{}': an auto-increment column must be the only primary key column and have type INTEGER",
                c.name
            )));
        }
    }
    Ok(())
}

fn create_table_sql(db: &str, d: &TableDesign, name: &str) -> Result<String> {
    let pk = d.indexes.iter().find(|i| i.kind == IndexKind::Primary);
    let pk_cols: Vec<&IndexPart> = pk.map(|p| p.parts.iter().collect()).unwrap_or_default();
    let inline = if pk_cols.len() == 1 {
        d.columns.iter().find(|c| c.name == pk_cols[0].column && c.auto_increment).map(|c| c.name.clone())
    } else {
        None
    };
    let mut items = Vec::new();
    for c in &d.columns {
        items.push(column_sql(c, inline.as_deref() == Some(c.name.as_str()))?);
    }
    if let (Some(pk), None) = (pk, &inline) {
        items.push(format!("PRIMARY KEY ({})", parts_sql(pk)?));
    }
    for ix in d.indexes.iter().filter(|i| i.kind == IndexKind::Unique && is_autoindex(&i.name)) {
        items.push(format!("UNIQUE ({})", parts_sql(ix)?));
    }
    for f in &d.foreign_keys {
        items.push(fk_clause(db, f)?);
    }
    for ck in &d.checks {
        items.push(check_clause(ck)?);
    }
    let (without, strict) = engine_options(&d.engine);
    let mut opts = Vec::new();
    if strict {
        opts.push("STRICT");
    }
    if without {
        opts.push("WITHOUT ROWID");
    }
    let mut s = format!("CREATE TABLE {} (\n  {}\n)", qt(db, name), items.join(",\n  "));
    if !opts.is_empty() {
        s.push(' ');
        s.push_str(&opts.join(", "));
    }
    Ok(s)
}

fn create_index_sql(db: &str, table: &str, ix: &IndexDef) -> Result<String> {
    validate_ident(&ix.name).map_err(|e| Error::invalid(format!("Index name: {e}")))?;
    Ok(format!(
        "CREATE {}INDEX {} ON {} ({})",
        if ix.kind == IndexKind::Unique { "UNIQUE " } else { "" },
        qt(db, &ix.name),
        q(table),
        parts_sql(ix)?
    ))
}

/// Triggers and indexes of a table that a rebuild has to re-create.
#[derive(Default)]
struct Deps {
    triggers: Vec<String>,
    /// index name -> original `CREATE INDEX` text.
    index_sql: HashMap<String, String>,
}

fn fetch_deps(c: &Connection, db: &str, table: &str) -> Result<Deps> {
    let db = check_schema(c, db)?;
    let sql =
        format!("SELECT type, name, sql FROM {} WHERE tbl_name = ?1 AND type IN ('trigger','index') AND sql IS NOT NULL", master(&db));
    let mut st = c.prepare(&sql)?;
    let rows = st.query_map([table], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))?;
    let mut d = Deps::default();
    for r in rows {
        let (ty, name, sql) = r?;
        if ty == "trigger" {
            d.triggers.push(sql);
        } else {
            d.index_sql.insert(name, sql);
        }
    }
    Ok(d)
}

fn norm_type(t: &str) -> String {
    t.split_whitespace().collect::<Vec<_>>().join(" ").to_ascii_uppercase()
}

fn same_column(a: &ColumnDef, b: &ColumnDef) -> bool {
    norm_type(&a.data_type) == norm_type(&b.data_type)
        && a.nullable == b.nullable
        && a.default == b.default
        && a.auto_increment == b.auto_increment
        && a.generated.trim() == b.generated.trim()
        && (a.generated.trim().is_empty() || a.generated_stored == b.generated_stored)
}

fn norm_action(a: &str) -> String {
    match a.trim().to_ascii_uppercase().as_str() {
        "" => "NO ACTION".into(),
        x => x.to_string(),
    }
}

fn can_add_column(c: &ColumnDef, pk: &[(String, bool)]) -> bool {
    if pk.iter().any(|(n, _)| *n == c.name) || c.auto_increment {
        return false;
    }
    if !c.generated.trim().is_empty() {
        return !c.generated_stored;
    }
    match &c.default {
        DefaultValue::Expression(_) => false,
        DefaultValue::Literal(_) => true,
        DefaultValue::Null | DefaultValue::None => c.nullable,
    }
}

fn plan_alter(
    version: (u16, u16, u16),
    db: &str,
    old: &TableDesign,
    new: &TableDesign,
    deps: &dyn Fn(&str) -> Result<Deps>,
) -> Result<Vec<String>> {
    let old_name = old.original_name.clone().unwrap_or_else(|| old.name.clone());
    let can_rename_col = version >= (3, 25, 0);
    let can_drop_col = version >= (3, 35, 0);
    let mut rebuild = false;

    // Columns -------------------------------------------------------------
    let mut rename_map: HashMap<String, String> = HashMap::new();
    let mut renamed: Vec<(String, String)> = Vec::new();
    let mut added: Vec<&ColumnDef> = Vec::new();
    let mut retained_old: Vec<usize> = Vec::new();
    let mut seen_added = false;
    for nc in &new.columns {
        let oc = nc.original_name.as_deref().and_then(|o| old.columns.iter().position(|c| c.name == o));
        match oc {
            Some(pos) => {
                let oc = &old.columns[pos];
                if !same_column(oc, nc) {
                    rebuild = true;
                }
                if oc.name != nc.name {
                    renamed.push((oc.name.clone(), nc.name.clone()));
                    rename_map.insert(oc.name.clone(), nc.name.clone());
                }
                if seen_added {
                    rebuild = true; // an added column sits before an existing one
                }
                retained_old.push(pos);
            }
            None => {
                added.push(nc);
                seen_added = true;
            }
        }
    }
    if retained_old.windows(2).any(|w| w[0] >= w[1]) {
        rebuild = true; // columns were reordered
    }
    let dropped: Vec<&ColumnDef> =
        old.columns.iter().filter(|oc| !new.columns.iter().any(|nc| nc.original_name.as_deref() == Some(oc.name.as_str()))).collect();
    if !renamed.is_empty() && !can_rename_col {
        rebuild = true;
    }
    let mapped = |n: &str| rename_map.get(n).cloned().unwrap_or_else(|| n.to_string());

    // Primary key ------------------------------------------------------------
    let pk_of = |d: &TableDesign, map: bool| -> Vec<(String, bool)> {
        d.indexes
            .iter()
            .find(|i| i.kind == IndexKind::Primary)
            .map(|i| i.parts.iter().map(|p| (if map { mapped(&p.column) } else { p.column.clone() }, p.descending)).collect())
            .unwrap_or_default()
    };
    let old_pk = pk_of(old, true);
    let new_pk = pk_of(new, false);
    if old_pk != new_pk {
        rebuild = true;
    }
    if added.iter().any(|c| !can_add_column(c, &new_pk)) {
        rebuild = true;
    }

    // Other indexes -----------------------------------------------------------
    let parts_of = |ix: &IndexDef, map: bool| -> Vec<(String, bool)> {
        ix.parts.iter().map(|p| (if map { mapped(&p.column) } else { p.column.clone() }, p.descending)).collect()
    };
    let mut drop_ix: Vec<&IndexDef> = Vec::new();
    let mut create_ix: Vec<&IndexDef> = Vec::new();
    let mut unchanged_ix: HashSet<String> = HashSet::new();
    for oi in old.indexes.iter().filter(|i| i.kind != IndexKind::Primary) {
        let matched = new.indexes.iter().find(|n| n.kind != IndexKind::Primary && n.original_name.as_deref() == Some(oi.name.as_str()));
        match matched {
            None => {
                if is_autoindex(&oi.name) {
                    rebuild = true;
                } else {
                    drop_ix.push(oi);
                }
            }
            Some(ni) => {
                if ni.name == oi.name && ni.kind == oi.kind && parts_of(ni, false) == parts_of(oi, true) {
                    unchanged_ix.insert(ni.name.clone());
                } else if is_autoindex(&oi.name) || is_autoindex(&ni.name) {
                    rebuild = true;
                } else {
                    drop_ix.push(oi);
                    create_ix.push(ni);
                }
            }
        }
    }
    for ni in new.indexes.iter().filter(|i| i.kind != IndexKind::Primary) {
        let known = ni.original_name.as_deref().map(|o| old.indexes.iter().any(|i| i.name == o)).unwrap_or(false);
        if !known {
            if is_autoindex(&ni.name) {
                rebuild = true;
            } else {
                create_ix.push(ni);
            }
        }
    }

    // Foreign keys, checks, options ------------------------------------------
    let fk_key = |f: &ForeignKeyDef, map: bool| {
        format!(
            "{}|{:?}|{}|{:?}|{}|{}",
            f.name,
            f.columns.iter().map(|c| if map { mapped(c) } else { c.clone() }).collect::<Vec<_>>(),
            f.ref_table,
            f.ref_columns,
            norm_action(&f.on_delete),
            norm_action(&f.on_update)
        )
    };
    let mut ofk: Vec<String> = old.foreign_keys.iter().map(|f| fk_key(f, true)).collect();
    let mut nfk: Vec<String> = new.foreign_keys.iter().map(|f| fk_key(f, false)).collect();
    ofk.sort();
    nfk.sort();
    if ofk != nfk {
        rebuild = true;
    }
    let ck_key = |c: &CheckDef| format!("{}|{}", c.name, c.clause.split_whitespace().collect::<Vec<_>>().join(" "));
    let mut ock: Vec<String> = old.checks.iter().map(ck_key).collect();
    let mut nck: Vec<String> = new.checks.iter().map(ck_key).collect();
    ock.sort();
    nck.sort();
    if ock != nck {
        rebuild = true;
    }
    if engine_options(&old.engine) != engine_options(&new.engine) {
        rebuild = true;
    }

    // Can the dropped columns go through ALTER TABLE DROP COLUMN? -------------
    if !dropped.is_empty() && !rebuild {
        if !can_drop_col {
            rebuild = true;
        } else {
            for dc in &dropped {
                let n = &dc.name;
                let in_pk = old.indexes.iter().any(|i| i.kind == IndexKind::Primary && i.parts.iter().any(|p| p.column == *n));
                let in_unique_constraint = old.indexes.iter().any(|i| is_autoindex(&i.name) && i.parts.iter().any(|p| p.column == *n));
                let in_fk = old.foreign_keys.iter().any(|f| f.columns.contains(n));
                let in_check = old.checks.iter().any(|c| c.clause.contains(n.as_str()));
                let in_generated = old.columns.iter().any(|c| c.generated.contains(n.as_str()));
                if in_pk || in_unique_constraint || in_fk || in_check || in_generated {
                    rebuild = true;
                }
            }
        }
    }

    let renaming_table = new.name != old_name;
    let mut stmts = Vec::new();
    if !rebuild {
        let t = qt(db, &old_name);
        for ix in &drop_ix {
            stmts.push(format!("DROP INDEX {}", qt(db, &ix.name)));
        }
        for dc in &dropped {
            stmts.push(format!("ALTER TABLE {t} DROP COLUMN {}", q(&dc.name)));
        }
        for (from, to) in &renamed {
            validate_ident(to).map_err(|e| Error::invalid(format!("Column '{to}': {e}")))?;
            stmts.push(format!("ALTER TABLE {t} RENAME COLUMN {} TO {}", q(from), q(to)));
        }
        for c in &added {
            stmts.push(format!("ALTER TABLE {t} ADD COLUMN {}", column_sql(c, false)?));
        }
        for ix in &create_ix {
            stmts.push(create_index_sql(db, &old_name, ix)?);
        }
        if renaming_table {
            stmts.push(format!("ALTER TABLE {t} RENAME TO {}", q(&new.name)));
        }
        return Ok(stmts);
    }

    // Table rebuild (https://www.sqlite.org/lang_altertable.html, section 7) --
    let dep = deps(&old_name)?;
    if renaming_table && !dep.triggers.is_empty() {
        return Err(Error::invalid(
            "Rename the table and change its structure in two separate steps: it has triggers that reference its name",
        ));
    }
    let tmp = format!("__sv_rebuild_{}", new.name);
    let mut copy_to = Vec::new();
    let mut copy_from = Vec::new();
    for nc in &new.columns {
        if !nc.generated.trim().is_empty() {
            continue;
        }
        if let Some(oc) = nc.original_name.as_deref().and_then(|o| old.columns.iter().find(|c| c.name == o)) {
            if oc.generated.trim().is_empty() {
                copy_to.push(q(&nc.name));
                copy_from.push(q(&oc.name));
            }
        }
    }
    stmts.push("PRAGMA foreign_keys=OFF".into());
    stmts.push("PRAGMA legacy_alter_table=ON".into());
    stmts.push("BEGIN".into());
    stmts.push(create_table_sql(db, new, &tmp)?);
    if !copy_to.is_empty() {
        stmts.push(format!(
            "INSERT INTO {} ({}) SELECT {} FROM {}",
            qt(db, &tmp),
            copy_to.join(", "),
            copy_from.join(", "),
            qt(db, &old_name)
        ));
    }
    stmts.push(format!("DROP TABLE {}", qt(db, &old_name)));
    stmts.push(format!("ALTER TABLE {} RENAME TO {}", qt(db, &tmp), q(&new.name)));
    for ix in new.indexes.iter().filter(|i| i.kind != IndexKind::Primary && !is_autoindex(&i.name)) {
        match (unchanged_ix.contains(&ix.name), dep.index_sql.get(&ix.name)) {
            (true, Some(orig)) if !renaming_table => stmts.push(orig.clone()),
            _ => stmts.push(create_index_sql(db, &new.name, ix)?),
        }
    }
    stmts.extend(dep.triggers.iter().cloned());
    stmts.push("COMMIT".into());
    stmts.push("PRAGMA legacy_alter_table=OFF".into());
    stmts.push("PRAGMA foreign_keys=ON".into());
    Ok(stmts)
}

fn table_design_impl(c: &Connection, db: &str, table: &str) -> Result<TableDesign> {
    let db = check_schema(c, db)?;
    let raw = raw_columns(c, &db, table)?;
    if raw.is_empty() {
        return Err(Error::invalid(format!("Table '{table}' not found")));
    }
    let sql = create_sql(c, &db, table)?.unwrap_or_default();
    let (without, strict) = table_options_of(&sql);
    let cols = columns_impl(c, &db, table)?;
    let columns: Vec<ColumnDef> = cols
        .iter()
        .map(|ci| {
            let mut d = ColumnDef::from_info(Flavor::Sqlite, ci);
            d.default = if ci.is_generated() { DefaultValue::None } else { parse_sqlite_default(&ci.default) };
            d
        })
        .collect();
    Ok(TableDesign {
        name: table.to_string(),
        engine: engine_string(without, strict),
        collation: String::new(),
        comment: String::new(),
        columns,
        indexes: indexes_impl(c, &db, table)?.iter().map(IndexDef::from_info).collect(),
        foreign_keys: foreign_keys_impl(c, &db, table)?.iter().map(|f| ForeignKeyDef::from_info(f, &db)).collect(),
        checks: parse_checks(&sql)
            .into_iter()
            .map(|c| CheckDef { original_name: Some(c.name.clone()), name: c.name, clause: c.clause })
            .collect(),
        original_name: Some(table.to_string()),
        options: Default::default(),
    })
}

// ---------------------------------------------------------------------------
// LiteConn
// ---------------------------------------------------------------------------

impl LiteConn {
    pub fn id(&self) -> u64 {
        1
    }

    pub(crate) fn with_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.timeout = timeout;
        self
    }

    /// The pragmas that only report a setting.
    pub async fn variables(&mut self) -> Result<Vec<(String, String)>> {
        const PRAGMAS: [&str; 25] = [
            "application_id",
            "auto_vacuum",
            "automatic_index",
            "busy_timeout",
            "cache_size",
            "cell_size_check",
            "defer_foreign_keys",
            "encoding",
            "foreign_keys",
            "freelist_count",
            "journal_mode",
            "journal_size_limit",
            "legacy_alter_table",
            "locking_mode",
            "max_page_count",
            "mmap_size",
            "page_count",
            "page_size",
            "recursive_triggers",
            "schema_version",
            "secure_delete",
            "synchronous",
            "temp_store",
            "user_version",
            "wal_autocheckpoint",
        ];
        blocking(&self.db, |c| {
            let mut out = Vec::new();
            for name in PRAGMAS {
                // Some have no value for some databases (mmap_size in memory).
                let value = c.query_row(&format!("PRAGMA {name}"), [], |r| r.get::<_, SqlValue>(0));
                if let Ok(value) = value {
                    out.push((name.to_string(), value_to_string(value)));
                }
            }
            Ok(out)
        })
        .await
    }

    /// Run `f` with the database locked, on a blocking thread.
    pub(crate) async fn locked<T: Send + 'static>(&self, f: impl FnOnce(&mut Connection) -> Result<T> + Send + 'static) -> Result<T> {
        blocking(&self.db, f).await
    }

    pub async fn execute_script(
        &mut self,
        script: &str,
        opts: &ExecOptions,
        cancel: &CancelToken,
        mut on_progress: impl FnMut(usize, usize) + Send,
    ) -> Vec<StatementOutcome> {
        let statements = split_sqlite(script);
        let total = statements.len();
        let texts: Vec<String> = statements.iter().map(|s| s.sql.clone()).collect();
        let texts: Vec<&str> = texts.iter().map(String::as_str).collect();
        let mut out = Vec::with_capacity(total);
        for (idx, st) in statements.into_iter().enumerate() {
            if cancel.is_cancelled() {
                break;
            }
            let started = Instant::now();
            let mut outcome = StatementOutcome {
                sql: st.sql.clone(),
                line: st.line,
                start: st.start,
                end: st.end,
                duration: Duration::ZERO,
                result_sets: Vec::new(),
                affected_rows: 0,
                last_insert_id: None,
                warnings: 0,
                info: String::new(),
                error: None,
                error_code: None,
                warning_list: Vec::new(),
                transfer: Duration::ZERO,
            };
            let (db, sql, cancel2) = (self.db.clone(), st.sql.clone(), cancel.clone());
            let (row_limit, read_only) = (opts.row_limit, opts.read_only);
            let timeout = self.timeout;
            let res = tokio::task::spawn_blocking(move || {
                if read_only && !is_read_only(&sql, Dialect::Sqlite) {
                    return Err(Error::invalid("This connection is read-only: only SELECT, SHOW, DESCRIBE and EXPLAIN are allowed"));
                }
                let g = lock(&db);
                let in_transaction = !g.is_autocommit();
                let (result, expired) = within(&g, timeout, || run_one(&g, &sql, row_limit, &cancel2, read_only));
                match (result, timeout) {
                    (Err(e), Some(limit)) if expired && e.server_code() == Some(SQLITE_INTERRUPT) && !cancel2.is_cancelled() => {
                        Err(timed_out(limit, in_transaction && g.is_autocommit()))
                    }
                    (result, _) => result,
                }
            })
            .await
            .map_err(join_err)
            .and_then(|r| r);
            outcome.duration = started.elapsed();
            match res {
                Ok(r) => {
                    outcome.result_sets = r.sets;
                    outcome.affected_rows = r.affected;
                    outcome.last_insert_id = r.last_id;
                }
                Err(e) => {
                    outcome.error_code = e.server_code();
                    outcome.error = Some(if cancel.is_cancelled() || e.server_code() == Some(SQLITE_INTERRUPT) {
                        "Query cancelled by user".to_string()
                    } else {
                        e.to_string()
                    });
                    out.push(outcome);
                    on_progress(idx + 1, total);
                    if let Some(rollback) = crate::db::scripts::replace_failed(&texts, idx) {
                        if rollback && !lock(&self.db).is_autocommit() {
                            let error = lock(&self.db).execute_batch("ROLLBACK").err().map(|e| e.to_string());
                            out.push(crate::db::StatementOutcome::rollback(&out[out.len() - 1], error));
                        }
                        break;
                    }
                    if opts.stop_on_error {
                        break;
                    }
                    continue;
                }
            }
            out.push(outcome);
            on_progress(idx + 1, total);
        }
        out
    }

    pub async fn list_databases(&mut self) -> Result<Vec<DatabaseInfo>> {
        blocking(&self.db, |c| {
            let mut out = Vec::new();
            for name in schema_names(c)? {
                let enc: String =
                    c.query_row(&format!("PRAGMA {}.encoding", q(&name)), [], |r| r.get(0)).unwrap_or_else(|_| "UTF-8".into());
                out.push(DatabaseInfo { name, charset: enc, collation: "BINARY".into() });
            }
            Ok(out)
        })
        .await
    }

    pub async fn list_objects(&mut self, db: &str) -> Result<DbObjects> {
        let db = db.to_string();
        blocking(&self.db, move |c| list_objects_impl(c, &db)).await
    }

    pub async fn columns(&mut self, db: &str, table: &str) -> Result<Vec<ColumnInfo>> {
        let (db, table) = (db.to_string(), table.to_string());
        blocking(&self.db, move |c| columns_impl(c, &db, &table)).await
    }

    pub async fn all_columns(&mut self, db: &str) -> Result<BTreeMap<String, Vec<ColumnInfo>>> {
        let db = db.to_string();
        blocking(&self.db, move |c| {
            let db = check_schema(c, &db)?;
            let mut map = BTreeMap::new();
            for t in object_names(c, &db, "'table','view'")? {
                let cols = columns_impl(c, &db, &t)?;
                map.insert(t, cols);
            }
            Ok(map)
        })
        .await
    }

    pub async fn indexes(&mut self, db: &str, table: &str) -> Result<Vec<IndexInfo>> {
        let (db, table) = (db.to_string(), table.to_string());
        blocking(&self.db, move |c| indexes_impl(c, &db, &table)).await
    }

    pub async fn foreign_keys(&mut self, db: &str, table: &str) -> Result<Vec<ForeignKeyInfo>> {
        let (db, table) = (db.to_string(), table.to_string());
        blocking(&self.db, move |c| foreign_keys_impl(c, &db, &table)).await
    }

    pub async fn all_foreign_keys(&mut self, db: &str) -> Result<Vec<ForeignKeyInfo>> {
        let db = db.to_string();
        blocking(&self.db, move |c| {
            let db = check_schema(c, &db)?;
            let mut out = Vec::new();
            for t in object_names(c, &db, "'table'")? {
                out.extend(foreign_keys_impl(c, &db, &t)?);
            }
            Ok(out)
        })
        .await
    }

    /// CHECK constraints, parsed from the `CREATE TABLE` text (best effort).
    pub async fn check_constraints(&mut self, db: &str, table: &str) -> Result<Vec<CheckInfo>> {
        let (db, table) = (db.to_string(), table.to_string());
        blocking(&self.db, move |c| {
            let db = check_schema(c, &db)?;
            Ok(create_sql(c, &db, &table)?.map(|s| parse_checks(&s)).unwrap_or_default())
        })
        .await
    }

    pub async fn show_create(&mut self, kind: ObjectKind, db: &str, name: &str) -> Result<String> {
        let (db, name) = (db.to_string(), name.to_string());
        blocking(&self.db, move |c| show_create_impl(c, kind, &db, &name)).await
    }

    pub async fn primary_key(&mut self, db: &str, table: &str) -> Result<Vec<String>> {
        let (db, table) = (db.to_string(), table.to_string());
        blocking(&self.db, move |c| primary_key_impl(c, &db, &table)).await
    }

    pub async fn browse(&mut self, req: &BrowseRequest) -> Result<Page> {
        let req = req.clone();
        blocking(&self.db, move |c| browse_impl(c, &req)).await
    }

    pub async fn apply_changes(&mut self, db: &str, table: &str, changes: &[RowChange], whole_row: bool) -> Result<ApplyReport> {
        let (db, table, changes) = (db.to_string(), table.to_string(), changes.to_vec());
        blocking(&self.db, move |c| apply_changes_impl(c, &db, &table, &changes, whole_row)).await
    }

    /// The statements `apply_changes` would run, with values inlined.
    pub fn preview_changes(&self, db: &str, table: &str, changes: &[RowChange], whole_row: bool, numeric: &[String]) -> String {
        let mut out = String::new();
        for ch in changes {
            let sql = build_change(db, table, ch, whole_row, &mut |col, cell| cell.to_sql_literal(numeric.iter().any(|n| n == col)));
            if let Ok(s) = sql {
                out.push_str(&s);
                out.push_str(";\n");
            }
        }
        out
    }

    /// Accepts only schema names from `PRAGMA database_list`.
    pub async fn use_database(&mut self, db: &str) -> Result<()> {
        let name = db.to_string();
        let canonical = blocking(&self.db, move |c| check_schema(c, &name)).await?;
        self.current = canonical;
        Ok(())
    }

    pub async fn current_database(&mut self) -> Result<Option<String>> {
        Ok(Some(self.current.clone()))
    }

    /// `EXPLAIN QUERY PLAN` as a result set.
    pub async fn explain(&mut self, sql: &str) -> Result<ResultSet> {
        let sql = format!("EXPLAIN QUERY PLAN {sql}");
        blocking(&self.db, move |c| {
            let mut ran = run_one(c, &sql, 0, &CancelToken::new(), false)?;
            Ok(ran.sets.pop().unwrap_or_default())
        })
        .await
    }

    pub async fn explain_json(&mut self, sql: &str) -> Result<String> {
        let _ = sql;
        Err(unsupported("JSON execution plans"))
    }

    pub async fn processlist(&mut self) -> Result<ResultSet> {
        Err(unsupported("process list"))
    }

    pub async fn kill(&mut self, id: u64, query_only: bool) -> Result<()> {
        let _ = (id, query_only);
        Err(unsupported("killing connections"))
    }

    pub async fn status(&mut self) -> Result<Vec<(String, String)>> {
        blocking(&self.db, |c| {
            let mut out = vec![("sqlite_version".to_string(), c.query_row("SELECT sqlite_version()", [], |r| r.get(0))?)];
            for p in [
                "page_count",
                "page_size",
                "freelist_count",
                "journal_mode",
                "user_version",
                "schema_version",
                "encoding",
                "auto_vacuum",
                "foreign_keys",
                "synchronous",
            ] {
                let v: SqlValue = c.query_row(&format!("PRAGMA {p}"), [], |r| r.get(0))?;
                out.push((p.to_string(), value_to_string(v)));
            }
            let count: i64 = c.query_row("PRAGMA page_count", [], |r| r.get(0))?;
            let size: i64 = c.query_row("PRAGMA page_size", [], |r| r.get(0))?;
            out.push(("database_size_bytes".into(), (count * size).to_string()));
            Ok(out)
        })
        .await
    }

    pub async fn table_design(&mut self, db: &str, table: &str) -> Result<TableDesign> {
        let (db, table) = (db.to_string(), table.to_string());
        blocking(&self.db, move |c| table_design_impl(c, &db, &table)).await
    }

    /// `CREATE TABLE` (+ `CREATE INDEX`) for a new design, or the statements
    /// that turn `old` into `new`. When SQLite cannot do the change with
    /// `ALTER TABLE`, the result is the 12 step rebuild (starting with
    /// `PRAGMA foreign_keys=OFF` and `BEGIN`): run it with
    /// [`LiteConn::apply_ddl`] so a failure rolls back cleanly. Fails with an
    /// "invalid" error if a rebuild needs the table's triggers and the
    /// connection is busy.
    pub fn design_sql(&self, db: &str, old: Option<&TableDesign>, new: &TableDesign) -> Result<Vec<String>> {
        validate_design(new)?;
        match old {
            None => {
                let mut v = vec![create_table_sql(db, new, &new.name)?];
                for ix in new.indexes.iter().filter(|i| i.kind != IndexKind::Primary && !is_autoindex(&i.name)) {
                    v.push(create_index_sql(db, &new.name, ix)?);
                }
                Ok(v)
            }
            Some(old) => {
                let shared = self.db.clone();
                let db_name = db.to_string();
                let deps = move |table: &str| -> Result<Deps> {
                    let g = match shared.try_lock() {
                        Ok(g) => g,
                        Err(TryLockError::Poisoned(p)) => p.into_inner(),
                        Err(TryLockError::WouldBlock) => {
                            return Err(Error::invalid("The database is busy; try again when no query is running"))
                        }
                    };
                    fetch_deps(&g, &db_name, table)
                };
                plan_alter(self.version, db, old, new, &deps)
            }
        }
    }

    /// Run DDL statements (for example from [`LiteConn::design_sql`]) one by
    /// one. On failure an open transaction is rolled back and
    /// `foreign_keys` / `legacy_alter_table` are restored.
    pub async fn apply_ddl(&mut self, statements: &[String]) -> Result<()> {
        let stmts = statements.to_vec();
        blocking(&self.db, move |c| {
            let touched_pragmas = stmts.iter().any(|s| s.to_ascii_uppercase().starts_with("PRAGMA FOREIGN_KEYS=OFF"));
            for s in &stmts {
                if let Err(e) = c.execute_batch(s) {
                    if !c.is_autocommit() {
                        let _ = c.execute_batch("ROLLBACK");
                    }
                    if touched_pragmas {
                        let _ = c.execute_batch("PRAGMA legacy_alter_table=OFF; PRAGMA foreign_keys=ON");
                    }
                    return Err(e.into());
                }
            }
            Ok(())
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_trigger_bodies() {
        let script = "CREATE TABLE a (x);\n-- c\nCREATE TRIGGER t AFTER INSERT ON a BEGIN\n  UPDATE a SET x = CASE WHEN 1 THEN 2 END;\n  SELECT 'a;b';\nEND;\nSELECT 1;";
        let s = split_sqlite(script);
        assert_eq!(s.len(), 3, "{s:?}");
        assert!(s[1].sql.starts_with("-- c") && s[1].sql.ends_with("END"));
        assert_eq!(s[2].sql, "SELECT 1");
        assert_eq!(s[2].line, 7);
        assert!(split_sqlite("-- only a comment\n").is_empty());
        assert_eq!(split_sqlite("BEGIN; SELECT 1; COMMIT").len(), 3);
    }

    #[test]
    fn parses_create_sql() {
        let sql = "CREATE TABLE t (\n id INTEGER PRIMARY KEY AUTOINCREMENT,\n a INT CHECK (a > 0),\n b TEXT AS (upper(a)) STORED,\n CONSTRAINT pos CHECK (id > (1)),\n UNIQUE (a)\n) STRICT, WITHOUT ROWID";
        let checks = parse_checks(sql);
        assert_eq!(checks.len(), 2);
        assert_eq!(checks[0].name, "check_1");
        assert_eq!(checks[0].clause, "a > 0");
        assert_eq!(checks[1].name, "pos");
        assert_eq!(checks[1].clause, "id > (1)");
        assert_eq!(parse_generated(sql, "b"), Some(("upper(a)".to_string(), true)));
        assert_eq!(parse_generated(sql, "a"), None);
        assert_eq!(table_options_of(sql), (true, true));
        assert_eq!(
            parse_trigger("CREATE TRIGGER IF NOT EXISTS \"x\" INSTEAD OF UPDATE OF a ON v BEGIN SELECT 1; END"),
            ("INSTEAD OF".to_string(), "UPDATE".to_string())
        );
    }

    fn col(name: &str, ty: &str) -> ColumnDef {
        ColumnDef { name: name.into(), data_type: ty.into(), nullable: true, original_name: None, ..Default::default() }
    }

    fn design() -> TableDesign {
        let mut id = col("id", "INTEGER");
        id.nullable = false;
        id.auto_increment = true;
        TableDesign {
            name: "t".into(),
            columns: vec![id, col("name", "TEXT")],
            indexes: vec![IndexDef {
                name: "PRIMARY".into(),
                kind: IndexKind::Primary,
                parts: vec![IndexPart { column: "id".into(), length: None, descending: false }],
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    fn with_origins(mut d: TableDesign) -> TableDesign {
        for c in &mut d.columns {
            c.original_name = Some(c.name.clone());
        }
        for i in &mut d.indexes {
            i.original_name = Some(i.name.clone());
        }
        d.original_name = Some(d.name.clone());
        d
    }

    fn no_deps(_: &str) -> Result<Deps> {
        Ok(Deps::default())
    }

    #[test]
    fn create_statement() {
        let mut d = design();
        d.columns[1].default = DefaultValue::Literal("it's".into());
        d.columns[1].nullable = false;
        d.indexes.push(IndexDef {
            name: "ix_name".into(),
            kind: IndexKind::Unique,
            parts: vec![IndexPart { column: "name".into(), length: None, descending: true }],
            ..Default::default()
        });
        d.checks.push(CheckDef { name: "c1".into(), clause: "length(name) > 0".into(), original_name: None });
        let sql = create_table_sql("main", &d, "t").unwrap();
        assert_eq!(
            sql,
            "CREATE TABLE \"main\".\"t\" (\n  \"id\" INTEGER PRIMARY KEY AUTOINCREMENT,\n  \"name\" TEXT NOT NULL DEFAULT 'it''s',\n  CONSTRAINT \"c1\" CHECK (length(name) > 0)\n)"
        );
        assert_eq!(
            create_index_sql("main", "t", &d.indexes[1]).unwrap(),
            "CREATE UNIQUE INDEX \"main\".\"ix_name\" ON \"t\" (\"name\" DESC)"
        );
        let mut bad = design();
        bad.columns[0].data_type = "TEXT".into();
        assert!(validate_design(&bad).is_err());
    }

    #[test]
    fn simple_alter_uses_alter_table() {
        let old = with_origins(design());
        let mut new = old.clone();
        new.columns[1].name = "title".into();
        new.columns.push(col("note", "TEXT"));
        new.indexes.push(IndexDef {
            name: "ix_title".into(),
            kind: IndexKind::Index,
            parts: vec![IndexPart { column: "title".into(), length: None, descending: false }],
            ..Default::default()
        });
        new.name = "t2".into();
        let s = plan_alter((3, 45, 0), "main", &old, &new, &no_deps).unwrap();
        assert_eq!(
            s,
            vec![
                "ALTER TABLE \"main\".\"t\" RENAME COLUMN \"name\" TO \"title\"",
                "ALTER TABLE \"main\".\"t\" ADD COLUMN \"note\" TEXT",
                "CREATE INDEX \"main\".\"ix_title\" ON \"t\" (\"title\")",
                "ALTER TABLE \"main\".\"t\" RENAME TO \"t2\"",
            ]
        );
        // Dropping a plain column.
        let mut new = old.clone();
        new.columns.remove(1);
        let s = plan_alter((3, 45, 0), "main", &old, &new, &no_deps).unwrap();
        assert_eq!(s, vec!["ALTER TABLE \"main\".\"t\" DROP COLUMN \"name\""]);
        // Old SQLite: rebuild instead.
        let s = plan_alter((3, 30, 0), "main", &old, &new, &no_deps).unwrap();
        assert_eq!(s.first().map(String::as_str), Some("PRAGMA foreign_keys=OFF"));
    }

    #[test]
    fn type_change_rebuilds() {
        let old = with_origins(design());
        let mut new = old.clone();
        new.columns[1].data_type = "VARCHAR(20)".into();
        new.columns[1].nullable = false;
        new.columns[1].default = DefaultValue::Literal("x".into());
        let s = plan_alter((3, 45, 0), "main", &old, &new, &no_deps).unwrap();
        assert_eq!(s[0], "PRAGMA foreign_keys=OFF");
        assert_eq!(s[2], "BEGIN");
        assert!(s[3].starts_with("CREATE TABLE \"main\".\"__sv_rebuild_t\""));
        assert_eq!(s[4], "INSERT INTO \"main\".\"__sv_rebuild_t\" (\"id\", \"name\") SELECT \"id\", \"name\" FROM \"main\".\"t\"");
        assert_eq!(s[5], "DROP TABLE \"main\".\"t\"");
        assert_eq!(s[6], "ALTER TABLE \"main\".\"__sv_rebuild_t\" RENAME TO \"t\"");
        assert_eq!(s.last().unwrap(), "PRAGMA foreign_keys=ON");
    }

    #[test]
    fn dml_builders() {
        let upd = RowChange::Update { key: vec![("id".into(), Cell::Int(5))], set: vec![("name".into(), Cell::Text("O'Brien".into()))] };
        let mut params = Vec::new();
        let sql = build_change("main", "t", &upd, false, &mut |_, c| {
            params.push(c.clone());
            "?".into()
        })
        .unwrap();
        assert_eq!(sql, "UPDATE \"main\".\"t\" SET \"name\" = ? WHERE \"id\" IS ?");
        assert_eq!(params.len(), 2);
        let del = RowChange::Delete { key: vec![("a".into(), Cell::Null)] };
        let sql = build_change("main", "t", &del, true, &mut |_, _| "?".into()).unwrap();
        assert_eq!(
            sql,
            "DELETE FROM \"main\".\"t\" WHERE rowid IN (SELECT rowid FROM \"main\".\"t\" WHERE \"a\" COLLATE BINARY IS ? LIMIT 1)"
        );
        assert!(build_change("m", "t", &RowChange::Delete { key: vec![] }, false, &mut |_, _| "?".into()).is_err());
    }
}
