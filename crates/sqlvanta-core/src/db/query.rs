//! Execution of user SQL scripts.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use mysql_async::prelude::*;
use mysql_async::{Conn, LocalInfileError, WhiteListFsHandler};
use serde::{Deserialize, Serialize};

use super::value::{Cell, ColumnMeta};
use crate::engine::{check_plan_only, Dialect};
use crate::sql::classify::is_allowed_read_only;
use crate::sql::split_statements;
use crate::sql::text::local_infile_path;
use crate::{Error, Result};

/// Rows and columns returned by a statement.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ResultSet {
    pub columns: Vec<ColumnMeta>,
    pub rows: Vec<Vec<Cell>>,
    /// True when more rows were available than the row limit allowed.
    pub truncated: bool,
    /// Rows the server sent (including the ones dropped by the limit).
    pub total_rows: u64,
}

impl ResultSet {
    pub fn column_index(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|c| c.name == name)
    }

    /// If every column comes from one base table, return `(schema, table)`.
    /// Used to decide whether a result can be edited in place.
    pub fn single_source_table(&self) -> Option<(String, String)> {
        let first = self.columns.first()?;
        if first.org_table.is_empty() || first.schema.is_empty() {
            return None;
        }
        let same = self.columns.iter().all(|c| c.org_table == first.org_table && c.schema == first.schema && !c.org_name.is_empty());
        same.then(|| (first.schema.clone(), first.org_table.clone()))
    }
}

/// The result of one statement of a script.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StatementOutcome {
    pub sql: String,
    /// 1-based line in the script.
    pub line: usize,
    /// Byte range of the statement in the script.
    pub start: usize,
    pub end: usize,
    pub duration: Duration,
    /// Result sets (a CALL may return several).
    pub result_sets: Vec<ResultSet>,
    pub affected_rows: u64,
    pub last_insert_id: Option<u64>,
    pub warnings: u16,
    pub info: String,
    pub error: Option<String>,
    pub error_code: Option<u16>,
    /// Level, code and text of the server's warnings.
    pub warning_list: Vec<(String, u32, String)>,
    /// Part of `duration` spent receiving the rows.
    pub transfer: Duration,
}

impl StatementOutcome {
    pub fn ok(&self) -> bool {
        self.error.is_none()
    }

    /// The `ROLLBACK` run after `failed`, so that the messages show it.
    pub(crate) fn rollback(failed: &Self, error: Option<String>) -> Self {
        Self {
            sql: "ROLLBACK".into(),
            duration: Duration::ZERO,
            result_sets: Vec::new(),
            affected_rows: 0,
            last_insert_id: None,
            warnings: 0,
            info: String::new(),
            error,
            error_code: None,
            warning_list: Vec::new(),
            transfer: Duration::ZERO,
            ..*failed
        }
    }

    /// One-line summary for the messages panel.
    pub fn summary(&self) -> String {
        let ms = self.duration.as_secs_f64() * 1000.0;
        if let Some(e) = &self.error {
            return format!("Error: {e}");
        }
        let rows: u64 = self.result_sets.iter().map(|r| r.total_rows).sum();
        if !self.result_sets.is_empty() {
            format!("{rows} row(s) returned in {ms:.1} ms")
        } else {
            let mut s = format!("{} row(s) affected in {ms:.1} ms", self.affected_rows);
            if let Some(id) = self.last_insert_id.filter(|id| *id > 0) {
                s.push_str(&format!(", last insert id {id}"));
            }
            if self.warnings > 0 {
                s.push_str(&format!(", {} warning(s)", self.warnings));
            }
            s
        }
    }
}

#[derive(Debug, Clone)]
pub struct ExecOptions {
    /// Maximum rows kept per result set (0 = unlimited).
    pub row_limit: usize,
    pub stop_on_error: bool,
    /// Reject statements that are not read-only before sending them.
    pub read_only: bool,
}

impl Default for ExecOptions {
    fn default() -> Self {
        Self { row_limit: 5000, stop_on_error: true, read_only: false }
    }
}

