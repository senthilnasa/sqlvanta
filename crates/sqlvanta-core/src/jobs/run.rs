//! Running a job: connect, do the work, keep a log with timings, send the
//! mail. Used by the application and by `sqlvanta-cli job run`.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use chrono::{Local, Utc};

use super::*;
use crate::backup::{self, is_system_database_for};
use crate::compare::compare_databases;
use crate::compare::schema::{DiffStatus, SyncOptions};
use crate::compare::sync::{self, JobEnd, SyncJob};
use crate::db::{CancelToken, ExecOptions, ResultSet};
use crate::engine::Session;
use crate::io::export::{export_result, ExportFormat, ExportOptions};
use crate::io::import::{import_table, Existing, RowSource, TargetTable};
use crate::io::reader;
use crate::mail::{self, Attachment, Mail};
use crate::profile::EngineKind;
use crate::schedule::{job_slug, prune_old_backups};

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
    /// Rows the queries of a report job returned.
    pub rows: usize,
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
        let line = format!("{}  {}", Local::now().format("%Y-%m-%d %H:%M:%S"), one_line(text.as_ref()));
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

/// One line per log entry, so that a name or a message from the job file or a
/// server cannot add lines of its own.
fn one_line(text: &str) -> String {
    text.chars().map(|c| if (c.is_control() && c != '\t') || matches!(c, '\u{2028}' | '\u{2029}') { ' ' } else { c }).collect()
}

