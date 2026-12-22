//! Execution of user SQL scripts.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use mysql_async::prelude::*;
use mysql_async::Conn;
use serde::{Deserialize, Serialize};

use super::value::{Cell, ColumnMeta};
use crate::sql::classify::is_read_only;
use crate::sql::split_statements;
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
}

impl StatementOutcome {
    pub fn ok(&self) -> bool {
        self.error.is_none()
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

/// Run one statement with the text protocol and collect all result sets.
pub async fn run_statement(
    conn: &mut Conn,
    sql: &str,
    row_limit: usize,
    cancel: &CancelToken,
) -> Result<(Vec<ResultSet>, u64, Option<u64>, u16, String)> {
    let mut result = conn.query_iter(sql).await?;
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
    Ok((sets, affected, last_id, warnings, info))
}

/// Execute every statement of `script` in order on `conn`.
///
/// `on_progress` is called after each statement with `(done, total)`.
pub async fn execute_script(
    conn: &mut Conn,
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
        };
        let res = if opts.read_only && !is_read_only(&st.sql) {
            Err(Error::invalid("This connection is read-only: only SELECT, SHOW, DESCRIBE and EXPLAIN are allowed"))
        } else {
            if let Some(s) = super::ops::Saved::before(conn, &st.sql).await {
                saved = Some(s);
            }
            run_statement(conn, &st.sql, opts.row_limit, cancel).await
        };
        outcome.duration = started.elapsed();
        match res {
            Ok((sets, affected, last_id, warnings, info)) => {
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
    let (mut sets, ..) = run_statement(conn, &format!("EXPLAIN {sql}"), 0, &CancelToken::new()).await?;
    Ok(sets.pop().unwrap_or_default())
}

/// `EXPLAIN FORMAT=JSON` text (MySQL 5.6+, MariaDB 10.1+).
pub async fn explain_json(conn: &mut Conn, sql: &str) -> Result<String> {
    let row: Option<String> = conn.query_first(format!("EXPLAIN FORMAT=JSON {sql}")).await?;
    row.ok_or_else(|| Error::invalid("EXPLAIN returned no plan"))
}
