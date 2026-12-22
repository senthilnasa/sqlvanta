//! Browsing and editing keys. Keys are found with `SCAN`, never `KEYS`, and
//! large values are read a page at a time.

use std::collections::HashMap;

use redis::Value;

use super::{info_field, RedisSession};
use crate::{Error, Result};

/// Largest string read without asking for all of it.
pub const STRING_PREVIEW: u64 = 1 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub enum KeyType {
    #[default]
    String,
    Hash,
    List,
    Set,
    ZSet,
    Stream,
    /// A type of a module; only its name is known.
    Other,
}

impl KeyType {
    pub const ALL: [KeyType; 6] = [KeyType::String, KeyType::Hash, KeyType::List, KeyType::Set, KeyType::ZSet, KeyType::Stream];

    pub fn name(self) -> &'static str {
        match self {
            KeyType::String => "string",
            KeyType::Hash => "hash",
            KeyType::List => "list",
            KeyType::Set => "set",
            KeyType::ZSet => "zset",
            KeyType::Stream => "stream",
            KeyType::Other => "other",
        }
    }

    pub fn parse(name: &str) -> Self {
        Self::ALL.into_iter().find(|t| t.name() == name).unwrap_or(KeyType::Other)
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct KeyInfo {
    pub key: Vec<u8>,
    pub kind: KeyType,
    /// Seconds to live; `None` = does not expire.
    pub ttl: Option<u64>,
    /// Bytes of memory, when the server tells.
    pub memory: Option<u64>,
}

/// A step of a key scan.
#[derive(Debug, Clone, Default)]
pub struct ScanPage {
    pub keys: Vec<KeyInfo>,
    /// Pass to the next call; 0 when the whole database has been seen.
    pub cursor: u64,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct StreamEntry {
    pub id: String,
    pub fields: Vec<(Vec<u8>, Vec<u8>)>,
}

/// Part of a value. `Cursor` values are passed back to read the next part.
#[derive(Debug, Clone, PartialEq)]
pub enum Content {
    /// `truncated` when only the start of a large string was read.
    String {
        value: Vec<u8>,
        length: u64,
        truncated: bool,
    },
    Hash {
        fields: Vec<(Vec<u8>, Vec<u8>)>,
        length: u64,
        cursor: u64,
    },
    List {
        items: Vec<Vec<u8>>,
        length: u64,
        start: u64,
    },
    Set {
        members: Vec<Vec<u8>>,
        length: u64,
        cursor: u64,
    },
    ZSet {
        members: Vec<(Vec<u8>, f64)>,
        length: u64,
        start: u64,
    },
    Stream {
        entries: Vec<StreamEntry>,
        length: u64,
        more: bool,
    },
    Other,
}

/// Where the next page of a value starts.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Position {
    /// Cursor of a hash or set, index of a list or sorted set.
    pub at: u64,
    /// Last id of a stream page.
    pub after: String,
    /// Only hash fields and set members matching this pattern.
    pub pattern: String,
}

/// A change to one key.
#[derive(Debug, Clone, PartialEq)]
pub enum Edit {
    /// Replace a string, keeping its time to live.
    SetString(Vec<u8>),
    /// Add or change a field; `old_field` is removed when the name changed.
    SetField {
        old_field: Option<Vec<u8>>,
        field: Vec<u8>,
        value: Vec<u8>,
    },
    RemoveFields(Vec<Vec<u8>>),
    /// Change the element at `index`, if it still is `old`.
    SetItem {
        index: u64,
        old: Vec<u8>,
        value: Vec<u8>,
    },
    /// Remove the element at `index`, if it still is `old`.
    RemoveItem {
        index: u64,
        old: Vec<u8>,
    },
    PushItem {
        value: Vec<u8>,
        front: bool,
    },
    /// Add a member, removing `old` when it was edited.
    SetMember {
        old: Option<Vec<u8>>,
        member: Vec<u8>,
    },
    RemoveMembers(Vec<Vec<u8>>),
    SetScored {
        old: Option<Vec<u8>>,
        member: Vec<u8>,
        score: f64,
    },
    RemoveScored(Vec<Vec<u8>>),
    AddEntry {
        id: String,
        fields: Vec<(Vec<u8>, Vec<u8>)>,
    },
    RemoveEntries(Vec<String>),
}

/// Changes an element only if it is still the one that was shown.
const LIST_SCRIPT: &str = "if redis.call('LINDEX', KEYS[1], ARGV[1]) ~= ARGV[2] then return 0 end \
    redis.call('LSET', KEYS[1], ARGV[1], ARGV[3]) return 1";
const LIST_REMOVE_SCRIPT: &str = "if redis.call('LINDEX', KEYS[1], ARGV[1]) ~= ARGV[2] then return 0 end \
    redis.call('LSET', KEYS[1], ARGV[1], ARGV[3]) redis.call('LREM', KEYS[1], 1, ARGV[3]) return 1";

fn pairs(flat: Vec<Vec<u8>>) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut it = flat.into_iter();
    std::iter::from_fn(|| Some((it.next()?, it.next()?))).collect()
}

