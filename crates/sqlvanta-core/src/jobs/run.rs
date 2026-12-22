//! Running a job: connect, do the work, keep a log with timings, send the
//! mail. Used by the application and by `sqlvanta-cli job run`.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use chrono::{Local, Utc};
use mysql_async::prelude::*;

use super::*;
use crate::backup::{self, is_system_database};
use crate::compare::data::{compare_table, DataApplyOptions, DataCompareOptions, DataDiff, DataOp, DataStatement};
use crate::compare::schema::{compare_schemas, DiffStatus, SyncOptions};
use crate::db::{CancelToken, ExecOptions, ResultSet};
use crate::engine::Session;
use crate::io::export::{export_result, ExportFormat, ExportOptions};
use crate::io::import::import;
use crate::mail::{self, Attachment, Mail};
use crate::schedule::{job_slug, prune_old_backups};
use crate::sql::{qualified, quote_ident};

#[derive(Default)]
pub struct RunOptions {
    /// Connections that are open already, by lower-case connection name.
    pub sessions: HashMap<String, Arc<Session>>,
    /// Log to this file instead of the job's.
    pub log_file: Option<PathBuf>,
    pub cancel: CancelToken,
    /// Also print the log to standard error.
    pub echo: bool,
}

#[derive(Debug, Default)]
pub struct RunReport {
    pub ok: bool,
    /// One line, for the job list.
    pub summary: String,
    pub lines: Vec<String>,
    /// Files written (backups, scripts).
    pub files: Vec<PathBuf>,
    pub log_file: PathBuf,
    /// Result sets of a report job, as mailed.
    pub html: String,
    pub attachments: Vec<Attachment>,
}

struct Run<'a> {
    data_dir: &'a Path,
    abort: bool,
    opts: RunOptions,
    log: Option<std::fs::File>,
    report: RunReport,
    errors: usize,
}

impl Run<'_> {
    fn log(&mut self, text: impl AsRef<str>) {
        let line = format!("{}  {}", Local::now().format("%Y-%m-%d %H:%M:%S"), text.as_ref());
        if let Some(f) = &mut self.log {
            let _ = writeln!(f, "{line}");
        }
        if self.opts.echo {
            eprintln!("{line}");
        }
        self.report.lines.push(line);
    }

    fn error(&mut self, text: impl AsRef<str>) {
        self.errors += 1;
        self.log(format!("ERROR: {}", text.as_ref()));
    }

    /// Whether to leave the remaining items undone.
    fn stop(&self) -> bool {
        self.opts.cancel.is_cancelled() || (self.abort && self.errors > 0)
    }

    async fn connect(&mut self, endpoint: &Endpoint) -> Result<Arc<Session>> {
        if let Some(s) = self.opts.sessions.get(&endpoint.connection.to_lowercase()) {
            return Ok(s.clone());
        }
        let r = resolve(self.data_dir, endpoint)?;
        let target = r.profile.display_target();
        let started = Instant::now();
        let password = r.password.as_deref().map(String::as_str);
        let ssh = r.ssh.as_deref().map(String::as_str);
        let session = Arc::new(
            Session::connect_with_ssh(r.profile, password, ssh)
                .await
                .map_err(|e| Error::invalid(format!("Cannot connect to {target}: {e}")))?,
        );
        self.log(format!("Connected to {target} in {:.1}s", started.elapsed().as_secs_f32()));
        self.opts.sessions.insert(endpoint.connection.to_lowercase(), session.clone());
        Ok(session)
    }
}

