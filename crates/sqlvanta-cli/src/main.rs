//! `sqlvanta-cli`: connection tests, queries, backup, restore and
//! schema/data comparison from the command line or scripts.
//!
//! A target is either a connection URL (`mysql://user@host:3306/db`,
//! `postgres://…`, `sqlserver://…`,
//! `oracle://user@host:1521/service`, `sqlite:///path/file.db`) or the name of a
//! saved connection. Passwords come, in order, from the URL, the
//! `SQLVANTA_PASSWORD` variable, an environment profile
//! (`SQLVANTA_CONNECTIONS` / `SQLVANTA_PASSWORD_<n>`), the encrypted vault
//! (master password from `SQLVANTA_MASTER_PASSWORD` or a prompt), or an
//! interactive prompt. Passwords are never printed.

use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use sqlvanta_core::backup::{self, DumpOptions, RestoreOptions};
use sqlvanta_core::compare::compare_databases;
use sqlvanta_core::compare::data::{compare_table, DataApplyOptions, DataCompareOptions, DataOp};
use sqlvanta_core::compare::schema::SchemaCompareOptions;
use sqlvanta_core::config;
use sqlvanta_core::db::meta::is_system_schema;
use sqlvanta_core::db::{CancelToken, ExecOptions};
use sqlvanta_core::engine::Session;
use sqlvanta_core::io::export::{export_result, ExportFormat, ExportOptions};
use sqlvanta_core::jobs::{self, run::RunOptions};
use sqlvanta_core::profile::{profiles_from_env, EngineKind};
use sqlvanta_core::shared::{self, Attachments};
use sqlvanta_core::store::ProfileStore;

mod mcp;
mod nosql;
mod target;
use target::resolve;

#[derive(Parser)]
#[command(name = "sqlvanta-cli", version, about = "SQLvanta command line tools")]
struct Cli {
    /// Trust and remember the key of an SSH server that is not known yet.
    #[arg(long, global = true)]
    accept_new_host_key: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Clone, Copy, ValueEnum)]
enum OutFormat {
    Table,
    Csv,
    Tsv,
    Json,
    Jsonl,
    Markdown,
    Sql,
}