/// Run `job` now. Problems are part of the report, never a panic or an `Err`.
pub async fn run(job: &Job, data_dir: &Path, opts: RunOptions) -> RunReport {
    // A job file may come from someone else: the log it names is only opened
    // once the job has passed.
    let checked = job.validate();
    let log_file = opts.log_file.clone().unwrap_or_else(|| match checked {
        Ok(()) => job.log_path(data_dir),
        Err(_) => job.default_log_path(data_dir),
    });
    let log = log_file.parent().map(std::fs::create_dir_all).transpose().and_then(|_| crate::store::open_private_append(&log_file));
    let mut run = Run { data_dir, abort: job.abort_on_error, opts, log: None, report: RunReport::default(), errors: 0 };
    match log {
        Ok(f) => run.log = Some(f),
        Err(e) => run.error(format!("Cannot write the log {}: {e}", log_file.display())),
    }
    run.report.log_file = log_file;
    let started = Instant::now();
    run.log(format!("Job '{}' ({}) started", job.name, job.task.label()));

    let outcome = match checked {
        Err(e) => Err(e),
        Ok(()) => match &job.task {
            // Boxed: a large future, and Windows gives the main thread 1 MB.
            Task::Backup(t) => Box::pin(backup_task(&mut run, &job.name, t)).await,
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

    if job.mail.when == mail::NotifyWhen::OnRows && run.report.ok && run.report.rows == 0 {
        run.log("No rows: no mail sent");
    }
    if job.mail.wants(!run.report.ok, run.report.rows) {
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
        super::check_password_env(named)?;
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
    let kind = session.kind();
    let mut conn = session.conn().await?;
    let on_server: Vec<String> = conn.list_databases().await?.into_iter().map(|d| d.name).collect();
    drop(conn);
    // The "all" choices leave out what belongs to the server.
    let own: Vec<String> = match kind {
        EngineKind::MySql => on_server.clone(),
        _ => on_server.iter().filter(|d| !is_system_database_for(kind, d)).cloned().collect(),
    };
    let mut databases = Vec::new();
    for d in t.databases.pick(if matches!(t.databases, DbSelect::Named(_)) { &on_server } else { &own }) {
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
    if options.drop_database && options.databases.iter().any(|d| is_system_database_for(kind, d)) {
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
    let stats = backup::dump_session_to_file(
        &session,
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
    let end = |e: &Endpoint| JobEnd { connection: e.connection.clone(), database: e.database.clone() };
    let job = SyncJob { source: end(&t.source), target: end(&t.target), ..t.sync.clone() };
    if !job.execute && job.script.is_none() {
        run.log("Comparing only: nothing is written");
    }
    let report = sync::run(&a, &b, &job, &run.opts.cancel, |_| {}).await?;
    if report.tables.is_empty() && !report.cancelled {
        return Err(Error::invalid(format!("There is no table to synchronize in {}", t.source.database)));
    }
    for r in &report.tables {
        if !r.note.is_empty() {
            run.log(format!("{}: {}", r.table, r.note));
            continue;
        }
        let back = if job.two_way { format!(", {} copied to the source", r.to_source) } else { String::new() };
        let kept = if job.delete_extra || job.two_way { "" } else { " (extra rows are kept)" };
        let line = format!(
            "{}: {} inserted, {} updated, {} deleted{back}, {} identical{kept}{}",
            r.table,
            r.inserted,
            r.updated,
            r.deleted,
            r.same,
            if job.execute { "" } else { " (not applied)" }
        );
        match r.errors.first() {
            Some(e) => run.error(format!("{line}{}: {e}", if r.rolled_back { ", rolled back" } else { "" })),
            None => run.log(line),
        }
    }
    for n in &report.notes {
        run.log(format!("Warning: {n}"));
    }
    Ok(())
}

async fn schema_sync(run: &mut Run<'_>, t: &SchemaSyncTask) -> Result<()> {
    let (a, b) = (run.connect(&t.source).await?, run.connect(&t.target).await?);
    if t.apply {
        refuse_read_only(&b)?;
    }
    let diff = compare_databases(&a, &t.source.database, &b, &t.target.database, &t.options).await?;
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
        let options = SyncOptions { include_drops: t.include_drops, stop_on_error: run.abort, ..Default::default() };
        let r = diff.apply_to(&b, None, options, &run.opts.cancel).await?;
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
    let records = reader::open(Path::new(t.file.trim()), &t.source)?;
    let columns = records.columns.clone();
    let mut conn = session.dedicated(0).await?;
    let existing = if t.truncate { Existing::Truncate } else { Existing::Append };
    let table = TargetTable { name: t.table.clone(), mapping: t.mapping.clone(), existing, ..Default::default() };
    let options = ImportOptions { stop_on_error: run.abort, ..t.options };
    let rows = RowSource::from(records);
    let r = import_table(&mut conn, &t.target.database, &table, &columns, rows, &options, &run.opts.cancel, &mut |_| {}).await?;
    for e in &r.errors {
        run.log(format!("Line {}: {}", e.line, e.message));
    }
    let done = format!("{}: {} rows read, {} affected, {} failed", t.table, r.rows_read, r.rows_affected, r.rows_failed);
    if r.ok() {
        run.log(done);
    } else {
        run.error(format!("{done}{}", if r.rolled_back { ", rolled back" } else { "" }));
    }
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

/// A result as a CSV attachment. Whoever gets the mail opens it in a
/// spreadsheet, so no text in it may run as a formula.
fn mail_csv(rs: &ResultSet) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    export_result(rs, &ExportOptions { format: ExportFormat::Csv, csv_no_formulas: true, ..Default::default() }, &mut data)?;
    Ok(data)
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
            run.report.rows += rs.rows.len();
            if t.html {
                run.report.html.push_str(&html_table(rs));
                if rs.truncated {
                    run.report.html.push_str(&format!("<p>Only the first {} rows are shown.</p>", rs.rows.len()));
                }
            }
            if t.csv {
                let data = mail_csv(rs)?;
                run.report.attachments.push(Attachment { name: format!("result{n}.csv"), mime: "text/csv; charset=utf-8", data });
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{Cell, ColumnMeta};

    #[test]
    fn mailed_csv_holds_no_formulas() {
        let column = ColumnMeta {
            name: "a".into(),
            org_name: String::new(),
            table: String::new(),
            org_table: String::new(),
            schema: String::new(),
            type_name: "VARCHAR".into(),
            numeric: false,
            binary: false,
            primary_key: false,
            not_null: false,
            auto_increment: false,
            unsigned: false,
        };
        let rs = ResultSet { columns: vec![column], rows: vec![vec![Cell::Text("=1+1".into())]], ..Default::default() };
        let csv = String::from_utf8(mail_csv(&rs).unwrap()).unwrap();
        assert!(csv.contains("'=1+1"), "{csv}");
    }

    #[tokio::test]
    async fn a_refused_job_writes_nothing_it_names() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("profile.ps1");
        let task = QueryTask { source: Endpoint::new("Local", ""), sql: "SELECT 1".into(), ..Default::default() };
        let mut job = Job::new("x\ncalc", Task::Query(Box::new(task)));
        job.log_file = profile.display().to_string();
        let report = run(&job, dir.path(), RunOptions::default()).await;
        assert!(!report.ok);
        assert!(!profile.exists());
        assert!(report.log_file.starts_with(dir.path().join("logs")), "{:?}", report.log_file);
        assert!(report.lines.iter().all(|l| !l.contains('\n')), "{:?}", report.lines);
    }
}
