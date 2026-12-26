//! Replaying a script into PostgreSQL, SQL Server or SQLite on one
//! connection, so that session settings (`search_path`, `IDENTITY_INSERT`,
//! transactions) hold from statement to statement.

use std::io::BufRead;
use std::time::Instant;

use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

use super::split::{Flavor, Splitter};
use super::{fail_statement, RestoreOptions, RestoreProgress, RestoreStats};
use crate::db::CancelToken;
use crate::engine::{mssql::MsConn, oracle, oracle::OraConn, postgres::PgConn, Connection, Dialect, Session};
use crate::sql::classify::leading_keywords;
use crate::sql::splitter::{check_statement_size, read_line_capped, MAX_STATEMENT_BYTES};
use crate::{Error, Result};

enum Target {
    Postgres(PgConn),
    SqlServer(MsConn),
    Oracle(OraConn),
    /// Taken while a statement runs on a blocking thread.
    Sqlite(Option<rusqlite::Connection>),
}

impl Target {
    async fn run(&mut self, sql: &str) -> Result<()> {
        match self {
            Target::Postgres(c) => c.batch(sql).await,
            Target::SqlServer(c) => c.batch(sql).await,
            Target::Oracle(c) => {
                // Drops the SQL*Plus commands the script may carry.
                for st in oracle::split(sql) {
                    c.run(st.sql).await?;
                }
                Ok(())
            }
            Target::Sqlite(slot) => {
                let conn = slot.take().ok_or_else(|| Error::invalid("The database connection was lost"))?;
                let sql = sql.to_string();
                let (conn, result) = tokio::task::spawn_blocking(move || {
                    let result = conn.execute_batch(&sql);
                    (conn, result)
                })
                .await
                .map_err(|e| Error::invalid(e.to_string()))?;
                *slot = Some(conn);
                Ok(result?)
            }
        }
    }
}

/// A batch the dump marked as belonging to its own database: the mark is one of
/// the comment lines it starts with. Elsewhere it is data.
fn marked(batch: &str) -> bool {
    batch.lines().map(str::trim).take_while(|l| l.is_empty() || l.starts_with("--")).any(|l| l == super::mssql::DATABASE_MARK)
}

/// A script must not open other database files: the dump never does, and a
/// planted `ATTACH` would write into them.
fn deny_attach(conn: &mut rusqlite::Connection) -> Result<()> {
    conn.authorizer(Some(|context: AuthContext<'_>| match context.action {
        // An empty name is a temporary database, which `VACUUM` uses.
        AuthAction::Attach { filename } if !filename.is_empty() => Authorization::Deny,
        AuthAction::Detach { .. } => Authorization::Deny,
        _ => Authorization::Allow,
    }))?;
    Ok(())
}

/// Adapts the statements of a script to a chosen target database or schema.
struct Redirect {
    flavor: Flavor,
    target: Option<String>,
    /// The schema the script was made from.
    source: Option<String>,
}

fn pg_ident(name: &str) -> String {
    crate::engine::postgres::quote_ident(name)
}

/// The first quoted identifier of `text`, unescaped, with its length.
fn read_quoted(text: &str) -> Option<String> {
    let rest = text.strip_prefix('"')?;
    let mut out = String::new();
    let mut chars = rest.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '"' {
            if chars.peek() != Some(&'"') {
                return Some(out);
            }
            chars.next();
        }
        out.push(c);
    }
    None
}

fn set_schema(name: &str) -> String {
    format!("ALTER SESSION SET CURRENT_SCHEMA = {}", Dialect::Oracle.quote_ident(name))
}

impl Redirect {
    /// The statement to run, `None` to skip it.
    fn apply(&mut self, sql: String) -> Result<Option<String>> {
        let Some(target) = &self.target else { return Ok(Some(sql)) };
        let words = leading_keywords(&sql, 3);
        let word = |i: usize| words.get(i).map(String::as_str).unwrap_or("");
        match self.flavor {
            Flavor::Postgres => {
                if word(0) == "SET" && word(1) == "SEARCH_PATH" {
                    let source = sql.split_once('=').and_then(|(_, v)| read_quoted(v.trim_start()));
                    if let Some(found) = source {
                        if self.source.as_ref().is_some_and(|s| *s != found) {
                            return Err(Error::invalid("The script holds several schemas, so it cannot be restored into one other schema"));
                        }
                        self.source = Some(found);
                        return Ok(Some(format!("SET search_path = {}", pg_ident(target))));
                    }
                }
                let schema = word(1) == "SCHEMA" && matches!(word(0), "CREATE" | "DROP");
                let comment = word(0) == "COMMENT" && word(2) == "SCHEMA";
                Ok((!schema && !comment).then_some(sql))
            }
            Flavor::SqlServer => {
                let database = word(0) == "USE" || (matches!(word(0), "CREATE" | "DROP" | "ALTER") && word(1) == "DATABASE");
                Ok((!database && !marked(&sql)).then_some(sql))
            }
            Flavor::Oracle => {
                let text = sql.to_ascii_uppercase();
                if word(0) == "ALTER" && word(1) == "SESSION" && text.contains("CURRENT_SCHEMA") {
                    let found = sql.split_once('=').and_then(|(_, v)| read_quoted(v.trim_start()));
                    if let Some(found) = found {
                        if self.source.as_ref().is_some_and(|s| *s != found) {
                            return Err(Error::invalid("The script holds several schemas, so it cannot be restored into one other schema"));
                        }
                        self.source = Some(found);
                        return Ok(Some(set_schema(&Dialect::Oracle.new_name(target))));
                    }
                }
                Ok(Some(sql))
            }
            Flavor::Sqlite => Ok(Some(sql)),
        }
    }
}

