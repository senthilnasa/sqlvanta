//! Data synchronisation of several tables: the job (which can be saved to a
//! file) and the runner that compares, writes and logs.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::data::{self, exec, fetch, Range, RowDiff, RowState, Side, TablePlan, TableSpec};
use crate::db::{CancelToken, Cell};
use crate::engine::{Connection, Dialect, Session};
use crate::{Error, Result};

/// One end of a job: a saved connection (by name) and a database on it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct JobEnd {
    pub connection: String,
    pub database: String,
}

/// A data synchronisation, as saved to a job file. It holds no passwords.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SyncJob {
    pub source: JobEnd,
    pub target: JobEnd,
    /// Tables in the order they are synchronised.
    pub tables: Vec<TableSpec>,
    /// Also every other table of the source, including tables added later.
    pub all_tables: bool,
    /// Copy rows that exist only in the target back to the source. When a row
    /// differs, the source wins.
    pub two_way: bool,
    /// One-way: delete rows that exist only in the target.
    pub delete_extra: bool,
    /// Source rows per checksummed range.
    pub chunk_rows: usize,
    /// Write to the databases.
    pub execute: bool,
    /// Also (or only) write the statements to this file.
    pub script: Option<PathBuf>,
    /// Log of what was done.
    pub log: Option<PathBuf>,
    /// One transaction per table.
    pub transaction: bool,
    pub stop_on_error: bool,
    pub disable_fk_checks: bool,
}

impl Default for SyncJob {
    fn default() -> Self {
        Self {
            source: JobEnd::default(),
            target: JobEnd::default(),
            tables: Vec::new(),
            all_tables: false,
            two_way: false,
            delete_extra: false,
            chunk_rows: 1000,
            execute: true,
            script: None,
            log: None,
            transaction: true,
            stop_on_error: true,
            disable_fk_checks: true,
        }
    }
}

