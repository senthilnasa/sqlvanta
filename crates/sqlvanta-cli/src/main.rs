//! `sqlvanta-cli`: connection tests, queries, backup, restore and
//! schema/data comparison from the command line or scripts.
//!
//! A target is either a connection URL (`mysql://user@host:3306/db`,
//! `postgres://…`, `sqlserver://…`, `sqlite:///path/file.db`) or the name of a
//! saved connection. Passwords come, in order, from the URL, the
//! `SQLVANTA_PASSWORD` variable, an environment profile
//! (`SQLVANTA_CONNECTIONS` / `SQLVANTA_PASSWORD_<n>`), the encrypted vault
//! (master password from `SQLVANTA_MASTER_PASSWORD` or a prompt), or an
//! interactive prompt. Passwords are never printed.

use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{anyhow, bail, Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use sqlvanta_core::backup::{self, DumpOptions, RestoreOptions};
use sqlvanta_core::compare::data::{compare_table, DataCompareOptions};
use sqlvanta_core::compare::schema::{compare_schemas, SchemaCompareOptions};
use sqlvanta_core::config;
use sqlvanta_core::db::meta::is_system_schema;
use sqlvanta_core::db::{CancelToken, ExecOptions};
use sqlvanta_core::engine::Session;
use sqlvanta_core::io::export::{export_result, ExportFormat, ExportOptions};
use sqlvanta_core::profile::{profiles_from_env, ConnectionProfile};
use sqlvanta_core::store::ProfileStore;
use sqlvanta_core::vault::{self, Vault};

#[derive(Parser)]
#[command(name = "sqlvanta-cli", version, about = "SQLvanta command line tools")]
struct Cli {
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
    /// Run SQL from -e, a file, or standard input.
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
    /// SQL dump of MySQL/MariaDB databases.
    Dump {
        target: String,
        /// Databases to dump.
        #[arg(required = true)]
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
    },
    /// Replay a .sql or .sql.gz dump (MySQL/MariaDB), or restore an SQLite file.
    Restore {
        target: String,
        input: PathBuf,
        /// Restore into this database (one-database dumps).
        #[arg(short, long)]
        database: Option<String>,
        #[arg(long)]
        continue_on_error: bool,
        /// Do not ask for confirmation.
        #[arg(short, long)]
        yes: bool,
    },
    /// Compare two schemas and print (or apply) a synchronisation script.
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
    /// Compare the rows of one table and print a synchronisation script.
    DataDiff {
        source: String,
        source_db: String,
        target: String,
        target_db: String,
        table: String,
        /// Key columns (default: primary key).
        #[arg(long, value_delimiter = ',')]
        key: Option<Vec<String>>,
    },
}

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_env("RUST_LOG").unwrap_or_else(|_| "warn".into()))
        .with_writer(io::stderr)
        .with_target(false)
        .init();
    let cli = Cli::parse();
    let rt = match tokio::runtime::Runtime::new() {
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
        Command::List => {
            let dir = config::data_dir()?;
            let store = ProfileStore::load(&dir)?;
            for p in &store.profiles {
                println!("{:<24} {:<10} {}", p.name, p.engine.label(), p.display_target());
            }
            for (p, _) in profiles_from_env() {
                println!("{:<24} {:<10} {} (environment)", p.name, p.engine.label(), p.display_target());
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Test { target } => {
            let (p, pw) = resolve(&target)?;
            let r = Session::test(&p, pw.as_deref()).await?;
            println!("Connected to {}", p.display_target());
            println!("  server   {}", r.info.label());
            println!("  user     {}", r.info.current_user);
            println!("  tls      {}", if r.info.tls { "yes" } else { "no" });
            println!("  connect  {:.1} ms", r.connect_time.as_secs_f64() * 1000.0);
            println!("  ping     {:.1} ms", r.ping_time.as_secs_f64() * 1000.0);
            Ok(ExitCode::SUCCESS)
        }
        Command::Databases { target, all } => {
            let s = connect(&target).await?;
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
            let s = connect(&target).await?;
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
        Command::Dump { target, databases, output, tables, no_data, no_structure, no_routines, no_triggers, no_events, gzip } => {
            let s = connect(&target).await?;
            let my = backup::mysql_session(&s)?;
            let mut opts = DumpOptions::for_database(databases[0].clone());
            opts.databases = databases.clone();
            opts.tables = tables;
            opts.data = !no_data;
            opts.structure = !no_structure;
            opts.routines = !no_routines;
            opts.triggers = !no_triggers;
            opts.events = !no_events;
            let path = output.unwrap_or_else(|| PathBuf::from(backup::backup_file_name(&databases.join("_"), gzip)));
            opts.gzip = gzip || path.extension().is_some_and(|e| e == "gz");
            let mut last = String::new();
            let stats = backup::dump_to_file(
                my,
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
                path.display(),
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
        Command::Restore { target, input, database, continue_on_error, yes } => {
            let s = connect(&target).await?;
            if s.profile().read_only {
                bail!("{} is a read-only connection", s.profile().name);
            }
            let what = database.as_deref().map(|d| format!("database {d} on ")).unwrap_or_default();
            confirm(yes, &format!("Restore {} into {what}{}?", input.display(), s.profile().display_target()))?;
            if let Some(lite) = s.as_sqlite() {
                lite.restore_from(&input).await?;
                println!("Restored {}", input.display());
                return Ok(ExitCode::SUCCESS);
            }
            let my = backup::mysql_session(&s)?;
            let opts = RestoreOptions { target_database: database, continue_on_error, ..Default::default() };
            let stats = backup::restore_file(my, &input, opts, &mut |_| {}, &CancelToken::default()).await?;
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
            Ok(if stats.ok() { ExitCode::SUCCESS } else { ExitCode::FAILURE })
        }
        Command::SchemaDiff { source, source_db, target, target_db, drops, apply, yes } => {
            let a = connect(&source).await?;
            let b = connect(&target).await?;
            let diff = compare_schemas(
                backup::mysql_session(&a)?,
                &source_db,
                backup::mysql_session(&b)?,
                &target_db,
                &SchemaCompareOptions::default(),
            )
            .await?;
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
                let r = diff
                    .apply(
                        backup::mysql_session(&b)?,
                        None,
                        sqlvanta_core::compare::schema::SyncOptions { include_drops: drops, ..Default::default() },
                        &CancelToken::default(),
                    )
                    .await?;
                eprintln!("{r:?}");
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::DataDiff { source, source_db, target, target_db, table, key } => {
            let a = connect(&source).await?;
            let b = connect(&target).await?;
            let opts = DataCompareOptions { key_columns: key, ..Default::default() };
            let d = compare_table(
                backup::mysql_session(&a)?,
                &source_db,
                backup::mysql_session(&b)?,
                &target_db,
                &table,
                &opts,
                &CancelToken::default(),
            )
            .await?;
            eprintln!(
                "{} source rows, {} target rows: {} to insert, {} to update, {} to delete, {} identical",
                d.source_rows, d.target_rows, d.inserts, d.updates, d.deletes, d.same
            );
            if !d.is_identical() {
                print!("{}", d.script());
            }
            Ok(ExitCode::SUCCESS)
        }
    }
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
    let (p, pw) = resolve(target)?;
    Session::connect(p, pw.as_deref()).await.map_err(Into::into)
}

/// Turn a URL or saved-connection name into a profile and password.
fn resolve(target: &str) -> Result<(ConnectionProfile, Option<String>)> {
    let env_pw = std::env::var("SQLVANTA_PASSWORD").ok();
    if target.contains("://") {
        let (p, pw) = ConnectionProfile::from_url("cli", target)?;
        let pw = pw.or(env_pw);
        return Ok(finish(p, pw));
    }
    for (p, pw) in profiles_from_env() {
        if p.name.eq_ignore_ascii_case(target) {
            return Ok(finish(p, pw.or(env_pw)));
        }
    }
    let dir = config::data_dir()?;
    let store = ProfileStore::load(&dir)?;
    let p = store
        .profiles
        .iter()
        .find(|p| p.name.eq_ignore_ascii_case(target))
        .cloned()
        .ok_or_else(|| anyhow!("no saved connection named {target:?} (and it is not a URL); see `sqlvanta-cli list`"))?;
    if env_pw.is_some() {
        return Ok(finish(p, env_pw));
    }
    if p.save_password && vault::exists(&dir) {
        let master = match std::env::var("SQLVANTA_MASTER_PASSWORD") {
            Ok(m) => m,
            Err(_) => rpassword::prompt_password("Master password: ")?,
        };
        let v = Vault::unlock(&dir, &master)?;
        if let Some(pw) = v.get(&p.id.to_string())? {
            return Ok((p, Some(pw.to_string())));
        }
    }
    Ok(finish(p, None))
}

fn finish(p: ConnectionProfile, pw: Option<String>) -> (ConnectionProfile, Option<String>) {
    if pw.is_none() && p.engine.is_networked() && io::stdin().is_terminal() {
        if let Ok(pw) = rpassword::prompt_password(format!("Password for {}: ", p.display_target())) {
            return (p, Some(pw));
        }
    }
    (p, pw)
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
