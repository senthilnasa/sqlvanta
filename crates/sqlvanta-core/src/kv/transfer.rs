//! Export and import of keys as JSON:
//!
//! ```json
//! {"format": "sqlvanta-redis-keys", "version": 1, "keys": [
//!   {"key": "user:1", "type": "hash", "ttl_ms": null, "value": [["name", "Ann"]]}
//! ]}
//! ```
//!
//! Values: `string` a text; `list` and `set` a list of texts; `hash` pairs;
//! `zset` pairs of member and score (as text); `stream` pairs of id and field
//! pairs. A text that is not valid UTF-8 is `{"base64": "…"}`.

use std::io::{BufWriter, Write};
use std::path::Path;

use base64::Engine as _;
use serde_json::{json, Value as Json};

use super::keys::KeyType;
use super::RedisSession;
use crate::db::CancelToken;
use crate::{Error, Result};

const FORMAT: &str = "sqlvanta-redis-keys";
/// Elements read or written per round trip.
const BATCH: usize = 500;

fn encode(b: &[u8]) -> Json {
    match std::str::from_utf8(b) {
        Ok(s) => Json::String(s.to_string()),
        Err(_) => json!({ "base64": base64::engine::general_purpose::STANDARD.encode(b) }),
    }
}

fn decode(v: &Json) -> Result<Vec<u8>> {
    let bad = || Error::invalid("The file holds a value that is neither text nor base64");
    match v {
        Json::String(s) => Ok(s.clone().into_bytes()),
        Json::Object(o) => {
            let s = o.get("base64").and_then(Json::as_str).ok_or_else(bad)?;
            base64::engine::general_purpose::STANDARD.decode(s).map_err(|_| bad())
        }
        _ => Err(bad()),
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ImportReport {
    pub written: u64,
    /// Existing keys that were left alone.
    pub skipped: u64,
}

impl RedisSession {
    /// Every element of a value, in the exported form; `None` when it is gone.
    async fn dump_key(&self, db: u32, key: &[u8], kind: KeyType) -> Result<Option<Json>> {
        let cmd = |name: &str| {
            let mut c = redis::cmd(name);
            c.arg(key);
            c
        };
        Ok(match kind {
            KeyType::String => self.query::<Option<Vec<u8>>>(db, &cmd("GET")).await?.map(|v| encode(&v)),
            KeyType::List => {
                let mut out = Vec::new();
                loop {
                    let part: Vec<Vec<u8>> = self.query(db, cmd("LRANGE").arg(out.len()).arg(out.len() + BATCH - 1)).await?;
                    out.extend(part.iter().map(|v| encode(v)));
                    if part.len() < BATCH {
                        break Some(Json::Array(out));
                    }
                }
            }
            KeyType::Hash | KeyType::Set | KeyType::ZSet => {
                let name = match kind {
                    KeyType::Hash => "HSCAN",
                    KeyType::Set => "SSCAN",
                    _ => "ZSCAN",
                };
                // Scans may repeat elements.
                let mut seen = std::collections::HashSet::new();
                let mut out = Vec::new();
                let mut cursor = 0_u64;
                loop {
                    let (next, flat): (u64, Vec<Vec<u8>>) = self.query(db, cmd(name).arg(cursor).arg("COUNT").arg(BATCH)).await?;
                    let step = if kind == KeyType::Set { 1 } else { 2 };
                    for e in flat.chunks(step) {
                        if seen.insert(e[0].clone()) {
                            out.push(match kind {
                                KeyType::Set => encode(&e[0]),
                                _ => json!([encode(&e[0]), encode(e.get(1).map_or(&[][..], Vec::as_slice))]),
                            });
                        }
                    }
                    cursor = next;
                    if cursor == 0 {
                        break Some(Json::Array(out));
                    }
                }
            }
            KeyType::Stream => {
                let mut out = Vec::new();
                let mut from = super::keys::Position::default();
                loop {
                    let content = self.read(db, key, kind, &from, BATCH as u64, false).await?;
                    let super::keys::Content::Stream { entries, more, .. } = content else { break None };
                    if let Some(last) = entries.last() {
                        from.after = last.id.clone();
                    }
                    for e in entries {
                        let fields: Vec<Json> = e.fields.iter().map(|(f, v)| json!([encode(f), encode(v)])).collect();
                        out.push(json!([e.id, fields]));
                    }
                    if !more {
                        break Some(Json::Array(out));
                    }
                }
            }
            KeyType::Other => return Err(Error::invalid("Keys of module types cannot be exported")),
        })
    }

    /// Write `keys` to a file; returns how many were written.
    pub async fn export(
        &self,
        db: u32,
        keys: Vec<Vec<u8>>,
        path: &Path,
        cancel: &CancelToken,
        mut progress: impl FnMut(u64) + Send,
    ) -> Result<u64> {
        let infos = self.describe(db, keys).await?;
        let mut out = BufWriter::new(std::fs::File::create(path)?);
        write!(out, "{{\"format\": \"{FORMAT}\", \"version\": 1, \"keys\": [")?;
        let mut count = 0;
        for info in infos {
            if cancel.is_cancelled() {
                drop(out);
                let _ = std::fs::remove_file(path);
                return Err(Error::Cancelled);
            }
            let ttl: i64 = self.query(db, redis::cmd("PTTL").arg(info.key.as_slice())).await?;
            let Some(value) = self.dump_key(db, &info.key, info.kind).await? else { continue };
            let entry = json!({ "key": encode(&info.key), "type": info.kind.name(), "ttl_ms": (ttl > 0).then_some(ttl), "value": value });
            write!(out, "{}\n{entry}", if count > 0 { "," } else { "" })?;
            count += 1;
            progress(count);
        }
        writeln!(out, "\n]}}")?;
        out.flush()?;
        Ok(count)
    }

    /// Keys of every name matching `pattern`.
    pub async fn keys_matching(&self, db: u32, pattern: &str) -> Result<Vec<Vec<u8>>> {
        let (mut cursor, mut out) = (0_u64, std::collections::BTreeSet::new());
        loop {
            let (next, keys): (u64, Vec<Vec<u8>>) =
                self.query(db, redis::cmd("SCAN").arg(cursor).arg("COUNT").arg(1000).arg("MATCH").arg(pattern)).await?;
            out.extend(keys);
            cursor = next;
            if cursor == 0 {
                return Ok(out.into_iter().collect());
            }
        }
    }

    /// Load a file written by [`Self::export`].
    pub async fn import(
        &self,
        db: u32,
        path: &Path,
        overwrite: bool,
        cancel: &CancelToken,
        mut progress: impl FnMut(u64) + Send,
    ) -> Result<ImportReport> {
        self.writable()?;
        let file: Json = serde_json::from_reader(std::io::BufReader::new(std::fs::File::open(path)?))?;
        if file["format"] != FORMAT || file["version"] != 1 {
            return Err(Error::invalid("Not a SQLvanta key export"));
        }
        let keys = file["keys"].as_array().ok_or_else(|| Error::invalid("The file holds no keys"))?;
        let bad = |k: &[u8]| Error::invalid(format!("Broken entry for the key {}", super::commands::quoted(k)));
        let mut report = ImportReport::default();
        for entry in keys {
            if cancel.is_cancelled() {
                return Err(Error::Cancelled);
            }
            let key = decode(&entry["key"])?;
            let kind = KeyType::parse(entry["type"].as_str().unwrap_or(""));
            let exists: i64 = self.query(db, redis::cmd("EXISTS").arg(key.as_slice())).await?;
            if exists > 0 && !overwrite {
                report.skipped += 1;
                continue;
            }
            // Build the commands first, so that a broken entry changes nothing.
            let mut commands: Vec<redis::Cmd> = Vec::new();
            let mut start = redis::cmd("DEL");
            start.arg(key.as_slice());
            commands.push(start);
            let value = &entry["value"];
            let new = |name: &str| {
                let mut c = redis::cmd(name);
                c.arg(key.as_slice());
                c
            };
            if kind == KeyType::String {
                let mut c = new("SET");
                c.arg(decode(value)?);
                commands.push(c);
            } else {
                let list = value.as_array().ok_or_else(|| bad(&key))?;
                let pair = |v: &Json| -> Result<(Json, Json)> {
                    match v.as_array().map(Vec::as_slice) {
                        Some([a, b]) => Ok((a.clone(), b.clone())),
                        _ => Err(bad(&key)),
                    }
                };
                for chunk in list.chunks(BATCH) {
                    match kind {
                        KeyType::List | KeyType::Set => {
                            let mut c = new(if kind == KeyType::List { "RPUSH" } else { "SADD" });
                            for v in chunk {
                                c.arg(decode(v)?);
                            }
                            commands.push(c);
                        }
                        KeyType::Hash | KeyType::ZSet => {
                            let mut c = new(if kind == KeyType::Hash { "HSET" } else { "ZADD" });
                            for v in chunk {
                                let (a, b) = pair(v)?;
                                if kind == KeyType::Hash {
                                    c.arg(decode(&a)?).arg(decode(&b)?);
                                } else {
                                    c.arg(decode(&b)?).arg(decode(&a)?);
                                }
                            }
                            commands.push(c);
                        }
                        KeyType::Stream => {
                            for v in chunk {
                                let (id, fields) = pair(v)?;
                                let mut c = new("XADD");
                                c.arg(id.as_str().ok_or_else(|| bad(&key))?);
                                for f in fields.as_array().ok_or_else(|| bad(&key))? {
                                    let (a, b) = pair(f)?;
                                    c.arg(decode(&a)?).arg(decode(&b)?);
                                }
                                commands.push(c);
                            }
                        }
                        _ => return Err(bad(&key)),
                    }
                }
            }
            if let Some(ms) = entry["ttl_ms"].as_u64() {
                let mut c = new("PEXPIRE");
                c.arg(ms);
                commands.push(c);
            }
            // All at once: the key is replaced or left as it was.
            let mut pipe = redis::pipe();
            pipe.atomic();
            commands.into_iter().for_each(|c| {
                pipe.add_command(c).ignore();
            });
            self.pipeline::<()>(db, &pipe).await?;
            report.written += 1;
            progress(report.written + report.skipped);
        }
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_text_round_trips() {
        for b in [&b"plain"[..], b"\xff\x00\xfe", b""] {
            assert_eq!(decode(&encode(b)).unwrap(), b);
        }
        assert!(decode(&json!(5)).is_err());
    }
}
