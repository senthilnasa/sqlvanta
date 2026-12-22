//! Server information, slow log, clients, access control and publish /
//! subscribe.

use futures_util::StreamExt;
use redis::Value;

use super::commands::quoted;
use super::{err, RedisSession};
use crate::Result;

#[derive(Debug, Clone, PartialEq)]
pub struct SlowEntry {
    pub id: i64,
    /// Seconds since 1970.
    pub at: i64,
    pub micros: i64,
    pub command: String,
    pub client: String,
}

/// An `INFO` section and its fields.
pub type Section = (String, Vec<(String, String)>);

#[derive(Debug, Clone, PartialEq, Default)]
pub struct AclUser {
    pub name: String,
    /// As `ACL LIST` writes the rules.
    pub rules: String,
}

#[derive(Debug, Clone)]
pub struct Message {
    pub channel: Vec<u8>,
    pub payload: Vec<u8>,
}

fn text(v: &Value) -> String {
    match v {
        Value::BulkString(b) => String::from_utf8_lossy(b).into_owned(),
        Value::SimpleString(s) => s.clone(),
        Value::Int(n) => n.to_string(),
        _ => String::new(),
    }
}

pub(crate) fn sections(info: &str) -> Vec<Section> {
    let mut out: Vec<Section> = Vec::new();
    for line in info.lines() {
        if let Some(name) = line.strip_prefix("# ") {
            out.push((name.trim().to_string(), Vec::new()));
        } else if let (Some((k, v)), Some(last)) = (line.split_once(':'), out.last_mut()) {
            last.1.push((k.to_string(), v.trim_end().to_string()));
        }
    }
    out
}

impl RedisSession {
    pub async fn server_info(&self) -> Result<Vec<Section>> {
        let info: Vec<u8> = self.query(self.home(), &redis::cmd("INFO")).await?;
        Ok(sections(&String::from_utf8_lossy(&info)))
    }

    pub async fn slow_log(&self) -> Result<Vec<SlowEntry>> {
        let reply: Value = self.query(self.home(), redis::cmd("SLOWLOG").arg("GET").arg(128)).await?;
        let Value::Array(list) = reply else { return Ok(Vec::new()) };
        Ok(list
            .into_iter()
            .filter_map(|e| {
                let Value::Array(e) = e else { return None };
                let number = |i: usize| match e.get(i) {
                    Some(Value::Int(n)) => *n,
                    _ => 0,
                };
                let command = match e.get(3) {
                    Some(Value::Array(a)) => a.iter().map(|x| quoted(text(x).as_bytes())).collect::<Vec<_>>().join(" "),
                    _ => String::new(),
                };
                let client = e.get(4).map(text).unwrap_or_default();
                Some(SlowEntry { id: number(0), at: number(1), micros: number(2), command, client })
            })
            .collect())
    }

    pub async fn reset_slow_log(&self) -> Result<()> {
        self.writable()?;
        self.query(self.home(), redis::cmd("SLOWLOG").arg("RESET")).await
    }

    /// Connected clients, each as its fields (`id`, `addr`, `cmd`, …).
    pub async fn clients(&self) -> Result<Vec<Vec<(String, String)>>> {
        let reply: Vec<u8> = self.query(self.home(), redis::cmd("CLIENT").arg("LIST")).await?;
        let line = |l: &str| l.split(' ').filter_map(|p| p.split_once('=')).map(|(k, v)| (k.to_string(), v.to_string())).collect();
        Ok(String::from_utf8_lossy(&reply).lines().map(line).collect())
    }

    pub async fn kill_client(&self, id: u64) -> Result<()> {
        self.writable()?;
        self.query(self.home(), redis::cmd("CLIENT").arg("KILL").arg("ID").arg(id)).await
    }

    /// The users of the access control list (Redis 6+).
    pub async fn acl_users(&self) -> Result<Vec<AclUser>> {
        let lines: Vec<String> = self.query(self.home(), redis::cmd("ACL").arg("LIST")).await?;
        Ok(lines
            .iter()
            .filter_map(|l| {
                let rest = l.strip_prefix("user ")?;
                let (name, rules) = rest.split_once(' ').unwrap_or((rest, ""));
                Some(AclUser { name: name.to_string(), rules: rules.to_string() })
            })
            .collect())
    }

    /// `ACL SETUSER name rule…`; a `password` is added without being part of
    /// the rules text.
    pub async fn set_acl_user(&self, name: &str, rules: &str, password: Option<&str>) -> Result<()> {
        self.writable()?;
        let mut c = redis::cmd("ACL");
        c.arg("SETUSER").arg(name);
        rules.split_whitespace().for_each(|r| {
            c.arg(r);
        });
        if let Some(p) = password.filter(|p| !p.is_empty()) {
            c.arg(format!(">{p}"));
        }
        self.query(self.home(), &c).await
    }

    pub async fn delete_acl_user(&self, name: &str) -> Result<()> {
        self.writable()?;
        self.query(self.home(), redis::cmd("ACL").arg("DELUSER").arg(name)).await
    }

    /// Send a message; returns how many subscribers got it.
    pub async fn publish(&self, channel: &[u8], payload: &[u8]) -> Result<u64> {
        self.writable()?;
        self.query(self.home(), redis::cmd("PUBLISH").arg(channel).arg(payload)).await
    }

    /// Listen to channel patterns on a connection of its own, calling `each`
    /// for every message until it returns false or the connection ends.
    pub async fn subscribe(&self, patterns: &[String], mut each: impl FnMut(Message) -> bool + Send) -> Result<()> {
        let mut pubsub = self.subscriber()?.get_async_pubsub().await.map_err(err)?;
        for p in patterns {
            pubsub.psubscribe(p).await.map_err(err)?;
        }
        let mut stream = pubsub.on_message();
        while let Some(m) = stream.next().await {
            let message = Message { channel: m.get_channel_name().as_bytes().to_vec(), payload: m.get_payload_bytes().to_vec() };
            if !each(message) {
                break;
            }
        }
        Ok(())
    }
}