pub(super) async fn restore(
    session: &Session,
    mut reader: impl BufRead + Send,
    opts: RestoreOptions,
    progress: &mut (dyn FnMut(RestoreProgress) + Send),
    cancel: &CancelToken,
) -> Result<RestoreStats> {
    let started = Instant::now();
    if session.profile().read_only {
        return Err(Error::invalid(format!("{} is a read-only connection", session.profile().name)));
    }
    let wanted = opts.target_database.as_deref().filter(|t| !t.is_empty());
    let (mut target, flavor) = match session.conn().await? {
        Connection::Postgres(c) => {
            if let Some(schema) = wanted {
                c.batch(&format!("CREATE SCHEMA IF NOT EXISTS {0}; SET search_path = {0}", pg_ident(schema))).await?;
            }
            (Target::Postgres(c), Flavor::Postgres)
        }
        Connection::SqlServer(mut c) => {
            if let Some(db) = wanted {
                let (ident, name) = (super::mssql::quote(db), super::mssql::nliteral(db));
                c.batch(&format!("IF DB_ID({name}) IS NULL CREATE DATABASE {ident}")).await?;
                c.batch(&format!("USE {ident}")).await?;
            }
            (Target::SqlServer(c), Flavor::SqlServer)
        }
        Connection::Sqlite(c) => {
            if wanted.is_some() {
                return Err(Error::invalid("A SQLite script is restored into the database file of the connection"));
            }
            drop(c);
            let lite = session.as_sqlite().ok_or_else(|| Error::invalid("Not a SQLite connection"))?;
            let mut conn = lite.separate().await?;
            deny_attach(&mut conn)?;
            (Target::Sqlite(Some(conn)), Flavor::Sqlite)
        }
        Connection::MySql(_) => return Err(Error::invalid("MySQL scripts use the MySQL restore")),
        Connection::Oracle(c) => {
            if let Some(schema) = wanted {
                let name = if opts.exact_schema { schema.to_string() } else { Dialect::Oracle.new_name(schema) };
                c.run(set_schema(&name)).await?;
            }
            (Target::Oracle(c), Flavor::Oracle)
        }
    };
    let mut redirect = Redirect { flavor, target: wanted.map(str::to_string), source: None };
    let mut splitter = Splitter::new(flavor);
    let mut stats = RestoreStats::default();
    let mut line = Vec::new();
    let mut ended = false;
    let report = |stats: &RestoreStats| RestoreProgress {
        statements: stats.statements,
        errors: stats.error_count,
        bytes_read: stats.bytes_read,
        total_bytes: opts.total_bytes,
    };
    let mut reported = Instant::now();
    while !ended && !stats.aborted && !stats.cancelled {
        line.clear();
        let n = read_line_capped(&mut reader, &mut line, MAX_STATEMENT_BYTES)?;
        let statements = if n == 0 {
            ended = true;
            splitter.finish().into_iter().collect()
        } else {
            stats.bytes_read += n as u64;
            let mut text = String::from_utf8_lossy(&line);
            // A byte order mark left by an editor.
            if stats.bytes_read == n as u64 && text.starts_with('\u{feff}') {
                text = text.trim_start_matches('\u{feff}').to_string().into();
            }
            let done = splitter.push_line(&text);
            check_statement_size(splitter.buffered(), MAX_STATEMENT_BYTES)?;
            done
        };
        for sql in statements {
            if cancel.is_cancelled() {
                stats.cancelled = true;
                break;
            }
            let Some(sql) = redirect.apply(sql)? else {
                stats.skipped += 1;
                continue;
            };
            stats.statements += 1;
            let copy = flavor == Flavor::Postgres
                && leading_keywords(&sql, 1).first().is_some_and(|w| w == "COPY")
                && sql.to_ascii_uppercase().contains("FROM STDIN");
            let result = if copy {
                Err(Error::invalid("COPY data blocks are not supported: make the dump with INSERT statements (pg_dump --inserts)"))
            } else {
                target.run(&sql).await
            };
            if let Err(e) = result {
                if e.is_connection_lost() {
                    return Err(e);
                }
                if !fail_statement(&mut stats, &opts, &sql, &e)? {
                    break;
                }
            }
            if stats.statements % 200 == 0 || reported.elapsed().as_millis() > 300 {
                reported = Instant::now();
                progress(report(&stats));
            }
        }
        if cancel.is_cancelled() {
            stats.cancelled = true;
        }
    }
    // Views and code created before what they use become valid on first use;
    // what still is invalid after compiling is reported.
    if let Target::Oracle(c) = &target {
        if !stats.cancelled && !stats.aborted {
            c.run("COMMIT").await?;
            for name in crate::engine::oracle::compile_invalid(c).await? {
                stats.error_count += 1;
                stats.failed.push(super::FailedStatement {
                    index: stats.statements,
                    sql: name.clone(),
                    error: format!("{name} is invalid after the restore: see USER_ERRORS"),
                });
            }
        }
    }
    // An SQLite script runs in one transaction: a stopped run leaves nothing.
    if let Target::Sqlite(Some(conn)) = &target {
        if !conn.is_autocommit() {
            let _ = conn.execute_batch("ROLLBACK");
            stats.rolled_back = true;
        }
    }
    progress(report(&stats));
    stats.duration = started.elapsed();
    Ok(stats)
}
