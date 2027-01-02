//! Connecting without asking anybody, running one statement under the limits,
//! and turning what comes back into JSON.

use std::future::Future;
use std::path::Path;
use std::time::Duration;

use mysql_async::prelude::Queryable;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::assist::Redactor;
use crate::db::{CancelToken, Cell, ExecOptions, ResultSet, StatementOutcome};
use crate::engine::{Connection, Dialect, Session};
use crate::jobs::{self, Endpoint};
use crate::sql::text::redact_secrets;
use crate::Error;

use super::access::Candidate;

/// Longest text of one value, in characters.
const CELL_LIMIT: usize = 4000;
/// Largest set of rows of one reply, in bytes of JSON.
pub(super) const REPLY_LIMIT: usize = 200_000;
/// Binary values show this many of their bytes.
const BYTES_SHOWN: usize = 64;
/// How long a statement may take to react to being interrupted.
const INTERRUPT_GRACE: Duration = Duration::from_secs(5);

/// An open connection for one tool call.
pub(super) struct Open {
    pub session: Session,
    /// Takes the server, the user and the passwords out of error texts.
    redactor: Redactor,
}

impl Open {
    pub fn clean(&self, error: impl std::fmt::Display) -> String {
        redact_secrets(&self.redactor.clean(&error.to_string()))
    }
}

pub(super) const STOPPED: &str = "stopped";

/// Wait for `work` unless the call is cancelled or out of time.
pub(super) async fn unless_stopped<T>(stop: &CancellationToken, work: impl Future<Output = T>) -> Result<T, String> {
    tokio::select! {
        biased;
        _ = stop.cancelled() => Err(STOPPED.into()),
        out = work => Ok(out),
    }
}

/// Connect with the passwords that are available unattended. `writable` is only
/// set for the write tool; otherwise the connection is opened read-only.
pub(super) async fn open(data_dir: &Path, c: &Candidate, writable: bool, stop: &CancellationToken) -> Result<Open, String> {
    let (dir, name, id) = (data_dir.to_path_buf(), c.profile.name.clone(), c.profile.id);
    // Opening the vault takes a while on purpose.
    let resolved = tokio::task::spawn_blocking(move || jobs::resolve(&dir, &Endpoint::new(name, ""))).await;
    let resolved =
        resolved.map_err(|e| e.to_string())?.map_err(|e| redact_secrets(&Redactor::for_profile(&c.profile).clean(&e.to_string())))?;
    if resolved.profile.id != id {
        return Err(format!("Another connection now has the name '{}'; allow it again", c.profile.name));
    }
    let mut profile = resolved.profile;
    profile.read_only |= !writable;
    let password = resolved.password.as_deref().map(String::as_str);
    let ssh = resolved.ssh.as_deref().map(String::as_str);
    let mut secrets = vec![profile.host.as_str(), profile.ssh.host.as_str(), profile.ssh.username.as_str()];
    secrets.push(profile.http_tunnel.url.as_str());
    secrets.extend(profile.ssh.jumps.iter().flat_map(|j| [j.host.as_str(), j.secret.expose()]));
    secrets.extend(password);
    secrets.extend(ssh);
    if profile.engine.is_sql() && profile.engine != crate::profile::EngineKind::Sqlite {
        secrets.push(&profile.username);
    }
    let redactor = Redactor::new(&secrets);
    let missing = password.is_none() && profile.needs_password();
    crate::init_tls();
    let connected = unless_stopped(stop, Session::connect_with_ssh(profile.clone(), password, ssh)).await?;
    let session = connected.map_err(|e| {
        let mut why = format!("Cannot connect to '{}': {}", c.profile.name, redact_secrets(&redactor.clean(&e.to_string())));
        if missing {
            why.push_str(&format!(
                "\nNo password is stored for unattended use. The user can allow the saved one in SQLvanta under Tools > Connect an AI app, or save one with: sqlvanta-cli job set-password \"{}\"",
                c.profile.name
            ));
        }
        why
    })?;
    Ok(Open { session, redactor })
}