fn bytes(v: Value) -> Vec<u8> {
    match v {
        Value::BulkString(b) => b,
        Value::SimpleString(s) => s.into_bytes(),
        Value::Int(n) => n.to_string().into_bytes(),
        Value::Double(f) => f.to_string().into_bytes(),
        Value::Okay => b"OK".to_vec(),
        _ => Vec::new(),
    }
}

fn items(v: Value) -> Vec<Value> {
    match v {
        Value::Array(a) | Value::Set(a) => a,
        Value::Map(m) => m.into_iter().flat_map(|(k, v)| [k, v]).collect(),
        _ => Vec::new(),
    }
}

fn entries(v: Value) -> Vec<StreamEntry> {
    items(v)
        .into_iter()
        .map(|e| {
            let mut parts = items(e).into_iter();
            let id = String::from_utf8_lossy(&parts.next().map(bytes).unwrap_or_default()).into_owned();
            let fields = pairs(parts.next().map(items).unwrap_or_default().into_iter().map(bytes).collect());
            StreamEntry { id, fields }
        })
        .collect()
}

impl RedisSession {
    /// Number of databases and, for those with keys, how many.
    pub async fn databases(&self) -> Result<(u32, HashMap<u32, u64>)> {
        let home = self.home();
        let configured: Result<Vec<String>> = self.query(home, redis::cmd("CONFIG").arg("GET").arg("databases")).await;
        // Many hosted servers forbid CONFIG.
        let total = configured.ok().and_then(|v| v.get(1)?.parse().ok()).unwrap_or(16);
        let info: Vec<u8> = self.query(home, redis::cmd("INFO").arg("keyspace")).await.unwrap_or_default();
        let info = String::from_utf8_lossy(&info);
        let count = |db: u32| info_field(&info, &format!("db{db}"))?.split(',').next()?.strip_prefix("keys=")?.parse().ok();
        let used: HashMap<u32, u64> = (0..total.max(home + 1)).filter_map(|db| Some((db, count(db)?))).collect();
        let total = if self.cluster { 1 } else { total.max(home + 1) };
        Ok((total, used))
    }

    pub async fn size(&self, db: u32) -> Result<u64> {
        self.query(db, &redis::cmd("DBSIZE")).await
    }

    /// Scan until `want` keys are found, the database ends, or a fair amount
    /// of work has been done (the caller goes on with the returned cursor).
    pub async fn scan(&self, db: u32, cursor: u64, pattern: &str, kind: Option<KeyType>, want: usize) -> Result<ScanPage> {
        let mut found: Vec<Vec<u8>> = Vec::new();
        let mut cursor = cursor;
        for round in 0.. {
            let mut c = redis::cmd("SCAN");
            c.arg(cursor).arg("COUNT").arg(1000);
            if !pattern.is_empty() && pattern != "*" {
                c.arg("MATCH").arg(pattern);
            }
            if let Some(t) = kind {
                c.arg("TYPE").arg(t.name());
            }
            let (next, keys): (u64, Vec<Vec<u8>>) = self.query(db, &c).await?;
            found.extend(keys);
            cursor = next;
            if cursor == 0 || found.len() >= want || round >= 200 {
                break;
            }
        }
        Ok(ScanPage { keys: self.describe(db, found).await?, cursor })
    }

