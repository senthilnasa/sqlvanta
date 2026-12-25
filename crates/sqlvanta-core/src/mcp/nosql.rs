//! MongoDB and Redis: reading only, from a list of commands.

use mongodb::bson::{Bson, Document};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::kv::commands::{self, Outcome};
use crate::mongo::shell::{self, Action};
use crate::mongo::{json as mongo_json, MongoSession};

use super::run::{cut_text, unless_stopped, Open, REPLY_LIMIT};

const MONGO: [&str; 8] = ["find", "aggregate", "count", "distinct", "listCollections", "listIndexes", "collStats", "dbStats"];
/// Stages and operators that write or run server-side JavaScript.
const MONGO_FORBIDDEN: [&str; 5] = ["$out", "$merge", "$where", "$function", "$accumulator"];
const REDIS: [&str; 34] = [
    "get",
    "mget",
    "strlen",
    "getrange",
    "exists",
    "type",
    "ttl",
    "pttl",
    "hget",
    "hgetall",
    "hkeys",
    "hvals",
    "hlen",
    "hmget",
    "hscan",
    "lrange",
    "llen",
    "lindex",
    "smembers",
    "scard",
    "sismember",
    "sscan",
    "zrange",
    "zcard",
    "zscore",
    "zrank",
    "zscan",
    "zcount",
    "xrange",
    "xrevrange",
    "xlen",
    "scan",
    "dbsize",
    "bitcount",
];

fn uses(value: &Bson, keys: &[&str]) -> bool {
    match value {
        Bson::Document(d) => d.iter().any(|(k, v)| keys.contains(&k.as_str()) || uses(v, keys)),
        Bson::Array(a) => a.iter().any(|v| uses(v, keys)),
        Bson::JavaScriptCode(_) | Bson::JavaScriptCodeWithScope(_) => true,
        _ => false,
    }
}

/// The command of one mongosh-like statement, if it only reads.
fn mongo_command(text: &str) -> Result<(Option<String>, Document, bool), String> {
    let statements = shell::split(text);
    let [only] = statements.as_slice() else { return Err("Refused: send one statement at a time".into()) };
    let statement = shell::parse(&text[only.clone()]).map_err(|e| e.to_string())?;
    let Action::Run { command, cursor } = statement.action else {
        return Err("Refused: use the list_databases tool and the database argument".into());
    };
    let name = command.keys().next().cloned().unwrap_or_default();
    if statement.explain.is_some() || !MONGO.contains(&name.as_str()) || shell::is_write(&command) {
        return Err(format!("Refused: only {} are available", MONGO.join(", ")));
    }
    if uses(&Bson::Document(command.clone()), &MONGO_FORBIDDEN) {
        return Err(format!("Refused: {} are not available", MONGO_FORBIDDEN.join(", ")));
    }
    Ok((statement.database, command, cursor))
}

fn rows(values: impl Iterator<Item = String>) -> (Vec<Value>, bool) {
    let mut size = 0;
    let mut out = Vec::new();
    for v in values {
        size += v.len();
        if size > REPLY_LIMIT {
            return (out, true);
        }
        out.push(Value::String(v));
    }
    (out, false)
}

fn documents(documents: &[Document], truncated: bool) -> Value {
    let (documents, cut) = rows(documents.iter().map(mongo_json::compact_document));
    json!({ "row_count": documents.len(), "documents": documents, "truncated": truncated || cut })
}

/// What a tool asked of MongoDB.
pub(super) struct MongoRequest<'a> {
    pub text: &'a str,
    pub database: Option<&'a str>,
    pub limit: usize,
    pub timeout_secs: u64,
    /// Explain instead of running.
    pub plan: bool,
}

pub(super) async fn mongo(open: &Open, m: &MongoSession, q: MongoRequest<'_>, stop: &CancellationToken) -> Result<Value, String> {
    let (named, mut command, cursor) = mongo_command(q.text)?;
    let db = named.or_else(|| q.database.map(str::to_string)).unwrap_or_else(|| open.session.profile().database.clone());
    let db = if db.is_empty() { "test".to_string() } else { db };
    if q.plan {
        let explained = unless_stopped(stop, m.explain(&db, command, "queryPlanner")).await?;
        let explained = explained.map_err(|e| open.clean(e))?;
        return Ok(json!({ "plan": cut_text(&mongo_json::compact_document(&explained)) }));
    }
    // The server stops it too, should the connection be dropped.
    command.insert("maxTimeMS", i64::try_from(q.timeout_secs * 1000).unwrap_or(i64::MAX));
    let reply = unless_stopped(stop, m.run(&db, command, cursor, q.limit, "")).await?.map_err(|e| open.clean(e))?;
    Ok(documents(&reply.documents, reply.truncated))
}

pub(super) async fn redis(open: &Open, line: &str, database: Option<&str>, stop: &CancellationToken) -> Result<Value, String> {
    let r = open.session.as_redis().ok_or("This is not a Redis connection")?;
    let args = commands::split(line).map_err(|e| e.to_string())?;
    let name = args.first().map(|a| String::from_utf8_lossy(a).to_ascii_lowercase()).unwrap_or_default();
    if line.contains('\n') || !REDIS.contains(&name.as_str()) || commands::is_write(&args) {
        return Err(format!("Refused: only these commands are available, one at a time: {}", REDIS.join(" ")));
    }
    let db = match database {
        Some(d) => d.parse().map_err(|_| "Redis databases are numbers".to_string())?,
        None => r.home(),
    };
    let reply = unless_stopped(stop, async {
        let mut conn = r.dedicated(db).await?;
        r.console(&mut conn, &args).await
    })
    .await?
    .map_err(|e| open.clean(e))?;
    let Outcome::Reply(reply) = reply else { return Ok(json!({ "reply": "OK" })) };
    let cut = reply.len() > REPLY_LIMIT;
    let end = (0..=REPLY_LIMIT.min(reply.len())).rev().find(|&i| reply.is_char_boundary(i)).unwrap_or(0);
    Ok(json!({ "reply": &reply[..end], "truncated": cut }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_reading_commands() {
        for q in ["db.users.find({a: {$gt: 1}})", "db.users.aggregate([{$group: {_id: '$a'}}])", "db.users.countDocuments({})"] {
            mongo_command(q).unwrap_or_else(|e| panic!("{q}: {e}"));
        }
        for q in [
            "db.users.insertOne({})",
            "db.users.drop()",
            "db.users.aggregate([{$out: 'x'}])",
            "db.users.aggregate([{$facet: {a: [{$merge: 'x'}]}}])",
            "db.users.find({$where: 'sleep(1)'})",
            "db.users.find(); db.users.drop()",
            "db.runCommand({shutdown: 1})",
        ] {
            assert!(mongo_command(q).is_err(), "{q}");
        }
    }
}