/// Run `work` on `conn`'s behalf, telling the server to stop it when the call is.
pub(super) async fn interruptible<T>(
    open: &Open,
    id: u64,
    cancel: &CancelToken,
    stop: &CancellationToken,
    work: impl Future<Output = T>,
) -> Result<T, String> {
    tokio::pin!(work);
    tokio::select! {
        biased;
        _ = stop.cancelled() => {}
        out = &mut work => return Ok(out),
    }
    cancel.cancel();
    let _ = open.session.cancel(id).await;
    let _ = tokio::time::timeout(INTERRUPT_GRACE, work).await;
    Err(STOPPED.into())
}

/// Statements that open and end the server-side read-only transaction. SQL
/// Server has none, so there everything is rolled back; a SQLite file is
/// opened read-only instead.
fn read_only_wrapper(dialect: Dialect) -> (&'static [&'static str], Option<&'static str>) {
    match dialect {
        Dialect::MySql => (&["SET SESSION TRANSACTION READ ONLY", "START TRANSACTION READ ONLY"], Some("ROLLBACK")),
        Dialect::Postgres => (&["SET default_transaction_read_only = on", "BEGIN READ ONLY"], Some("ROLLBACK")),
        Dialect::SqlServer => (&["BEGIN TRANSACTION"], Some("IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION")),
        Dialect::Oracle => (&["SET TRANSACTION READ ONLY"], Some("ROLLBACK")),
        Dialect::Sqlite => (&[], None),
    }
}

async fn script(conn: &mut Connection, sql: &str, opts: &ExecOptions, cancel: &CancelToken) -> Result<Vec<StatementOutcome>, Error> {
    let out = conn.execute_script(sql, opts, cancel, |_, _| {}).await;
    match out.iter().find_map(|o| o.error.clone()) {
        Some(e) => Err(Error::invalid(e)),
        None => Ok(out),
    }
}

async fn plain(conn: &mut Connection, sql: &str) -> Result<(), Error> {
    let opts = ExecOptions { row_limit: 1, stop_on_error: true, read_only: false };
    script(conn, sql, &opts, &CancelToken::new()).await.map(drop)
}

pub(super) enum Mode {
    Read,
    Write,
    Plan,
}

pub(super) struct Statement<'a> {
    pub sql: &'a str,
    pub database: Option<&'a str>,
    pub mode: Mode,
    pub row_limit: usize,
    pub timeout_secs: u64,
}

async fn on_server(conn: &mut Connection, s: &Statement<'_>, cancel: &CancelToken) -> Result<(Vec<ResultSet>, u64), Error> {
    if let Some(db) = s.database {
        conn.use_database(db).await?;
    }
    // MySQL only prepares a single statement, whatever this client made of the text.
    if let Connection::MySql(c) = conn {
        // ER_UNSUPPORTED_PS: one statement, of a kind that cannot be prepared.
        match c.prep(s.sql).await {
            Ok(_) => {}
            Err(mysql_async::Error::Server(e)) if e.code == 1295 => {}
            Err(e) => return Err(e.into()),
        }
    }
    let dialect = conn.dialect();
    if dialect == Dialect::Postgres {
        // The check read the strings this way; a server set to the old way would
        // end `'\''; COMMIT; …'` early and run what follows.
        plain(conn, "SET standard_conforming_strings = on").await?;
    }
    if let Mode::Write = s.mode {
        if dialect == Dialect::MySql {
            plain(conn, "SET autocommit = 1").await?;
        }
        let opts = ExecOptions { row_limit: s.row_limit, stop_on_error: true, read_only: false };
        let out = script(conn, s.sql, &opts, cancel).await?;
        let affected = out.iter().map(|o| o.affected_rows).sum();
        return Ok((out.into_iter().flat_map(|o| o.result_sets).collect(), affected));
    }
    // Oracle writes its plan into a table, which a read-only transaction forbids.
    let (begin, end) = match (&s.mode, dialect) {
        (Mode::Plan, Dialect::Oracle) => (&[][..], None),
        _ => read_only_wrapper(dialect),
    };
    for statement in begin {
        plain(conn, statement).await?;
    }
    let done = match s.mode {
        Mode::Plan => conn.explain(s.sql).await.map(|r| vec![r]),
        _ => {
            let opts = ExecOptions { row_limit: s.row_limit, stop_on_error: true, read_only: true };
            script(conn, s.sql, &opts, cancel).await.map(|out| out.into_iter().flat_map(|o| o.result_sets).collect())
        }
    };
    if let Some(end) = end {
        let ended = plain(conn, end).await;
        // The statement's own error says more.
        return done.and_then(|sets| ended.map(|()| (sets, 0)));
    }
    done.map(|sets| (sets, 0))
}