/// Run `job` now. Problems are part of the report, never a panic or an `Err`.
pub async fn run(job: &Job, data_dir: &Path, opts: RunOptions) -> RunReport {
    let log_file = opts.log_file.clone().unwrap_or_else(|| job.log_path(data_dir));
    let log = log_file
        .parent()
        .map(std::fs::create_dir_all)
        .transpose()
        .and_then(|_| std::fs::OpenOptions::new().create(true).append(true).open(&log_file));
    let mut run = Run { data_dir, abort: job.abort_on_error, opts, log: None, report: RunReport::default(), errors: 0 };
    match log {
        Ok(f) => run.log = Some(f),
        Err(e) => run.error(format!("Cannot write the log {}: {e}", log_file.display())),
    }
    run.report.log_file = log_file;
    let started = Instant::now();
    run.log(format!("Job '{}' ({}) started", job.name, job.task.label()));

    let outcome = match job.validate() {
        Err(e) => Err(e),
        Ok(()) => match &job.task {
            Task::Backup(t) => backup_task(&mut run, &job.name, t).await,
            Task::DataSync(t) => data_sync(&mut run, t).await,
            Task::SchemaSync(t) => schema_sync(&mut run, t).await,
            Task::Import(t) => import_task(&mut run, t).await,
            Task::Query(t) => query_task(&mut run, t).await,
        },
    };
    if let Err(e) = outcome {
        run.error(e.to_string());
    }
    if run.opts.cancel.is_cancelled() {
        run.error("Stopped");
    }
    let secs = started.elapsed().as_secs_f32();
    let summary = match run.errors {
        0 => format!("OK in {secs:.1}s"),
        n => {
            let first = run.report.lines.iter().find_map(|l| l.split_once("ERROR: ").map(|x| x.1.to_string())).unwrap_or_default();
            format!("Failed ({n} error{}): {first}", if n == 1 { "" } else { "s" })
        }
    };
    run.log(format!("Job '{}' finished: {summary}", job.name));
    run.report.ok = run.errors == 0;
    run.report.summary = summary;

    if job.mail.wants(!run.report.ok) {
        match send_report(job, &run.report).await {
            Ok(()) => run.log(format!("Mail sent to {}", job.mail.to)),
            Err(e) => {
                run.error(format!("The mail was not sent: {e}"));
                run.report.ok = false;
                run.report.summary = format!("{} (mail not sent)", run.report.summary);
            }
        }
    }
    run.report
}

/// Run a saved job file and record the outcome beside it.
pub async fn run_file(path: &Path, data_dir: &Path, opts: RunOptions) -> Result<RunReport> {
    let job = load(path)?;
    let started = Utc::now();
    // Record the start first, so that the application does not start it twice.
    let _ = save_state(path, &JobState { last_run: Some(started), ok: true, last_status: "Running".into() });
    let report = run(&job, data_dir, opts).await;
    save_state(path, &JobState { last_run: Some(started), ok: report.ok, last_status: report.summary.clone() })?;
    Ok(report)
}

/// The SMTP password: environment variable, then the credential store.
pub fn mail_password(s: &mail::MailSettings) -> Result<Option<zeroize::Zeroizing<String>>> {
    if s.user.is_empty() {
        return Ok(None);
    }
    let named = s.password_env.trim();
    if !named.is_empty() {
        return std::env::var(named)
            .map(|v| Some(zeroize::Zeroizing::new(v)))
            .map_err(|_| Error::invalid(format!("The environment variable {named} is not set")));
    }
    secret::get(&s.secret_key())
}

async fn send_report(job: &Job, report: &RunReport) -> Result<()> {
    let password = mail_password(&job.mail)?;
    let fallback = format!("SQLvanta: {} {}", job.name, if report.ok { "succeeded" } else { "failed" });
    let mail = Mail {
        subject: job.mail.full_subject(&fallback),
        text: format!("{}\n\n{}\n", report.summary, report.lines.join("\n")),
        html: (!report.html.is_empty())
            .then(|| format!("<!DOCTYPE html><html><body><p>{}</p>{}</body></html>", escape_html(&report.summary), report.html)),
        attachments: report.attachments.clone(),
    };
    mail::send(&job.mail, password.as_deref().map(String::as_str), &mail).await
}