/// Cooperative cancellation flag. Setting it stops a script between
/// statements and stops reading rows; to interrupt a statement running on
/// the server, also call `Session::kill_query`.
#[derive(Debug, Clone, Default)]
pub struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
    pub fn reset(&self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// Result sets, affected rows, last insert id, warning count, server info and
/// the time it took to receive the rows.
pub type Ran = (Vec<ResultSet>, u64, Option<u64>, u16, String, Duration);

/// Run one statement with the text protocol and collect all result sets.
pub async fn run_statement(conn: &mut Conn, sql: &str, row_limit: usize, cancel: &CancelToken) -> Result<Ran> {
    let mut result = conn.query_iter(sql).await?;
    let answered = Instant::now();
    let mut sets = Vec::new();
    let mut affected = 0;
    let mut last_id = None;
    let mut warnings = 0;
    let mut info = String::new();
    loop {
        let columns = result.columns();
        let has_columns = columns.as_ref().map(|c| !c.is_empty()).unwrap_or(false);
        if has_columns {
            let cols = columns.unwrap();
            let metas: Vec<ColumnMeta> = cols.iter().map(ColumnMeta::from_column).collect();
            let binary: Vec<bool> = metas.iter().map(|m| m.binary).collect();
            let mut rs = ResultSet { columns: metas, ..Default::default() };
            while let Some(row) = result.next().await? {
                rs.total_rows += 1;
                if row_limit > 0 && rs.rows.len() >= row_limit {
                    rs.truncated = true;
                    if cancel.is_cancelled() {
                        break;
                    }
                    continue;
                }
                let values = row.unwrap();
                rs.rows.push(values.into_iter().zip(binary.iter()).map(|(v, b)| Cell::from_value(v, *b)).collect());
                if cancel.is_cancelled() {
                    rs.truncated = true;
                    break;
                }
            }
            sets.push(rs);
        } else {
            // Consume the OK packet of this (empty) result set.
            while result.next().await?.is_some() {}
        }
        affected += result.affected_rows();
        if let Some(id) = result.last_insert_id() {
            last_id = Some(id);
        }
        warnings += result.warnings();
        let i = result.info();
        if !i.is_empty() {
            info = i.into_owned();
        }
        if result.is_empty() {
            break;
        }
        if cancel.is_cancelled() {
            break;
        }
    }
    drop(result);
    Ok((sets, affected, last_id, warnings, info, answered.elapsed()))
}

/// How long after the server's own limit the statement is killed, so that the
/// server's clearer error comes first where it applies.
const KILL_GRACE: Duration = Duration::from_millis(500);

async fn run_within(conn: &mut Conn, timeout: Option<Duration>, sql: &str, row_limit: usize, cancel: &CancelToken) -> Result<Ran> {
    let Some(limit) = timeout else { return run_statement(conn, sql, row_limit, cancel).await };
    let (opts, id) = (conn.opts().clone(), conn.id());
    let run = run_statement(conn, sql, row_limit, cancel);
    tokio::pin!(run);
    if let Ok(done) = tokio::time::timeout(limit + KILL_GRACE, &mut run).await {
        return done;
    }
    // Awaited before the next statement starts, so it cannot hit that one.
    let killed = kill_from_outside(opts, id).await;
    let secs = limit.as_secs();
    run.await.map_err(|e| match &killed {
        Ok(()) if !e.is_connection_lost() => Error::invalid(format!("The statement timed out after {secs} s and was stopped ({e})")),
        _ => e,
    })
}

async fn kill_from_outside(opts: mysql_async::Opts, id: u32) -> Result<()> {
    let mut other = Conn::new(opts).await?;
    other.query_drop(format!("KILL QUERY {id}")).await?;
    other.disconnect().await?;
    Ok(())
}

/// Let the server read the file named in the user's `LOAD DATA LOCAL INFILE`
/// statement, and only that one. Any other request for a local file is refused.
async fn allow_infile(conn: &mut Conn, path: &str) -> Result<()> {
    use mysql_async::prelude::GlobalHandler;
    let file = WhiteListFsHandler::new(&[path][..]).handle(path.as_bytes()).await;
    let data = file.map_err(|e| Error::invalid(format!("Cannot read {path}: {e}")))?;
    // The handler must be shareable; the file stream is taken out once.
    let data = std::sync::Mutex::new(Some(data));
    conn.set_infile_handler(async move {
        data.into_inner().ok().flatten().ok_or_else(|| mysql_async::Error::from(LocalInfileError::NoHandler))
    });
    Ok(())
}

/// Forget the handler, in case the server never asked for the file.
fn refuse_infile(conn: &mut Conn) {
    conn.set_infile_handler(async { Err(LocalInfileError::NoHandler.into()) });
}

/// Let the server count the statements: preparing a string that holds more
/// than one is a syntax error there, whatever this client made of it.
async fn single_statement(conn: &mut Conn, sql: &str) -> Result<()> {
    // ER_UNSUPPORTED_PS: one statement, of a kind that cannot be prepared.
    const UNSUPPORTED: u16 = 1295;
    if !sql.contains(';') {
        return Ok(());
    }
    match conn.prep(sql).await {
        Ok(_) => Ok(()),
        Err(mysql_async::Error::Server(e)) if e.code == UNSUPPORTED => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// The checks of a statement on a read-only connection.
async fn check_read_only(conn: &mut Conn, sql: &str) -> Result<()> {
    if !is_allowed_read_only(sql, Dialect::MySql) {
        return Err(Error::invalid("This connection is read-only: statements that change data or the server are not sent"));
    }
    single_statement(conn, sql).await
}

/// Before `EXPLAIN` of the user's text, which must not run anything.
async fn check_explained(conn: &mut Conn, sql: &str) -> Result<()> {
    check_plan_only(sql, Dialect::MySql)?;
    single_statement(conn, sql).await
}

/// Execute every statement of `script` in order on `conn`.
///
/// `on_progress` is called after each statement with `(done, total)`.
pub async fn execute_script(
    conn: &mut Conn,
    script: &str,
    opts: &ExecOptions,
    cancel: &CancelToken,
    on_progress: impl FnMut(usize, usize),
) -> Vec<StatementOutcome> {
    execute_script_within(conn, None, script, opts, cancel, on_progress).await
}

/// [`execute_script`] with a time limit per statement. The server's own limit
/// stops only some statements (on MySQL nothing but `SELECT`), so one that is
/// still running after it is killed from a second connection.
pub async fn execute_script_within(
    conn: &mut Conn,
    timeout: Option<Duration>,
    script: &str,
    opts: &ExecOptions,
    cancel: &CancelToken,
    mut on_progress: impl FnMut(usize, usize),
) -> Vec<StatementOutcome> {
    let statements = split_statements(script);
    let total = statements.len();
    let mut out = Vec::with_capacity(total);
    // Definition of a routine, trigger or event the script has just dropped.
    let mut saved: Option<super::ops::Saved> = None;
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
        let checked = if opts.read_only { check_read_only(conn, &st.sql).await } else { Ok(()) };
        let res = if let Err(e) = checked {
            Err(e)
        } else if let Some(path) = local_infile_path(&st.sql) {
            let r = match allow_infile(conn, &path).await {
                Ok(()) => run_statement(conn, &st.sql, opts.row_limit, cancel).await,
                Err(e) => Err(e),
            };
            refuse_infile(conn);
            r
        } else {
            if let Some(s) = super::ops::Saved::before(conn, &st.sql).await {
                saved = Some(s);
            }
            run_within(conn, timeout, &st.sql, opts.row_limit, cancel).await
        };
        outcome.duration = started.elapsed();
        match res {
            Ok((sets, affected, last_id, warnings, info, transfer)) => {
                outcome.transfer = transfer;
                if warnings > 0 {
                    outcome.warning_list = fetch_warnings(conn).await.unwrap_or_default();
                }
                outcome.result_sets = sets;
                outcome.affected_rows = affected;
                outcome.last_insert_id = last_id;
                outcome.warnings = warnings;
                outcome.info = info;
            }
            Err(e) => {
                outcome.error_code = e.server_code();
                outcome.error = Some(if cancel.is_cancelled() && e.server_code() == Some(1317) {
                    "Query cancelled by user".to_string()
                } else {
                    e.to_string()
                });
                let lost = e.is_connection_lost();
                // Put the old definition back when its replacement failed.
                if let Some(s) = saved.take_if(|s| s.is_replaced_by(&outcome.sql)) {
                    let note = match s.restore(conn).await {
                        Ok(()) => "The previous definition was restored.".to_string(),
                        Err(e) => format!("The previous definition could not be restored: {e}"),
                    };
                    outcome.error = outcome.error.map(|m| format!("{m}\n{note}"));
                }
                out.push(outcome);
                on_progress(idx + 1, total);
                if opts.stop_on_error || lost {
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

/// Fetch `SHOW WARNINGS` after a statement.
pub async fn fetch_warnings(conn: &mut Conn) -> Result<Vec<(String, u32, String)>> {
    let rows: Vec<(String, u32, String)> = conn.query("SHOW WARNINGS").await?;
    Ok(rows)
}

/// Current default database of a connection.
pub async fn current_database(conn: &mut Conn) -> Result<Option<String>> {
    let db: Option<Option<String>> = conn.query_first("SELECT DATABASE()").await?;
    Ok(db.flatten())
}

/// `USE db`
pub async fn use_database(conn: &mut Conn, db: &str) -> Result<()> {
    conn.query_drop(format!("USE {}", crate::sql::quote_ident(db))).await?;
    Ok(())
}

/// `EXPLAIN` a statement and return the plan as a result set.
pub async fn explain(conn: &mut Conn, sql: &str) -> Result<ResultSet> {
    check_explained(conn, sql).await?;
    let (mut sets, ..) = run_statement(conn, &format!("EXPLAIN {sql}"), 0, &CancelToken::new()).await?;
    Ok(sets.pop().unwrap_or_default())
}

/// `EXPLAIN FORMAT=JSON` text (MySQL 5.6+, MariaDB 10.1+).
pub async fn explain_json(conn: &mut Conn, sql: &str) -> Result<String> {
    check_explained(conn, sql).await?;
    let row: Option<String> = conn.query_first(format!("EXPLAIN FORMAT=JSON {sql}")).await?;
    row.ok_or_else(|| Error::invalid("EXPLAIN returned no plan"))
}

// ---------------------------------------------------------------------------
// Query profiler
// ---------------------------------------------------------------------------

/// One table of the profiler tab.
#[derive(Debug, Clone, Default)]
pub struct ProfileSection {
    pub title: String,
    /// Shown under the title, e.g. why the section is empty.
    pub note: String,
    pub table: ResultSet,
}

impl ProfileSection {
    pub fn note(title: &str, note: impl Into<String>) -> Self {
        Self { title: title.into(), note: note.into(), table: ResultSet::default() }
    }

    /// A section of text cells.
    pub fn table(title: &str, headers: &[&str], rows: Vec<Vec<String>>) -> Self {
        let column = |name: &&str| ColumnMeta {
            name: name.to_string(),
            org_name: String::new(),
            table: String::new(),
            org_table: String::new(),
            schema: String::new(),
            type_name: String::new(),
            numeric: false,
            binary: false,
            primary_key: false,
            not_null: false,
            auto_increment: false,
            unsigned: false,
        };
        let total_rows = rows.len() as u64;
        let rows = rows.into_iter().map(|r| r.into_iter().map(Cell::Text).collect()).collect();
        let table = ResultSet { columns: headers.iter().map(column).collect(), rows, truncated: false, total_rows };
        Self { title: title.into(), note: String::new(), table }
    }

    fn result(title: &str, result: Result<ResultSet>) -> Self {
        match result {
            Ok(table) => Self { title: title.into(), note: String::new(), table },
            Err(e) => Self::note(title, e.to_string()),
        }
    }
}

/// Status counters before the profiled statement.
pub struct ProfileStart {
    profiling: bool,
    session: Vec<(String, String)>,
    global: Vec<(String, String)>,
}

async fn status(conn: &mut Conn, sql: &str) -> Vec<(String, String)> {
    conn.query(sql).await.unwrap_or_default()
}

const SESSION_STATUS: &str = "SHOW SESSION STATUS";
const GLOBAL_STATUS: &str = "SHOW GLOBAL STATUS LIKE 'Innodb\\_%'";

/// Switch profiling on and note the status counters. Run the statement next,
/// then [`profile_finish`].
pub async fn profile_start(conn: &mut Conn) -> ProfileStart {
    let profiling = conn.query_drop("SET SESSION profiling = 1").await.is_ok();
    let global = status(conn, GLOBAL_STATUS).await;
    let session = status(conn, SESSION_STATUS).await;
    ProfileStart { profiling, session, global }
}

/// Counters that show the current value rather than a running total.
fn point_in_time(name: &str) -> bool {
    name.starts_with("Qcache_") || name.starts_with("Last_query_") || name.starts_with("Threads_")
}

/// The counters that differ, as `[name, before, after, change]`. Global and
/// point-in-time values are marked.
pub fn status_changes(before: &[(String, String)], after: &[(String, String)], global: bool) -> Vec<Vec<String>> {
    let old: std::collections::HashMap<&str, &str> = before.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let mut out = Vec::new();
    for (name, now) in after {
        let was = old.get(name.as_str()).copied().unwrap_or("");
        // The profiler's own statements.
        if was == now || matches!(name.as_str(), "Com_show_status" | "Com_set_option" | "Com_show_profile") {
            continue;
        }
        let change = match (was.parse::<f64>(), now.parse::<f64>()) {
            _ if point_in_time(name) => now.clone(),
            (Ok(a), Ok(b)) => (b - a).to_string(),
            _ => String::new(),
        };
        let mark = if global {
            " (global)"
        } else if point_in_time(name) {
            " (current value)"
        } else {
            ""
        };
        out.push(vec![format!("{name}{mark}"), was.to_string(), now.clone(), change]);
    }
    out
}

/// `SHOW PROFILE` rows summed by state, the longest first, as
/// `[state, seconds, percent]`.
pub fn profile_by_state(rows: &[(String, f64)]) -> Vec<Vec<String>> {
    let mut sums: Vec<(&str, f64)> = Vec::new();
    for (state, secs) in rows {
        match sums.iter_mut().find(|s| s.0 == state) {
            Some(s) => s.1 += secs,
            None => sums.push((state, *secs)),
        }
    }
    sums.sort_by(|a, b| b.1.total_cmp(&a.1));
    let total: f64 = sums.iter().map(|s| s.1).sum();
    sums.iter()
        .map(|(state, secs)| {
            let pct = if total > 0.0 { secs * 100.0 / total } else { 0.0 };
            vec![state.to_string(), format!("{secs:.6}"), format!("{pct:.1}")]
        })
        .collect()
}

/// `EXPLAIN` and the optimizer's rewritten statement.
pub async fn explain_sections(conn: &mut Conn, sql: &str) -> Vec<ProfileSection> {
    if let Err(e) = check_explained(conn, sql).await {
        return vec![ProfileSection::note("EXPLAIN Result", e.to_string())];
    }
    // MySQL 8 dropped EXTENDED, older servers and MariaDB need it for the note.
    let explained = match run_statement(conn, &format!("EXPLAIN EXTENDED {sql}"), 0, &CancelToken::new()).await {
        Ok(r) => Ok(r),
        Err(_) => run_statement(conn, &format!("EXPLAIN {sql}"), 0, &CancelToken::new()).await,
    };
    match explained {
        Err(e) => vec![ProfileSection::note("EXPLAIN Result", e.to_string())],
        Ok((mut sets, ..)) => {
            let notes = fetch_warnings(conn).await.unwrap_or_default();
            let notes = notes.into_iter().map(|(level, code, text)| vec![level, code.to_string(), text]).collect();
            vec![
                ProfileSection::result("EXPLAIN Result", Ok(sets.pop().unwrap_or_default())),
                ProfileSection::table("EXPLAIN EXTENDED Information", &["Level", "Code", "Message"], notes),
            ]
        }
    }
}

/// Collect the profile of the statement that ran after [`profile_start`].
pub async fn profile_finish(conn: &mut Conn, sql: &str, start: ProfileStart) -> Vec<ProfileSection> {
    // SHOW PROFILE first: it reports the last statement.
    let states: Result<Vec<(String, String)>> = conn.query("SHOW PROFILE").await.map_err(Error::from);
    let session = status(conn, SESSION_STATUS).await;
    let global = status(conn, GLOBAL_STATUS).await;
    if start.profiling {
        let _ = conn.query_drop("SET SESSION profiling = 0").await;
    }
    let mut changes = status_changes(&start.session, &session, false);
    changes.extend(status_changes(&start.global, &global, true));
    let mut out = explain_sections(conn, sql).await;
    out.push(ProfileSection::table(
        "Change of status variables due to execution of the query",
        &["Variable", "Before", "After", "Change"],
        changes,
    ));
    const TITLE: &str = "SHOW PROFILE Result";
    out.push(match states {
        Ok(rows) if start.profiling => {
            let rows: Vec<(String, f64)> = rows.into_iter().map(|(s, d)| (s, d.parse().unwrap_or(0.0))).collect();
            ProfileSection::table(TITLE, &["State", "Seconds", "%"], profile_by_state(&rows))
        }
        Ok(_) => ProfileSection::note(TITLE, "This server does not support query profiling."),
        Err(e) => ProfileSection::note(TITLE, e.to_string()),
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn states_are_summed_and_sorted() {
        let rows = [("a".to_string(), 0.1), ("b".to_string(), 0.5), ("a".to_string(), 0.6)];
        let out = profile_by_state(&rows);
        assert_eq!(out[0], ["a", "0.700000", "58.3"]);
        assert_eq!(out[1][0], "b");
    }

    #[test]
    fn only_changed_counters_are_listed() {
        let k = |a: &str, b: &str| (a.to_string(), b.to_string());
        let out = status_changes(&[k("Sort_rows", "1"), k("X", "5")], &[k("Sort_rows", "4"), k("X", "5")], false);
        assert_eq!(out, vec![vec!["Sort_rows", "1", "4", "3"]]);
    }
}