impl SyncJob {
    pub fn load(path: &Path) -> Result<SyncJob> {
        let text = std::fs::read_to_string(path)?;
        serde_json::from_str(&text).map_err(|e| Error::invalid(format!("Not a data synchronisation job file: {e}")))
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        Ok(std::fs::write(path, serde_json::to_string_pretty(self)?)?)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TableResult {
    pub table: String,
    pub source_rows: u64,
    pub same: u64,
    /// Rows written (or, without `execute`, to be written) to the target.
    pub inserted: u64,
    pub updated: u64,
    pub deleted: u64,
    /// Two-way: rows copied to the source.
    pub to_source: u64,
    pub errors: Vec<String>,
    pub rolled_back: bool,
    pub note: String,
}

impl TableResult {
    pub fn is_identical(&self) -> bool {
        self.inserted + self.updated + self.deleted + self.to_source == 0 && self.errors.is_empty()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncReport {
    pub tables: Vec<TableResult>,
    pub cancelled: bool,
    /// Warnings not tied to a table.
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct SyncProgress {
    pub done: usize,
    pub total: usize,
    pub table: String,
    pub rows: u64,
}

/// Start, commit and roll back on each dialect.
pub(crate) fn transaction_sql(d: Dialect) -> (&'static str, &'static str, &'static str) {
    match d {
        Dialect::MySql => ("START TRANSACTION", "COMMIT", "ROLLBACK"),
        Dialect::SqlServer => ("BEGIN TRANSACTION", "COMMIT TRANSACTION", "ROLLBACK TRANSACTION"),
        // `BEGIN` alone opens a PL/SQL block in Oracle.
        Dialect::Oracle => ("SET TRANSACTION READ WRITE", "COMMIT", "ROLLBACK"),
        _ => ("BEGIN", "COMMIT", "ROLLBACK"),
    }
}

fn fk_off(d: Dialect) -> Option<&'static str> {
    match d {
        Dialect::MySql => Some("SET FOREIGN_KEY_CHECKS = 0"),
        Dialect::Sqlite => Some("PRAGMA foreign_keys = OFF"),
        _ => None,
    }
}

/// Largest statement to send: below the server's packet limit on MySQL.
pub async fn max_statement_bytes(conn: &mut Connection) -> usize {
    const DEFAULT: usize = 1 << 20;
    if conn.dialect() != Dialect::MySql {
        return DEFAULT;
    }
    match fetch(conn, "SELECT @@max_allowed_packet").await {
        Ok(rs) => rs
            .rows
            .first()
            .and_then(|r| r[0].display().parse::<usize>().ok())
            .map_or(DEFAULT, |n| n.saturating_sub(4096).clamp(1024, DEFAULT)),
        Err(_) => DEFAULT,
    }
}

struct Files {
    script: Option<BufWriter<File>>,
    /// Two-way scripts keep the source's statements apart.
    source_script: Option<BufWriter<File>>,
    log: Option<BufWriter<File>>,
}

impl Files {
    fn open(job: &SyncJob, dialect: Dialect) -> Result<Files> {
        let create = |p: &Path| -> Result<BufWriter<File>> {
            File::create(p).map(BufWriter::new).map_err(|e| Error::invalid(format!("Cannot write {}: {e}", p.display())))
        };
        let preamble = |w: &mut BufWriter<File>, what: &str| -> Result<()> {
            writeln!(w, "-- SQLvanta data synchronisation: run on the {}", crate::sql::comment_text(what))?;
            if dialect == Dialect::MySql {
                writeln!(w, "SET time_zone = '+00:00';\nSET NAMES utf8mb4;\n{};", crate::sql::BACKSLASH_ESCAPES_ON)?;
            }
            if let (true, Some(sql)) = (job.disable_fk_checks, fk_off(dialect)) {
                writeln!(w, "{sql};")?;
            }
            Ok(())
        };
        let mut files = Files { script: None, source_script: None, log: None };
        if let Some(p) = &job.script {
            let mut w = create(p)?;
            preamble(&mut w, &format!("target ({} / {})", job.target.connection, job.target.database))?;
            files.script = Some(w);
            if job.two_way {
                let mut w = create(&p.with_extension("source.sql"))?;
                preamble(&mut w, &format!("source ({} / {})", job.source.connection, job.source.database))?;
                files.source_script = Some(w);
            }
        }
        if let Some(p) = &job.log {
            files.log = Some(create(p)?);
        }
        Ok(files)
    }

    fn log(&mut self, line: &str) {
        if let Some(w) = &mut self.log {
            let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
            let _ = writeln!(w, "{now}  {line}");
        }
    }

    fn script(&mut self, side: Side, sql: &str) -> Result<()> {
        let w = match side {
            Side::Target => &mut self.script,
            Side::Source => &mut self.source_script,
        };
        if let Some(w) = w {
            writeln!(w, "{}", crate::engine::oracle::script::terminated(sql))?;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        for w in [&mut self.script, &mut self.source_script, &mut self.log].into_iter().flatten() {
            w.flush()?;
        }
        Ok(())
    }
}

enum Op {
    Delete,
    Update,
    Insert,
}

struct Runner<'a> {
    job: &'a SyncJob,
    source: Connection,
    target: Connection,
    files: Files,
    max_bytes: usize,
}

impl Runner<'_> {
    /// Write one statement to the script and the database. A failed batch is
    /// retried row by row so that one bad row does not lose the others.
    async fn send(&mut self, side: Side, sql: &str, rows: u64, op: Op, result: &mut TableResult) -> Result<bool> {
        self.files.script(side, sql)?;
        let ok = if self.job.execute {
            let conn = match side {
                Side::Source => &mut self.source,
                Side::Target => &mut self.target,
            };
            match exec(conn, sql).await {
                Ok(_) => {
                    self.files.log(sql);
                    true
                }
                Err(e) => {
                    self.files.log(&format!("ERROR {e} -- {sql}"));
                    let short: String = sql.chars().take(200).collect();
                    result.errors.push(format!("{e} -- {short}"));
                    false
                }
            }
        } else {
            true
        };
        if ok {
            match (side, op) {
                (Side::Source, _) => result.to_source += rows,
                (_, Op::Delete) => result.deleted += rows,
                (_, Op::Update) => result.updated += rows,
                (_, Op::Insert) => result.inserted += rows,
            }
        }
        Ok(ok)
    }

    /// Write what one range found. Deletes first (frees unique values).
    async fn write(&mut self, plan: &TablePlan, rows: &[RowDiff], result: &mut TableResult) -> Result<bool> {
        let stop = self.job.stop_on_error || (self.job.execute && self.job.transaction);
        let deletes = self.job.delete_extra && !self.job.two_way && plan.where_clause.is_empty();
        let of = |state: RowState| rows.iter().filter(move |r| r.state == state);
        if deletes {
            let extra: Vec<&Vec<Cell>> = of(RowState::OnlyTarget).filter_map(|r| r.target.as_ref()).collect();
            for (sql, n) in plan.deletes(Side::Target, &extra, self.max_bytes) {
                if !self.send(Side::Target, &sql, n, Op::Delete, result).await? && stop {
                    return Ok(false);
                }
            }
        }
        for r in of(RowState::Different) {
            if let Some(sql) = r.source.as_ref().and_then(|s| plan.update(Side::Target, s)) {
                if !self.send(Side::Target, &sql, 1, Op::Update, result).await? && stop {
                    return Ok(false);
                }
            }
        }
        let mut inserts = vec![(Side::Target, of(RowState::OnlySource).filter_map(|r| r.source.as_ref()).collect::<Vec<_>>())];
        if self.job.two_way {
            inserts.push((Side::Source, of(RowState::OnlyTarget).filter_map(|r| r.target.as_ref()).collect()));
        }
        for (side, new) in inserts {
            for (i, (sql, n)) in plan.inserts(side, &new, self.max_bytes).into_iter().enumerate() {
                if stop || n == 1 {
                    if !self.send(side, &sql, n, Op::Insert, result).await? && stop {
                        return Ok(false);
                    }
                    continue;
                }
                let errors = result.errors.len();
                if !self.send(side, &sql, n, Op::Insert, result).await? {
                    result.errors.truncate(errors);
                    // The batches are filled in order, so find this one's rows.
                    let before: usize = plan.inserts(side, &new, self.max_bytes).iter().take(i).map(|b| b.1 as usize).sum();
                    for row in &new[before..before + n as usize] {
                        for (one, _) in plan.inserts(side, &[row], self.max_bytes) {
                            self.send(side, &one, 1, Op::Insert, result).await?;
                        }
                    }
                }
            }
        }
        Ok(true)
    }

    async fn table(&mut self, spec: &TableSpec, cancel: &CancelToken, progress: &mut (dyn FnMut(u64) + Send)) -> Result<TableResult> {
        let mut result = TableResult { table: spec.table.clone(), ..Default::default() };
        if self.job.two_way && !spec.where_clause.trim().is_empty() {
            return Err(Error::invalid("A WHERE condition can only be used with one-way synchronisation"));
        }
        let plan = TablePlan::load(&mut self.source, &self.job.source.database, &mut self.target, &self.job.target.database, spec).await?;
        if !plan.skipped.is_empty() {
            result.note = format!("Columns on one side only: {}", plan.skipped.join(", "));
        }
        let (begin, commit, rollback) = transaction_sql(plan.dialect);
        let transaction = self.job.execute && self.job.transaction;
        if transaction {
            exec(&mut self.target, begin).await?;
            if self.job.two_way {
                exec(&mut self.source, begin).await?;
            }
        }
        let mut range = Range::default();
        let mut outcome: Result<bool> = Ok(true);
        while !cancel.is_cancelled() {
            outcome = async {
                range.upto = plan.next_bound(&mut self.source, &range.after, self.job.chunk_rows).await?;
                let chunk = plan.chunk(&mut self.source, &mut self.target, &range, true, false).await?;
                result.source_rows += chunk.source_rows;
                result.same += chunk.same;
                self.write(&plan, &chunk.rows, &mut result).await
            }
            .await;
            progress(result.source_rows);
            if !matches!(outcome, Ok(true)) {
                break;
            }
            match range.upto.take() {
                Some(bound) => range.after = Some(bound),
                None => break,
            }
        }
        if transaction {
            let good = matches!(outcome, Ok(true)) && result.errors.is_empty() && !cancel.is_cancelled();
            let end = if good { commit } else { rollback };
            let ended = exec(&mut self.target, end).await;
            if self.job.two_way {
                exec(&mut self.source, end).await?;
            }
            ended?;
            if !good {
                result.rolled_back = true;
                (result.inserted, result.updated, result.deleted, result.to_source) = (0, 0, 0, 0);
            }
        }
        outcome?;
        Ok(result)
    }
}

/// The tables a job synchronises: the listed ones in their order, then (with
/// `all_tables`) the other tables of the source.
pub fn job_tables(job: &SyncJob, source_tables: &[String]) -> Vec<TableSpec> {
    let mut out = job.tables.clone();
    if job.all_tables {
        for t in source_tables {
            if !out.iter().any(|s| &s.table == t) {
                out.push(TableSpec { table: t.clone(), ..Default::default() });
            }
        }
    }
    out
}

/// Run a job between two connected servers of the same engine.
pub async fn run(
    source: &Session,
    target: &Session,
    job: &SyncJob,
    cancel: &CancelToken,
    mut progress: impl FnMut(SyncProgress) + Send,
) -> Result<SyncReport> {
    if source.dialect() != target.dialect() {
        return Err(Error::invalid("Source and target must be the same kind of server"));
    }
    if job.execute {
        if target.profile().read_only {
            return Err(Error::invalid("The target connection is read-only"));
        }
        if job.two_way && source.profile().read_only {
            return Err(Error::invalid("The source connection is read-only, so two-way synchronisation cannot write to it"));
        }
    }
    let mut src = source.dedicated(0).await?;
    let mut dst = target.dedicated(0).await?;
    data::prepare(&mut src).await?;
    data::prepare(&mut dst).await?;
    src.backslash_escapes().await?;
    dst.backslash_escapes().await?;
    if job.disable_fk_checks {
        if let Some(sql) = fk_off(target.dialect()) {
            exec(&mut dst, sql).await?;
            if job.two_way {
                exec(&mut src, sql).await?;
            }
        }
    }
    let names = |o: crate::db::meta::DbObjects| o.tables.into_iter().map(|t| t.name).collect::<Vec<_>>();
    let source_tables = names(src.list_objects(&job.source.database).await?);
    let target_tables = names(dst.list_objects(&job.target.database).await?);
    let specs = job_tables(job, &source_tables);
    let max_bytes = max_statement_bytes(&mut dst).await;
    let mut runner = Runner { job, source: src, target: dst, files: Files::open(job, source.dialect())?, max_bytes };
    runner.files.log(&format!(
        "{} {} / {} -> {} / {}",
        if job.two_way { "Two-way" } else { "One-way" },
        job.source.connection,
        job.source.database,
        job.target.connection,
        job.target.database
    ));
    let mut report = SyncReport::default();
    for (i, spec) in specs.iter().enumerate() {
        if cancel.is_cancelled() {
            break;
        }
        let total = specs.len();
        let at = |rows| SyncProgress { done: i, total, table: spec.table.clone(), rows };
        progress(at(0));
        let result = if !target_tables.contains(&spec.table) || !source_tables.contains(&spec.table) {
            let side = if source_tables.contains(&spec.table) { "target" } else { "source" };
            TableResult { table: spec.table.clone(), note: format!("Skipped: no such table in the {side}"), ..Default::default() }
        } else {
            runner.table(spec, cancel, &mut |rows| progress(at(rows))).await.unwrap_or_else(|e| TableResult {
                table: spec.table.clone(),
                errors: vec![e.to_string()],
                ..Default::default()
            })
        };
        runner.files.log(&format!(
            "{}: {} inserted, {} updated, {} deleted, {} copied to source, {} same{}{} {}",
            result.table,
            result.inserted,
            result.updated,
            result.deleted,
            result.to_source,
            result.same,
            if result.rolled_back { ", ROLLED BACK" } else { "" },
            if job.execute { "" } else { " (not executed)" },
            result.errors.first().cloned().unwrap_or_default()
        ));
        let failed = !result.errors.is_empty();
        report.tables.push(result);
        if failed && job.stop_on_error {
            break;
        }
    }
    report.cancelled = cancel.is_cancelled();
    if report.cancelled {
        runner.files.log("Stopped by the user");
    }
    runner.files.flush()?;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn job_file_round_trip_and_all_tables() {
        let dir = tempfile::tempdir().unwrap();
        let job = SyncJob {
            tables: vec![TableSpec { table: "b".into(), where_clause: "x=1".into(), ..Default::default() }],
            all_tables: true,
            ..Default::default()
        };
        let p = dir.path().join("job.json");
        job.save(&p).unwrap();
        assert_eq!(SyncJob::load(&p).unwrap(), job);
        let names: Vec<String> = job_tables(&job, &["a".into(), "b".into(), "new".into()]).into_iter().map(|s| s.table).collect();
        assert_eq!(names, ["b", "a", "new"]);
        std::fs::write(&p, "not json").unwrap();
        assert!(SyncJob::load(&p).is_err());
    }
}