async fn backup_task(run: &mut Run<'_>, name: &str, t: &BackupTask) -> Result<()> {
    let session = run.connect(&t.source).await?;
    let my = backup::mysql_session(&session)?;
    let mut conn = my.conn().await?;
    let on_server: Vec<String> = crate::db::meta::list_databases(&mut conn).await?.into_iter().map(|d| d.name).collect();
    drop(conn);
    let mut databases = Vec::new();
    for d in t.databases.pick(&on_server) {
        if on_server.contains(&d) {
            databases.push(d);
        } else {
            run.error(format!("Database '{d}' does not exist"));
        }
    }
    if run.stop() {
        return Ok(());
    }
    let mut options = t.options.clone();
    options.databases = databases;
    options.abort_on_error = run.abort;
    if options.drop_database && options.databases.iter().any(|d| is_system_database(d)) {
        return Err(Error::invalid("\"Drop database\" cannot be used with system databases"));
    }
    std::fs::create_dir_all(&t.output_dir).map_err(|e| Error::invalid(format!("Cannot create {}: {e}", t.output_dir.display())))?;
    let ext = if options.zip {
        ".zip"
    } else if options.gzip {
        ".sql.gz"
    } else {
        ".sql"
    };
    let mut stem = job_slug(name);
    // With one file per object in a folder, the dump stamps folder and files.
    if options.timestamp && !(options.file_per_object && !options.zip) {
        stem = format!("{stem}_{}", Local::now().format("%Y%m%d_%H%M%S"));
        options.timestamp = false;
    }
    let path = t.output_dir.join(format!("{stem}{ext}"));
    run.log(format!("Backing up {}", options.databases.join(", ")));
    let mut current = String::new();
    let mut objects = Vec::new();
    let stats = backup::dump_to_file(
        my,
        &options,
        &path,
        &mut |p| {
            let now = format!("{}.{}", p.database, p.object);
            if !p.object.is_empty() && now != current {
                objects.push((Instant::now(), now.clone()));
                current = now;
            }
        },
        &run.opts.cancel,
    )
    .await?;
    let ends: Vec<Instant> = objects.iter().skip(1).map(|o| o.0).chain([Instant::now()]).collect();
    for ((start, object), end) in objects.iter().zip(ends) {
        run.log(format!("  {object} ({:.2}s)", end.duration_since(*start).as_secs_f32()));
    }
    for w in &stats.warnings {
        if w.contains("skipped") {
            run.error(w);
        } else {
            run.log(format!("Warning: {w}"));
        }
    }
    run.log(format!(
        "Wrote {} ({} database(s), {} tables, {} rows, {} views, {} routines, {} triggers, {} events, {} bytes)",
        stats.path.display(),
        stats.databases,
        stats.tables,
        stats.rows,
        stats.views,
        stats.routines,
        stats.triggers,
        stats.events,
        stats.bytes
    ));
    run.report.files.push(stats.path);
    // Only after a good run, so that old backups outlive failing ones.
    if t.options.timestamp && run.errors == 0 {
        for old in prune_old_backups(&t.output_dir, name, t.keep_last)? {
            run.log(format!("Removed the old backup {}", old.display()));
        }
    }
    Ok(())
}

/// Join single-row `INSERT`s into statements of up to `rows` rows (and about
/// 1 MiB), so that a synchronization sends fewer statements.
pub fn chunk_inserts(statements: Vec<DataStatement>, rows: usize) -> Vec<DataStatement> {
    let rows = rows.max(1);
    if rows == 1 {
        return statements;
    }
    let mut out: Vec<DataStatement> = Vec::with_capacity(statements.len());
    let (mut head, mut count) = (String::new(), 0);
    for s in statements {
        let split = s.sql.find(") VALUES (").map(|p| p + ") VALUES ".len());
        match split {
            Some(at) if s.op == DataOp::Insert => {
                let (h, values) = s.sql.split_at(at);
                match out.last_mut() {
                    Some(last) if last.op == DataOp::Insert && head == h && count < rows && last.sql.len() < 1 << 20 => {
                        last.sql.push_str(", ");
                        last.sql.push_str(values);
                        count += 1;
                    }
                    _ => {
                        head = h.to_string();
                        count = 1;
                        out.push(s);
                    }
                }
            }
            _ => out.push(s),
        }
    }
    out
}

/// Append a script to the job's script file, emptied on first use.
fn write_script(run: &mut Run<'_>, file: &str, script: &str) -> Result<()> {
    if file.trim().is_empty() {
        return Ok(());
    }
    let path = PathBuf::from(file.trim());
    let first = !run.report.files.contains(&path);
    let mut f = std::fs::OpenOptions::new().create(true).write(true).append(!first).truncate(first).open(&path)?;
    f.write_all(script.as_bytes())?;
    if first {
        run.report.files.push(path);
    }
    Ok(())
}

fn refuse_read_only(session: &Session) -> Result<()> {
    if session.profile().read_only {
        return Err(Error::invalid(format!("{} is a read-only connection", session.profile().name)));
    }
    Ok(())
}