    /// Type, time to live and memory of each key; keys that have gone are
    /// left out.
    pub async fn describe(&self, db: u32, keys: Vec<Vec<u8>>) -> Result<Vec<KeyInfo>> {
        let mut out = Vec::with_capacity(keys.len());
        for chunk in keys.chunks(500) {
            let mut pipe = redis::pipe();
            for k in chunk {
                pipe.cmd("TYPE").arg(k.as_slice());
                pipe.cmd("PTTL").arg(k.as_slice());
            }
            let replies: Vec<Value> = self.pipeline(db, &pipe).await?;
            // Separate, as some users may not ask for memory use.
            let mut memory = redis::pipe();
            for k in chunk {
                memory.cmd("MEMORY").arg("USAGE").arg(k.as_slice());
            }
            let memory: Vec<Option<u64>> = self.pipeline(db, &memory).await.unwrap_or_default();
            for (i, (k, r)) in chunk.iter().zip(replies.chunks(2)).enumerate() {
                let kind = String::from_utf8_lossy(&bytes(r[0].clone())).into_owned();
                if kind == "none" {
                    continue;
                }
                let ttl = match r.get(1) {
                    Some(Value::Int(ms)) if *ms >= 0 => Some((*ms as u64).div_ceil(1000)),
                    _ => None,
                };
                out.push(KeyInfo { key: k.clone(), kind: KeyType::parse(&kind), ttl, memory: memory.get(i).copied().flatten() });
            }
        }
        Ok(out)
    }

    /// One key, or `None` when it does not exist.
    pub async fn key_info(&self, db: u32, key: &[u8]) -> Result<Option<KeyInfo>> {
        Ok(self.describe(db, vec![key.to_vec()]).await?.into_iter().next())
    }

    /// Read a page of a value. `all` reads a large string completely.
    pub async fn read(&self, db: u32, key: &[u8], kind: KeyType, from: &Position, count: u64, all: bool) -> Result<Content> {
        let cmd = |name: &str| {
            let mut c = redis::cmd(name);
            c.arg(key);
            c
        };
        let count = count.max(1);
        let matching = |c: &mut redis::Cmd| {
            if !from.pattern.is_empty() {
                c.arg("MATCH").arg(&from.pattern);
            }
        };
        Ok(match kind {
            KeyType::String => {
                let length: u64 = self.query(db, &cmd("STRLEN")).await?;
                let truncated = !all && length > STRING_PREVIEW;
                let value = if truncated {
                    self.query(db, cmd("GETRANGE").arg(0).arg(STRING_PREVIEW - 1)).await?
                } else {
                    self.query::<Option<Vec<u8>>>(db, &cmd("GET")).await?.ok_or_else(|| Error::invalid("The key is no longer there"))?
                };
                Content::String { value, length, truncated }
            }
            KeyType::Hash => {
                let length = self.query(db, &cmd("HLEN")).await?;
                let (mut cursor, mut fields) = (from.at, Vec::new());
                loop {
                    let mut c = cmd("HSCAN");
                    c.arg(cursor).arg("COUNT").arg(count);
                    matching(&mut c);
                    let (next, flat): (u64, Vec<Vec<u8>>) = self.query(db, &c).await?;
                    fields.extend(pairs(flat));
                    cursor = next;
                    if cursor == 0 || fields.len() as u64 >= count {
                        break;
                    }
                }
                Content::Hash { fields, length, cursor }
            }
            KeyType::Set => {
                let length = self.query(db, &cmd("SCARD")).await?;
                let (mut cursor, mut members) = (from.at, Vec::new());
                loop {
                    let mut c = cmd("SSCAN");
                    c.arg(cursor).arg("COUNT").arg(count);
                    matching(&mut c);
                    let (next, found): (u64, Vec<Vec<u8>>) = self.query(db, &c).await?;
                    members.extend(found);
                    cursor = next;
                    if cursor == 0 || members.len() as u64 >= count {
                        break;
                    }
                }
                Content::Set { members, length, cursor }
            }
            KeyType::List => {
                let length = self.query(db, &cmd("LLEN")).await?;
                let items = self.query(db, cmd("LRANGE").arg(from.at).arg(from.at + count - 1)).await?;
                Content::List { items, length, start: from.at }
            }
            KeyType::ZSet => {
                let length = self.query(db, &cmd("ZCARD")).await?;
                let flat: Value = self.query(db, cmd("ZRANGE").arg(from.at).arg(from.at + count - 1).arg("WITHSCORES")).await?;
                let flat: Vec<Vec<u8>> = items(flat).into_iter().map(bytes).collect();
                let score = |s: &[u8]| String::from_utf8_lossy(s).parse().unwrap_or(f64::NAN);
                let members = pairs(flat).into_iter().map(|(m, s)| (m, score(&s))).collect();
                Content::ZSet { members, length, start: from.at }
            }
            KeyType::Stream => {
                let length = self.query(db, &cmd("XLEN")).await?;
                let start = if from.after.is_empty() { "-".to_string() } else { format!("({}", from.after) };
                let reply: Value = self.query(db, cmd("XRANGE").arg(start).arg("+").arg("COUNT").arg(count + 1)).await?;
                let mut found = entries(reply);
                let more = found.len() as u64 > count;
                found.truncate(count as usize);
                Content::Stream { entries: found, length, more }
            }
            KeyType::Other => Content::Other,
        })
    }