#[derive(Subcommand)]
enum Command {
    /// List saved and environment connections.
    List,
    /// Serve the databases you allow to AI apps (Model Context Protocol, stdio).
    Mcp {
        #[command(subcommand)]
        command: Option<mcp::McpCommand>,
    },
    /// Connect, report the server version, TLS and latency.
    Test { target: String },
    /// List databases (schemas).
    Databases {
        target: String,
        /// Include system schemas.
        #[arg(long)]
        all: bool,
    },
    /// List tables and views of a database.
    Tables { target: String, database: String },
    /// Run SQL from -e, a file, or standard input (MongoDB: mongosh-like
    /// statements; Redis: one command per line).
    Query {
        target: String,
        /// SQL text.
        #[arg(short, long, conflicts_with = "file")]
        execute: Option<String>,
        /// SQL script file.
        #[arg(short, long)]
        file: Option<PathBuf>,
        /// Default database.
        #[arg(short, long)]
        database: Option<String>,
        #[arg(long, value_enum, default_value = "table")]
        format: OutFormat,
        /// Maximum rows per result set (0 = unlimited).
        #[arg(long, default_value_t = 0)]
        limit: usize,
        /// Keep going after a failing statement.
        #[arg(long)]
        continue_on_error: bool,
        /// Refuse statements that modify data or schema.
        #[arg(long)]
        read_only: bool,
    },
    /// SQL dump of databases (schemas on PostgreSQL and Oracle).
    Dump {
        target: String,
        /// Databases (PostgreSQL, Oracle: schemas) to dump. SQLite: none needed.
        databases: Vec<String>,
        /// Output file (.sql or .sql.gz). Default: generated name.
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Only these tables (single database only).
        #[arg(long, value_delimiter = ',')]
        tables: Option<Vec<String>>,
        #[arg(long)]
        no_data: bool,
        #[arg(long)]
        no_structure: bool,
        #[arg(long)]
        no_routines: bool,
        #[arg(long)]
        no_triggers: bool,
        #[arg(long)]
        no_events: bool,
        /// Compress with gzip.
        #[arg(long)]
        gzip: bool,
        /// Write a zip archive.
        #[arg(long, conflicts_with = "gzip")]
        zip: bool,
        /// One file per object, in a folder named after the output.
        #[arg(long)]
        file_per_object: bool,
        /// No DROP before tables and other objects.
        #[arg(long)]
        no_drop: bool,
        /// Also DROP DATABASE before creating it (everything in it is lost on restore).
        #[arg(long)]
        drop_database: bool,
        /// No CREATE DATABASE statement.
        #[arg(long)]
        no_create_db: bool,
        /// No USE statement: restore into the current database (MySQL, SQL Server).
        #[arg(long)]
        no_use: bool,
    },
    /// Run and manage saved jobs.
    Job {
        #[command(subcommand)]
        command: JobCommand,
    },
    /// Replay a .sql, .sql.gz or .zip dump, or restore an SQLite database file.
    Restore {
        target: String,
        input: PathBuf,
        /// Restore into this database, or schema (one-database dumps). An Oracle
        /// schema must exist.
        #[arg(short, long)]
        database: Option<String>,
        #[arg(long)]
        continue_on_error: bool,
        /// Append failing statements and their errors to this file.
        #[arg(long)]
        error_log: Option<PathBuf>,
        /// Do not ask for confirmation.
        #[arg(short, long)]
        yes: bool,
    },
    /// Compare two schemas and print (or apply) a synchronisation script.
    /// Both connections must use the same engine; on PostgreSQL the database
    /// arguments are schema names.
    SchemaDiff {
        source: String,
        source_db: String,
        target: String,
        target_db: String,
        /// Also drop objects that exist only in the target.
        #[arg(long)]
        drops: bool,
        /// Run the script on the target.
        #[arg(long)]
        apply: bool,
        #[arg(short, long)]
        yes: bool,
    },
    /// Compare table rows and print (or apply) a synchronisation script.
    DataDiff {
        source: String,
        source_db: String,
        target: String,
        target_db: String,
        /// Tables to compare.
        #[arg(required_unless_present = "all")]
        tables: Vec<String>,
        /// Every table of the source database.
        #[arg(long, conflicts_with = "tables")]
        all: bool,
        /// Key columns (default: primary key).
        #[arg(long, value_delimiter = ',')]
        key: Option<Vec<String>>,
        /// Run the statements on the target.
        #[arg(long)]
        apply: bool,
        /// Keep rows that exist only in the target.
        #[arg(long)]
        no_deletes: bool,
        /// Rows per INSERT statement.
        #[arg(short = 'r', long, default_value_t = 1)]
        chunk: usize,
        #[arg(short, long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum JobCommand {
    /// Run a job file, or a saved job by name.
    Run {
        job: String,
        /// Log to this file instead of the job's.
        #[arg(short, long)]
        log: Option<PathBuf>,
        /// Do not echo the log.
        #[arg(short, long)]
        quiet: bool,
    },
    /// List saved jobs.
    List,
    /// Store a password in the operating system's credential store, for jobs
    /// that run unattended.
    SetPassword {
        /// Saved connection (or URL).
        connection: String,
        /// Store the SSH password or key passphrase instead.
        #[arg(long)]
        ssh: bool,
    },
    /// Store the SMTP password of a job's mail settings.
    SetMailPassword { job: String },
    /// Forget a stored password.
    ForgetPassword {
        connection: String,
        #[arg(long)]
        ssh: bool,
    },
}

fn main() -> ExitCode {
    // Windows gives the main thread 1 MB, too little for the futures of connections, dumps and jobs.
    match std::thread::Builder::new().stack_size(8 << 20).spawn(start) {
        Ok(t) => t.join().unwrap_or(ExitCode::FAILURE),
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn start() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_env("RUST_LOG").unwrap_or_else(|_| "warn".into()))
        .with_writer(io::stderr)
        .with_target(false)
        .init();
    let cli = Cli::parse();
    // Jobs run unattended, even where a task scheduler gives them a console.
    // AI apps never decide about an unknown SSH server.
    let unattended = matches!(cli.command, Command::Job { .. } | Command::Mcp { .. });
    let accept = cli.accept_new_host_key && !matches!(cli.command, Command::Mcp { .. });
    target::new_host_keys(accept, !unattended);
    // Where Oracle Instant Client is, as set in the app.
    if let Ok(dir) = config::data_dir() {
        let folder = config::Settings::load(&dir).unwrap_or_default().oracle_client_dir;
        sqlvanta_core::engine::oracle::set_client_dir(&folder);
    }
    let rt = match tokio::runtime::Builder::new_multi_thread().thread_stack_size(8 << 20).enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };
    match rt.block_on(run(cli.command)) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run(cmd: Command) -> Result<ExitCode> {
    match cmd {
        Command::Mcp { command } => {
            mcp::run(command).await?;
            Ok(ExitCode::SUCCESS)
        }
        Command::List => {
            let dir = config::data_dir()?;
            let store = ProfileStore::load(&dir)?;
            for p in &store.profiles {
                println!("{:<24} {:<10} {}", p.name, p.engine.label(), p.display_target());
            }
            for (p, _) in profiles_from_env() {
                println!("{:<24} {:<10} {} (environment)", p.name, p.engine.label(), p.display_target());
            }
            for a in &Attachments::load(&dir)?.files {
                match shared::read(&a.path) {
                    Ok(file) => {
                        for e in &file.connections {
                            let p = shared::compose(a.id, e, &a.personal(e));
                            let new = if a.accepted(e) { "" } else { ", review it in the app first" };
                            println!("{:<24} {:<10} {} (team {}{new})", p.name, p.engine.label(), p.display_target(), a.name);
                        }
                    }
                    Err(e) => eprintln!("warning: team file {}: {e}", a.path.display()),
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Test { target } => {
            let t = resolve(&target)?;
            t.sign_in().await?;
            let r = Session::test_with_ssh(&t.profile, t.password.as_deref(), t.ssh.as_deref()).await?;
            println!("Connected to {}", t.profile.display_target());
            println!("  server   {}", r.info.label());
            println!("  user     {}", r.info.current_user);
            println!("  tls      {}", if r.info.tls { "yes" } else { "no" });
            println!("  connect  {:.1} ms", r.connect_time.as_secs_f64() * 1000.0);
            println!("  ping     {:.1} ms", r.ping_time.as_secs_f64() * 1000.0);
            Ok(ExitCode::SUCCESS)
        }
        Command::Databases { target, all } => {
            let s = connect(&target).await?;
            if !s.kind().is_sql() {
                nosql::databases(&s, all).await?;
                return Ok(ExitCode::SUCCESS);
            }
            let mut c = s.conn().await?;
            for d in c.list_databases().await? {
                if all || !is_system_schema(&d.name) {
                    println!("{}", d.name);
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Tables { target, database } => {
            let s = connect(&target).await?;
            if !s.kind().is_sql() {
                nosql::tables(&s, &database).await?;
                return Ok(ExitCode::SUCCESS);
            }
            let mut c = s.conn().await?;
            let o = c.list_objects(&database).await?;
            for t in &o.tables {
                println!("{:<40} table  {:>12} rows", t.name, t.rows);
            }
            for v in &o.views {
                println!("{v:<40} view");
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Query { target, execute, file, database, format, limit, continue_on_error, read_only } => {
            let sql = match (execute, file) {
                (Some(s), _) => s,
                (None, Some(f)) => std::fs::read_to_string(&f).with_context(|| format!("reading {}", f.display()))?,
                (None, None) => {
                    if io::stdin().is_terminal() {
                        bail!("give SQL with -e, -f FILE, or on standard input");
                    }
                    io::read_to_string(io::stdin())?
                }
            };
            let mut t = resolve(&target)?;
            t.profile.read_only |= read_only;
            let s = t.connect().await?;
            if !s.kind().is_sql() {
                let ok = nosql::query(&s, &sql, database.as_deref(), limit, continue_on_error).await?;
                return Ok(if ok { ExitCode::SUCCESS } else { ExitCode::FAILURE });
            }
            let mut c = s.conn().await?;
            if let Some(db) = &database {
                c.use_database(db).await?;
            }
            let opts = ExecOptions { row_limit: limit, stop_on_error: !continue_on_error, read_only: read_only || s.profile().read_only };
            let outcomes = c.execute_script(&sql, &opts, &CancelToken::default(), |_, _| {}).await;
            let mut failed = false;
            let mut out = io::stdout();
            for o in &outcomes {
                if let Some(e) = &o.error {
                    failed = true;
                    eprintln!("line {}: {e}", o.line);
                    continue;
                }
                for rs in &o.result_sets {
                    match format {
                        OutFormat::Table => print_table(&mut out, rs)?,
                        f => {
                            let fmt = match f {
                                OutFormat::Csv | OutFormat::Tsv => ExportFormat::Csv,
                                OutFormat::Json => ExportFormat::Json,
                                OutFormat::Jsonl => ExportFormat::JsonLines,
                                OutFormat::Markdown => ExportFormat::Markdown,
                                OutFormat::Sql => ExportFormat::Sql,
                                OutFormat::Table => unreachable!(),
                            };
                            let mut eo = ExportOptions { format: fmt, ..Default::default() };
                            if matches!(f, OutFormat::Tsv) {
                                eo.csv_delimiter = '\t';
                            }
                            if eo.sql_table.is_empty() {
                                eo.sql_table = rs.single_source_table().map(|(_, t)| t.to_string()).unwrap_or_else(|| "result".into());
                            }
                            export_result(rs, &eo, &mut out)?;
                        }
                    }
                    if rs.truncated {
                        eprintln!("(output limited to {limit} rows)");
                    }
                }
                if o.result_sets.is_empty() && matches!(format, OutFormat::Table) {
                    eprintln!("{}", o.summary());
                }
            }
            out.flush()?;
            Ok(if failed { ExitCode::FAILURE } else { ExitCode::SUCCESS })
        }
        Command::Dump {
            target,
            databases,
            output,
            tables,
            no_data,
            no_structure,
            no_routines,
            no_triggers,
            no_events,
            gzip,
            zip,
            file_per_object,
            no_drop,
            drop_database,
            no_create_db,
            no_use,
        } => {
            let s = connect(&target).await?;
            if !s.kind().is_sql() {
                nosql::dump(&s, &databases, tables, output).await?;
                return Ok(ExitCode::SUCCESS);
            }
            let mut databases = databases;
            if databases.is_empty() {
                if s.kind() != EngineKind::Sqlite {
                    let what = if matches!(s.kind(), EngineKind::Postgres | EngineKind::Oracle) { "schemas" } else { "databases" };
                    bail!("name the {what} to dump (see `sqlvanta-cli databases`)");
                }
                databases.push("main".into());
            }
            let mut opts = DumpOptions::for_database(databases[0].clone());
            opts.databases = databases.clone();
            opts.tables = tables;
            opts.data = !no_data;
            opts.structure = !no_structure;
            opts.routines = !no_routines;
            opts.triggers = !no_triggers;
            opts.events = !no_events;
            opts.add_drop = !no_drop;
            opts.drop_database = drop_database;
            opts.create_database = !no_create_db;
            opts.use_database = !no_use;
            opts.file_per_object = file_per_object;
            let path = output.unwrap_or_else(|| {
                let mut name = backup::backup_file_name(&databases.join("_"), gzip);
                if zip {
                    name = name.replace(".sql", ".zip");
                }
                PathBuf::from(name)
            });
            opts.zip = zip || path.extension().is_some_and(|e| e == "zip");
            opts.gzip = gzip || path.extension().is_some_and(|e| e == "gz");
            let mut last = String::new();
            let stats = backup::dump_session_to_file(
                &s,
                &opts,
                &path,
                &mut |p| {
                    let line = format!("{} {}", p.database, p.object);
                    if line != last && !p.object.is_empty() {
                        eprintln!("  {line}");
                        last = line;
                    }
                },
                &CancelToken::default(),
            )
            .await?;
            for w in &stats.warnings {
                eprintln!("warning: {w}");
            }
            println!(
                "Wrote {} ({} tables, {} rows, {} views, {} routines, {} triggers, {} events, {} bytes) in {:.1}s",
                stats.path.display(),
                stats.tables,
                stats.rows,
                stats.views,
                stats.routines,
                stats.triggers,
                stats.events,
                stats.bytes,
                stats.duration.as_secs_f64()
            );
            Ok(ExitCode::SUCCESS)
        }
        Command::Restore { target, input, database, continue_on_error, error_log, yes } => {
            let s = connect(&target).await?;
            if s.profile().read_only {
                bail!("{} is a read-only connection", s.profile().name);
            }
            let what = database.as_deref().map(|d| format!("database {d} on ")).unwrap_or_default();
            confirm(yes, &format!("Restore {} into {what}{}?", input.display(), s.profile().display_target()))?;
            if !s.kind().is_sql() {
                nosql::restore(&s, &input, database.as_deref()).await?;
                return Ok(ExitCode::SUCCESS);
            }
            // A SQLite database file replaces the database; anything else is a script.
            if let Some(lite) = s.as_sqlite() {
                if is_sqlite_file(&input) {
                    lite.restore_from(&input).await?;
                    println!("Restored {}", input.display());
                    return Ok(ExitCode::SUCCESS);
                }
            }
            let opts = RestoreOptions { target_database: database, continue_on_error, error_log, ..Default::default() };
            let stats = backup::restore_session_file(&s, &input, opts, &mut |_| {}, &CancelToken::default()).await?;
            for f in &stats.failed {
                eprintln!("statement {}: {}\n  {}", f.index, f.error, f.sql);
            }
            println!(
                "{} statements, {} skipped, {} failed in {:.1}s",
                stats.statements,
                stats.skipped,
                stats.error_count,
                stats.duration.as_secs_f64()
            );
            if stats.rolled_back {
                println!("The script's transaction was rolled back: nothing was changed.");
            }
            Ok(if stats.ok() { ExitCode::SUCCESS } else { ExitCode::FAILURE })
        }
        Command::SchemaDiff { source, source_db, target, target_db, drops, apply, yes } => {
            let a = connect(&source).await?;
            let b = connect(&target).await?;
            let diff = compare_databases(&a, &source_db, &b, &target_db, &SchemaCompareOptions::default()).await?;
            for w in &diff.warnings {
                eprintln!("warning: {w}");
            }
            if diff.is_identical() {
                eprintln!("Schemas are identical.");
                return Ok(ExitCode::SUCCESS);
            }
            print!("{}", diff.sync_script(drops));
            if apply {
                if b.profile().read_only {
                    bail!("{} is a read-only connection", b.profile().name);
                }
                confirm(yes, &format!("Apply this script to {target_db} on {}?", b.profile().display_target()))?;
                let options = sqlvanta_core::compare::schema::SyncOptions { include_drops: drops, ..Default::default() };
                let r = diff.apply_to(&b, None, options, &CancelToken::default()).await?;
                for f in &r.failures {
                    eprintln!("failed: {}\n  {}", f.sql, f.error);
                }
                eprintln!(
                    "{} objects, {} statements, {} failed{}",
                    r.items_applied,
                    r.statements_executed,
                    r.failures.len(),
                    if r.rolled_back { "; rolled back, nothing was changed" } else { "" }
                );
                if !r.failures.is_empty() {
                    if b.kind() == EngineKind::Oracle {
                        eprintln!("Oracle commits each statement: what ran before the failure stays applied.");
                    }
                    return Ok(ExitCode::FAILURE);
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Job { command } => job(command).await,
        Command::DataDiff { source, source_db, target, target_db, tables, all, key, apply, no_deletes, chunk, yes } => {
            let a = connect(&source).await?;
            let b = connect(&target).await?;
            if key.is_some() && (all || tables.len() != 1) {
                bail!("--key works with exactly one table");
            }
            if apply {
                if b.profile().read_only {
                    bail!("{} is a read-only connection", b.profile().name);
                }
                confirm(yes, &format!("Change the data of {target_db} on {}?", b.profile().display_target()))?;
            }
            let (src, dst) = (backup::mysql_session(&a)?, backup::mysql_session(&b)?);
            let tables = if all {
                let mut c = a.conn().await?;
                c.list_objects(&source_db).await?.tables.into_iter().map(|t| t.name).collect()
            } else {
                tables
            };
            let opts = DataCompareOptions { key_columns: key, max_statements: 5_000_000, ..Default::default() };
            let mut failed = false;
            for table in tables {
                let mut d = match compare_table(src, &source_db, dst, &target_db, &table, &opts, &CancelToken::default()).await {
                    Ok(d) => d,
                    Err(e) => {
                        eprintln!("{table}: {e}");
                        failed = true;
                        continue;
                    }
                };
                eprintln!(
                    "{table}: {} source rows, {} target rows: {} to insert, {} to update, {} to delete, {} identical",
                    d.source_rows, d.target_rows, d.inserts, d.updates, d.deletes, d.same
                );
                if no_deletes {
                    d.statements.retain(|s| s.op != DataOp::Delete);
                }
                if d.statements.is_empty() {
                    continue;
                }
                d.statements = sqlvanta_core::compare::data::chunk_inserts(std::mem::take(&mut d.statements), chunk);
                print!("{}", d.script());
                if apply {
                    let o = DataApplyOptions { include_deletes: !no_deletes, ..Default::default() };
                    let r = d.apply(dst, o, &CancelToken::default()).await?;
                    match r.failures.first() {
                        None => eprintln!("{table}: synchronized"),
                        Some((_, e)) => {
                            eprintln!("{table}: rolled back: {e}");
                            failed = true;
                        }
                    }
                }
            }
            Ok(if failed { ExitCode::FAILURE } else { ExitCode::SUCCESS })
        }
    }
}

async fn job(command: JobCommand) -> Result<ExitCode> {
    let dir = config::data_dir()?;
    match command {
        JobCommand::Run { job, log, quiet } => {
            let path = jobs::find(&dir, &job)?;
            let opts = RunOptions { log_file: log, echo: !quiet, ..Default::default() };
            let report = jobs::run::run_file(&path, &dir, opts).await?;
            println!("{}", report.summary);
            Ok(if report.ok { ExitCode::SUCCESS } else { ExitCode::FAILURE })
        }
        JobCommand::List => {
            let (list, problems) = jobs::list(&dir)?;
            for p in problems {
                eprintln!("warning: {p}");
            }
            for j in list {
                let schedule = j.job.schedule.map(|s| s.describe()).unwrap_or_else(|| "manual".into());
                println!("{:<28} {:<22} {:<24} {}", j.job.name, j.job.task.label(), schedule, j.path.display());
            }
            Ok(ExitCode::SUCCESS)
        }
        JobCommand::SetPassword { connection, ssh } => {
            let (p, _) = jobs::profile(&dir, &connection)?;
            let value = read_secret(&format!("{} for {}: ", if ssh { "SSH secret" } else { "Password" }, p.display_target()))?;
            let key = if ssh { format!("ssh:{}", p.id) } else { jobs::secret_key(&p) };
            jobs::secret::set(&key, &value)?;
            println!("Stored in the credential store.");
            Ok(ExitCode::SUCCESS)
        }
        JobCommand::SetMailPassword { job } => {
            let mail = jobs::load(&jobs::find(&dir, &job)?)?.mail;
            if mail.user.is_empty() {
                bail!("this job's mail settings have no SMTP user");
            }
            let value = read_secret(&format!("SMTP password of {} on {}: ", mail.user, mail.host))?;
            jobs::secret::set(&mail.secret_key(), &value)?;
            println!("Stored in the credential store.");
            Ok(ExitCode::SUCCESS)
        }
        JobCommand::ForgetPassword { connection, ssh } => {
            let (p, _) = jobs::profile(&dir, &connection)?;
            jobs::secret::delete(&if ssh { format!("ssh:{}", p.id) } else { jobs::secret_key(&p) })?;
            println!("Removed.");
            Ok(ExitCode::SUCCESS)
        }
    }
}

/// Whether `path` is a SQLite database file rather than a script.
fn is_sqlite_file(path: &std::path::Path) -> bool {
    let mut magic = [0u8; 16];
    std::fs::File::open(path).and_then(|mut f| io::Read::read_exact(&mut f, &mut magic)).is_ok() && &magic == b"SQLite format 3\0"
}

/// A password typed at the terminal, or read from standard input.
fn read_secret(prompt: &str) -> Result<String> {
    let value = if io::stdin().is_terminal() {
        rpassword::prompt_password(prompt)?
    } else {
        io::read_to_string(io::stdin())?.trim_end_matches(['\r', '\n']).to_string()
    };
    if value.is_empty() {
        bail!("no password given");
    }
    Ok(value)
}

fn confirm(yes: bool, question: &str) -> Result<()> {
    if yes {
        return Ok(());
    }
    if !io::stdin().is_terminal() {
        bail!("{question} Pass --yes to confirm non-interactively.");
    }
    eprint!("{question} [y/N] ");
    io::stderr().flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    if matches!(line.trim(), "y" | "Y" | "yes") {
        Ok(())
    } else {
        bail!("cancelled")
    }
}

async fn connect(target: &str) -> Result<Session> {
    resolve(target)?.connect().await
}

/// Plain-text table with column widths capped at 60 characters.
fn print_table(out: &mut impl Write, rs: &sqlvanta_core::db::ResultSet) -> Result<()> {
    const MAX: usize = 60;
    let cells: Vec<Vec<String>> = rs
        .rows
        .iter()
        .map(|r| {
            r.iter()
                .map(|c| {
                    let s = c.display().replace(['\n', '\r', '\t'], " ");
                    if s.chars().count() > MAX {
                        format!("{}…", s.chars().take(MAX - 1).collect::<String>())
                    } else {
                        s
                    }
                })
                .collect()
        })
        .collect();
    let mut w: Vec<usize> = rs.columns.iter().map(|c| c.name.chars().count().min(MAX)).collect();
    for r in &cells {
        for (i, c) in r.iter().enumerate() {
            if let Some(x) = w.get_mut(i) {
                *x = (*x).max(c.chars().count());
            }
        }
    }
    let sep: String = w.iter().map(|n| "-".repeat(n + 2)).collect::<Vec<_>>().join("+");
    writeln!(out, "+{sep}+")?;
    let head: Vec<String> = rs.columns.iter().zip(&w).map(|(c, n)| format!(" {:<n$} ", c.name, n = *n)).collect();
    writeln!(out, "|{}|", head.join("|"))?;
    writeln!(out, "+{sep}+")?;
    for r in &cells {
        let line: Vec<String> = r
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let n = w[i];
                if rs.columns[i].numeric {
                    format!(" {c:>n$} ")
                } else {
                    format!(" {c:<n$} ")
                }
            })
            .collect();
        writeln!(out, "|{}|", line.join("|"))?;
    }
    writeln!(out, "+{sep}+")?;
    writeln!(out, "{} row(s)", rs.rows.len())?;
    Ok(())
}