async fn data_sync(run: &mut Run<'_>, t: &DataSyncTask) -> Result<()> {
    let (a, b) = (run.connect(&t.source).await?, run.connect(&t.target).await?);
    let (src, dst) = (backup::mysql_session(&a)?, backup::mysql_session(&b)?);
    if t.apply {
        refuse_read_only(&b)?;
    }
    let tables = match &t.tables {
        Some(list) => list.clone(),
        None => {
            let mut c = src.conn().await?;
            crate::db::meta::list_objects(&mut c, &t.source.database).await?.tables.into_iter().map(|t| t.name).collect()
        }
    };
    if tables.is_empty() {
        return Err(Error::invalid(format!("There is no table to synchronize in {}", t.source.database)));
    }
    let options = DataCompareOptions { max_statements: 5_000_000, ..Default::default() };
    for table in tables {
        if run.stop() {
            break;
        }
        let started = Instant::now();
        let compared = compare_table(src, &t.source.database, dst, &t.target.database, &table, &options, &run.opts.cancel).await;
        let mut diff: DataDiff = match compared {
            Ok(d) => d,
            Err(e) => {
                run.error(format!("{table}: {e}"));
                continue;
            }
        };
        if !t.include_deletes {
            diff.statements.retain(|s| s.op != DataOp::Delete);
        }
        run.log(format!(
            "{table}: {} to insert, {} to update, {} to delete{}, {} identical",
            diff.inserts,
            diff.updates,
            diff.deletes,
            if t.include_deletes { "" } else { " (kept)" },
            diff.same
        ));
        diff.statements = chunk_inserts(std::mem::take(&mut diff.statements), t.chunk_rows);
        if !diff.statements.is_empty() {
            write_script(run, &t.script_file, &diff.script())?;
        }
        if t.apply && !diff.statements.is_empty() {
            let apply = DataApplyOptions { transaction: true, include_deletes: t.include_deletes, stop_on_error: true };
            match diff.apply(dst, apply, &run.opts.cancel).await {
                Ok(r) if r.failures.is_empty() && !r.cancelled => {
                    run.log(format!("{table}: synchronized ({:.1}s)", started.elapsed().as_secs_f32()))
                }
                Ok(r) => {
                    let why = r.failures.first().map(|f| f.1.clone()).unwrap_or_else(|| "stopped".into());
                    run.error(format!("{table}: rolled back: {why}"));
                }
                Err(e) => run.error(format!("{table}: {e}")),
            }
        }
    }
    Ok(())
}

async fn schema_sync(run: &mut Run<'_>, t: &SchemaSyncTask) -> Result<()> {
    let (a, b) = (run.connect(&t.source).await?, run.connect(&t.target).await?);
    let (src, dst) = (backup::mysql_session(&a)?, backup::mysql_session(&b)?);
    if t.apply {
        refuse_read_only(&b)?;
    }
    let diff = compare_schemas(src, &t.source.database, dst, &t.target.database, &t.options).await?;
    for w in &diff.warnings {
        run.log(format!("Warning: {w}"));
    }
    for item in diff.items.iter().filter(|i| i.status != DiffStatus::Same) {
        let skipped = if item.destructive && !t.include_drops { " (not dropped)" } else { "" };
        run.log(format!("{} {}: {}{skipped}", item.kind.keyword(), item.name, item.summary));
    }
    if diff.is_identical() {
        run.log("The schemas are identical");
        return Ok(());
    }
    write_script(run, &t.script_file, &diff.sync_script(t.include_drops))?;
    if t.apply {
        let options = SyncOptions { include_drops: t.include_drops, stop_on_error: run.abort };
        let r = diff.apply(dst, None, options, &run.opts.cancel).await?;
        for f in &r.failures {
            run.error(format!("{}: {}", f.sql, f.error));
        }
        run.log(format!("{} objects synchronized, {} statements", r.items_applied, r.statements_executed));
    }
    Ok(())
}