    pub async fn edit(&self, db: u32, key: &[u8], edit: &Edit) -> Result<()> {
        self.writable()?;
        let cmd = |name: &str| {
            let mut c = redis::cmd(name);
            c.arg(key);
            c
        };
        let changed = || Error::invalid("The list changed meanwhile; reload it and try again");
        match edit {
            Edit::SetString(v) => {
                let mut c = cmd("SET");
                c.arg(v.as_slice());
                if self.info.major >= 6 {
                    c.arg("KEEPTTL");
                }
                self.query(db, &c).await
            }
            Edit::SetField { old_field, field, value } => {
                let mut pipe = redis::pipe();
                pipe.atomic();
                if let Some(old) = old_field.as_ref().filter(|o| *o != field) {
                    pipe.cmd("HDEL").arg(key).arg(old.as_slice()).ignore();
                }
                pipe.cmd("HSET").arg(key).arg(field.as_slice()).arg(value.as_slice()).ignore();
                self.pipeline(db, &pipe).await
            }
            Edit::RemoveFields(f) => self.query(db, cmd("HDEL").arg(f)).await,
            Edit::SetItem { index, old, value } => {
                let done: i64 = self
                    .query(db, redis::cmd("EVAL").arg(LIST_SCRIPT).arg(1).arg(key).arg(index).arg(old.as_slice()).arg(value.as_slice()))
                    .await?;
                if done == 1 {
                    Ok(())
                } else {
                    Err(changed())
                }
            }
            Edit::RemoveItem { index, old } => {
                let mark = format!("\0sqlvanta-removed-{}", uuid::Uuid::new_v4());
                let mut c = redis::cmd("EVAL");
                c.arg(LIST_REMOVE_SCRIPT).arg(1).arg(key).arg(index).arg(old.as_slice()).arg(mark);
                if self.query::<i64>(db, &c).await? == 1 {
                    Ok(())
                } else {
                    Err(changed())
                }
            }
            Edit::PushItem { value, front } => self.query(db, cmd(if *front { "LPUSH" } else { "RPUSH" }).arg(value.as_slice())).await,
            Edit::SetMember { old, member } => {
                let mut pipe = redis::pipe();
                pipe.atomic();
                if let Some(old) = old.as_ref().filter(|o| *o != member) {
                    pipe.cmd("SREM").arg(key).arg(old.as_slice()).ignore();
                }
                pipe.cmd("SADD").arg(key).arg(member.as_slice()).ignore();
                self.pipeline(db, &pipe).await
            }
            Edit::RemoveMembers(m) => self.query(db, cmd("SREM").arg(m)).await,
            Edit::SetScored { old, member, score } => {
                if score.is_nan() {
                    return Err(Error::invalid("The score must be a number, inf or -inf"));
                }
                let mut pipe = redis::pipe();
                pipe.atomic();
                if let Some(old) = old.as_ref().filter(|o| *o != member) {
                    pipe.cmd("ZREM").arg(key).arg(old.as_slice()).ignore();
                }
                pipe.cmd("ZADD").arg(key).arg(*score).arg(member.as_slice()).ignore();
                self.pipeline(db, &pipe).await
            }
            Edit::RemoveScored(m) => self.query(db, cmd("ZREM").arg(m)).await,
            Edit::AddEntry { id, fields } => {
                if fields.is_empty() {
                    return Err(Error::invalid("A stream entry needs at least one field"));
                }
                let id = if id.trim().is_empty() { "*" } else { id.trim() };
                let mut c = cmd("XADD");
                c.arg(id);
                fields.iter().for_each(|(f, v)| {
                    c.arg(f.as_slice()).arg(v.as_slice());
                });
                self.query(db, &c).await
            }
            Edit::RemoveEntries(ids) => self.query(db, cmd("XDEL").arg(ids)).await,
        }
    }