/// Run one checked statement on a connection of its own.
pub(super) async fn statement(open: &Open, s: Statement<'_>, stop: &CancellationToken) -> Result<(Vec<ResultSet>, u64), String> {
    let conn = unless_stopped(stop, open.session.dedicated(s.timeout_secs)).await?;
    let mut conn = conn.map_err(|e| open.clean(e))?;
    let (id, cancel) = (conn.id(), CancelToken::new());
    let done = interruptible(open, id, &cancel, stop, on_server(&mut conn, &s, &cancel)).await?;
    done.map_err(|e| open.clean(e))
}

pub(super) fn cut_text(text: &str) -> String {
    match text.char_indices().nth(CELL_LIMIT) {
        Some((at, _)) => format!("{}…[{} more bytes]", &text[..at], text.len() - at),
        None => text.to_string(),
    }
}

fn cell(cell: &Cell, numeric: bool) -> Value {
    // Larger whole numbers lose digits in JavaScript.
    const EXACT: u64 = 1 << 53;
    match cell {
        Cell::Null => Value::Null,
        Cell::Int(i) if i.unsigned_abs() <= EXACT => json!(i),
        Cell::UInt(u) if *u <= EXACT => json!(u),
        Cell::Double(d) if d.is_finite() => json!(d),
        Cell::Text(s) => match s.parse::<i64>() {
            Ok(i) if numeric && i.unsigned_abs() <= EXACT && i.to_string() == *s => json!(i),
            _ => json!(cut_text(s)),
        },
        Cell::Bytes(b) => {
            let hex: String = b.iter().take(BYTES_SHOWN).map(|x| format!("{x:02x}")).collect();
            let more = if b.len() > BYTES_SHOWN { "…" } else { "" };
            json!(format!("0x{hex}{more} ({} bytes)", b.len()))
        }
        other => json!(cut_text(&other.display())),
    }
}

/// The first result set as `columns` and `rows`, within the size limit.
pub(super) fn table(sets: &[ResultSet]) -> serde_json::Map<String, Value> {
    let empty = ResultSet::default();
    let set = sets.first().unwrap_or(&empty);
    let columns: Vec<Value> = set.columns.iter().map(|c| json!({ "name": c.name, "type": c.type_name })).collect();
    let mut size = 0;
    let mut rows = Vec::new();
    let mut truncated = set.truncated;
    for row in &set.rows {
        let row: Vec<Value> = row.iter().zip(&set.columns).map(|(x, c)| cell(x, c.numeric)).collect();
        size += Value::from(row.clone()).to_string().len();
        if size > REPLY_LIMIT {
            truncated = true;
            break;
        }
        rows.push(Value::from(row));
    }
    let mut out = serde_json::Map::new();
    out.insert("columns".into(), columns.into());
    out.insert("row_count".into(), rows.len().into());
    out.insert("rows".into(), rows.into());
    out.insert("truncated".into(), truncated.into());
    if sets.len() > 1 {
        out.insert("more_result_sets".into(), (sets.len() - 1).into());
    }
    out
}