async fn import_task(run: &mut Run<'_>, t: &ImportTask) -> Result<()> {
    let session = run.connect(&t.target).await?;
    refuse_read_only(&session)?;
    let my = backup::mysql_session(&session)?;
    let file = std::fs::File::open(&t.file).map_err(|e| Error::invalid(format!("Cannot open {}: {e}", t.file)))?;
    let mut conn = my.dedicated().await?;
    let db = &t.target.database;
    if t.truncate {
        conn.query_drop(format!("TRUNCATE TABLE {}", qualified(db, &t.table))).await?;
        run.log(format!("Emptied {}", quote_ident(&t.table)));
    }
    let mut options = t.options.clone();
    options.stop_on_error = run.abort;
    let r = import(&mut conn, db, &t.table, std::io::BufReader::new(file), &options, &mut |_| {}, &run.opts.cancel).await?;
    for e in &r.errors {
        run.log(format!("Row {}: {}", e.row, e.message));
    }
    let done = format!("{}: {} rows read, {} affected, {} failed", t.table, r.rows_read, r.rows_affected, r.rows_failed);
    if r.ok() {
        run.log(done);
    } else {
        run.error(format!("{done}{}", if r.rolled_back { ", rolled back" } else { "" }));
    }
    let _ = conn.disconnect().await;
    Ok(())
}

pub fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn html_table(rs: &ResultSet) -> String {
    let cell = "style=\"border:1px solid #999;padding:2px 6px\"";
    let mut out = String::from("<table style=\"border-collapse:collapse\"><tr>");
    for c in &rs.columns {
        out.push_str(&format!("<th {cell}>{}</th>", escape_html(&c.name)));
    }
    out.push_str("</tr>");
    for row in &rs.rows {
        out.push_str("<tr>");
        for c in row {
            out.push_str(&format!("<td {cell}>{}</td>", escape_html(&c.display())));
        }
        out.push_str("</tr>");
    }
    out.push_str("</table>");
    out
}

async fn query_task(run: &mut Run<'_>, t: &QueryTask) -> Result<()> {
    let sql = if t.file.trim().is_empty() {
        t.sql.clone()
    } else {
        std::fs::read_to_string(t.file.trim()).map_err(|e| Error::invalid(format!("Cannot read {}: {e}", t.file)))?
    };
    let session = run.connect(&t.source).await?;
    let mut conn = session.dedicated(0).await?;
    if !t.source.database.trim().is_empty() {
        conn.use_database(&t.source.database).await?;
    }
    let options = ExecOptions { row_limit: t.row_limit, stop_on_error: run.abort, read_only: session.profile().read_only };
    let outcomes = conn.execute_script(&sql, &options, &run.opts.cancel, |_, _| {}).await;
    if outcomes.is_empty() {
        return Err(Error::invalid("There is no statement to run"));
    }
    let mut n = 0;
    for o in outcomes {
        if t.include_query && t.html {
            run.report.html.push_str(&format!("<pre>{}</pre>", escape_html(&o.sql)));
        }
        let message = match &o.error {
            Some(e) => {
                run.error(format!("line {}: {e}", o.line));
                format!("Error: {e}")
            }
            None => {
                let message = o.summary();
                run.log(format!("line {}: {message}", o.line));
                message
            }
        };
        if t.html && (t.include_messages || o.error.is_some()) {
            run.report.html.push_str(&format!("<p>{}</p>", escape_html(&message)));
        }
        for rs in &o.result_sets {
            n += 1;
            if t.html {
                run.report.html.push_str(&html_table(rs));
                if rs.truncated {
                    run.report.html.push_str(&format!("<p>Only the first {} rows are shown.</p>", rs.rows.len()));
                }
            }
            if t.csv {
                let mut data = Vec::new();
                export_result(rs, &ExportOptions { format: ExportFormat::Csv, ..Default::default() }, &mut data)?;
                run.report.attachments.push(Attachment { name: format!("result{n}.csv"), mime: "text/csv; charset=utf-8", data });
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inserts_are_chunked() {
        let ins = |v: &str| DataStatement { op: DataOp::Insert, sql: format!("INSERT INTO `d`.`t` (`a`) VALUES ({v})") };
        let upd = DataStatement { op: DataOp::Update, sql: "UPDATE t".into() };
        let out = chunk_inserts(vec![upd.clone(), ins("1"), ins("2"), ins("3")], 2);
        assert_eq!(out.len(), 3);
        assert_eq!(out[1].sql, "INSERT INTO `d`.`t` (`a`) VALUES (1), (2)");
        assert_eq!(out[2].sql, "INSERT INTO `d`.`t` (`a`) VALUES (3)");
        assert_eq!(chunk_inserts(vec![ins("1"), ins("2")], 1).len(), 2);
    }
}