    /// Create a key holding one element; refused when it exists.
    pub async fn create(&self, db: u32, key: &[u8], edit: &Edit) -> Result<()> {
        self.writable()?;
        if self.key_info(db, key).await?.is_some() {
            return Err(Error::invalid("A key with this name already exists"));
        }
        self.edit(db, key, edit).await
    }

    pub async fn rename(&self, db: u32, key: &[u8], to: &[u8]) -> Result<()> {
        self.writable()?;
        let done: i64 = self.query(db, redis::cmd("RENAMENX").arg(key).arg(to)).await?;
        if done == 1 {
            Ok(())
        } else {
            Err(Error::invalid("A key with the new name already exists"))
        }
    }

    pub async fn delete(&self, db: u32, keys: &[Vec<u8>]) -> Result<u64> {
        self.writable()?;
        let mut total = 0;
        for chunk in keys.chunks(1000) {
            // UNLINK frees large values in the background (Redis 4+).
            total += self.query::<u64>(db, redis::cmd("UNLINK").arg(chunk)).await?;
        }
        Ok(total)
    }

    /// Delete every key matching a pattern, found with `SCAN`.
    pub async fn delete_matching(&self, db: u32, pattern: &str, kind: Option<KeyType>) -> Result<u64> {
        self.writable()?;
        let (mut cursor, mut total) = (0_u64, 0);
        loop {
            let mut c = redis::cmd("SCAN");
            c.arg(cursor).arg("COUNT").arg(1000).arg("MATCH").arg(pattern);
            if let Some(t) = kind {
                c.arg("TYPE").arg(t.name());
            }
            let (next, keys): (u64, Vec<Vec<u8>>) = self.query(db, &c).await?;
            if !keys.is_empty() {
                total += self.delete(db, &keys).await?;
            }
            cursor = next;
            if cursor == 0 {
                return Ok(total);
            }
        }
    }

    /// Set the time to live in seconds, or remove it with `None`.
    pub async fn set_ttl(&self, db: u32, key: &[u8], seconds: Option<u64>) -> Result<()> {
        self.writable()?;
        let mut c = redis::cmd(if seconds.is_some() { "EXPIRE" } else { "PERSIST" });
        c.arg(key);
        if let Some(s) = seconds {
            if s == 0 {
                return Err(Error::invalid("A time to live of 0 would delete the key"));
            }
            c.arg(s);
        }
        self.query(db, &c).await
    }
}
