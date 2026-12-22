//! The commands that make sense for MongoDB and Redis / Valkey.

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use sqlvanta_core::db::CancelToken;
use sqlvanta_core::engine::Session;
use sqlvanta_core::kv::commands::{self, Outcome};
use sqlvanta_core::mongo::shell::{self, Action};
use sqlvanta_core::mongo::{json, MongoSession};

/// The database a Redis profile starts in, or the one named.
fn redis_db(session: &Session, database: Option<&str>) -> Result<u32> {
    let name = database.unwrap_or(&session.profile().database);
    if name.is_empty() {
        return Ok(0);
    }
    name.parse().with_context(|| format!("Redis databases are numbers, not {name:?}"))
}

pub async fn databases(session: &Session, all: bool) -> Result<()> {
    if let Some(m) = session.as_mongo() {
        for d in m.databases().await? {
            if all || !matches!(d.name.as_str(), "admin" | "config" | "local") {
                println!("{}", d.name);
            }
        }
    } else if let Some(r) = session.as_redis() {
        let (total, used) = r.databases().await?;
        for db in 0..total {
            match used.get(&db) {
                Some(keys) => println!("{db:<4} {keys:>12} keys"),
                None if all => println!("{db:<4} {:>12} keys", 0),
                None => {}
            }
        }
    }
    Ok(())
}

/// Collections of a MongoDB database, or the keys of a Redis one.
pub async fn tables(session: &Session, database: &str) -> Result<()> {
    if let Some(m) = session.as_mongo() {
        for c in m.collections(database).await? {
            println!("{:<40} {}", c.name, c.kind);
        }
    } else if let Some(r) = session.as_redis() {
        let db = redis_db(session, Some(database))?;
        let mut out = std::io::stdout();
        let mut cursor = 0;
        loop {
            let page = r.scan(db, cursor, "", None, 1000).await?;
            for k in page.keys {
                writeln!(out, "{:<8} {}", k.kind.name(), commands::quoted(&k.key))?;
            }
            cursor = page.cursor;
            if cursor == 0 {
                break;
            }
        }
    }
    Ok(())
}

async fn mongo_statement(m: &MongoSession, database: &mut String, text: &str, limit: usize) -> Result<()> {
    let statement = shell::parse(text)?;
    let db = statement.database.clone().unwrap_or_else(|| database.clone());
    match statement.action {
        Action::Use(name) => *database = name,
        Action::Databases => {
            for d in m.databases().await? {
                println!("{}", d.name);
            }
        }
        Action::Run { command, cursor } => {
            if let Some(verbosity) = statement.explain {
                println!("{}", json::pretty_document(&m.explain(&db, command, &verbosity).await?));
            } else {
                let reply = m.run(&db, command, cursor, limit, "").await?;
                for d in &reply.documents {
                    println!("{}", json::compact_document(d));
                }
                if reply.truncated {
                    eprintln!("(output limited to {limit} documents)");
                }
            }
        }
    }
    Ok(())
}

/// Run mongosh-like statements, or Redis commands one per line. Returns
/// whether all of them worked.
pub async fn query(session: &Session, text: &str, database: Option<&str>, limit: usize, go_on: bool) -> Result<bool> {
    let mut ok = true;
    if let Some(m) = session.as_mongo() {
        let mut database = database.unwrap_or(&session.profile().database).to_string();
        if database.is_empty() {
            database = "test".into();
        }
        for range in shell::split(text) {
            let statement = &text[range.clone()];
            if let Err(e) = mongo_statement(m, &mut database, statement, limit).await {
                eprintln!("line {}: {e}", text[..range.start].matches('\n').count() + 1);
                ok = false;
                if !go_on {
                    break;
                }
            }
        }
    } else if let Some(r) = session.as_redis() {
        let mut conn = r.dedicated(redis_db(session, database)?).await?;
        for (n, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let result = async {
                let args = commands::split(line)?;
                r.console(&mut conn, &args).await
            }
            .await;
            match result {
                Ok(Outcome::Reply(reply)) => println!("{reply}"),
                Ok(Outcome::Selected(db)) => conn = r.dedicated(db).await?,
                Err(e) => {
                    eprintln!("line {}: {e}", n + 1);
                    ok = false;
                    if !go_on {
                        break;
                    }
                }
            }
        }
    }
    Ok(ok)
}

/// MongoDB: one database as a zip backup. Redis: one database's keys as JSON.
pub async fn dump(session: &Session, databases: &[String], collections: Option<Vec<String>>, output: Option<PathBuf>) -> Result<()> {
    let cancel = CancelToken::default();
    if let Some(m) = session.as_mongo() {
        let [database] = databases else { bail!("name the one database to back up") };
        let path = output.unwrap_or_else(|| PathBuf::from(format!("{database}.mongo.zip")));
        let only = collections.unwrap_or_default();
        let count = m.backup(database, &only, &path, &cancel, |_, _| {}).await?;
        println!("Wrote {} ({count} documents)", path.display());
    } else if let Some(r) = session.as_redis() {
        if databases.len() > 1 || collections.is_some() {
            bail!("Redis exports one database at a time, all of its keys");
        }
        let db = redis_db(session, databases.first().map(String::as_str))?;
        let path = output.unwrap_or_else(|| PathBuf::from(format!("redis-db{db}.json")));
        let keys = r.keys_matching(db, "*").await?;
        let count = r.export(db, keys, &path, &cancel, |_| {}).await?;
        println!("Wrote {} ({count} keys)", path.display());
    }
    Ok(())
}

pub async fn restore(session: &Session, input: &Path, database: Option<&str>) -> Result<()> {
    let cancel = CancelToken::default();
    if let Some(m) = session.as_mongo() {
        let database = match database {
            Some(d) => d.to_string(),
            None => sqlvanta_core::mongo::files::read_manifest(input)?.database,
        };
        let count = m.restore(&database, input, &[], false, &cancel, |_, _| {}).await?;
        println!("Restored {count} documents into {database}");
    } else if let Some(r) = session.as_redis() {
        let report = r.import(redis_db(session, database)?, input, false, &cancel, |_| {}).await?;
        println!("{} keys written, {} existing keys left alone", report.written, report.skipped);
    }
    Ok(())
}
