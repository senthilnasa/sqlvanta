//! The console: reading a command line, deciding what may run, and showing
//! the reply as `redis-cli` does.

use redis::aio::MultiplexedConnection;
use redis::Value;

use super::{err, RedisSession};
use crate::{Error, Result};

/// Split a command line into arguments, with the quoting of `redis-cli`:
/// `"a \x00 b\n"` and `'it\'s'`.
pub fn split(line: &str) -> Result<Vec<Vec<u8>>> {
    let b = line.as_bytes();
    let (mut out, mut i) = (Vec::new(), 0);
    let unbalanced = || Error::invalid("Unbalanced quotes");
    while i < b.len() {
        if b[i].is_ascii_whitespace() {
            i += 1;
            continue;
        }
        let mut arg = Vec::new();
        match b[i] {
            quote @ (b'"' | b'\'') => {
                i += 1;
                loop {
                    let Some(&c) = b.get(i) else { return Err(unbalanced()) };
                    if c == quote {
                        i += 1;
                        break;
                    }
                    if c == b'\\' && quote == b'"' && i + 1 < b.len() {
                        let hex = |k: usize| b.get(k).and_then(|c| (*c as char).to_digit(16));
                        if let (b'x', Some(h), Some(l)) = (b[i + 1], hex(i + 2), hex(i + 3)) {
                            arg.push((h * 16 + l) as u8);
                            i += 4;
                            continue;
                        }
                        arg.push(match b[i + 1] {
                            b'n' => b'\n',
                            b'r' => b'\r',
                            b't' => b'\t',
                            b'b' => 8,
                            b'a' => 7,
                            other => other,
                        });
                        i += 2;
                        continue;
                    }
                    if c == b'\\' && b.get(i + 1) == Some(&b'\'') {
                        arg.push(b'\'');
                        i += 2;
                        continue;
                    }
                    arg.push(c);
                    i += 1;
                }
                if b.get(i).is_some_and(|c| !c.is_ascii_whitespace()) {
                    return Err(unbalanced());
                }
            }
            _ => {
                while i < b.len() && !b[i].is_ascii_whitespace() {
                    arg.push(b[i]);
                    i += 1;
                }
            }
        }
        out.push(arg);
    }
    Ok(out)
}

/// Bytes as they can be typed again: plain when printable, else quoted with
/// escapes.
pub fn quoted(bytes: &[u8]) -> String {
    let plain = std::str::from_utf8(bytes)
        .is_ok_and(|s| !s.is_empty() && !s.chars().any(|c| c.is_control() || c.is_whitespace() || matches!(c, '"' | '\'' | '\\')));
    if plain {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    format!("\"{}\"", escaped(bytes))
}

/// Printable text of any bytes: invalid UTF-8 and control characters as
/// `\xNN`.
pub fn escaped(bytes: &[u8]) -> String {
    let mut out = String::new();
    let mut rest = bytes;
    loop {
        let (valid, bad) = match std::str::from_utf8(rest) {
            Ok(s) => (s, 0),
            Err(e) => (std::str::from_utf8(&rest[..e.valid_up_to()]).unwrap_or(""), e.error_len().unwrap_or(rest.len() - e.valid_up_to())),
        };
        for c in valid.chars() {
            match c {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if c.is_control() => c.to_string().bytes().for_each(|b| out.push_str(&format!("\\x{b:02x}"))),
                c => out.push(c),
            }
        }
        if bad == 0 {
            return out;
        }
        let at = valid.len();
        rest[at..at + bad].iter().for_each(|b| out.push_str(&format!("\\x{b:02x}")));
        rest = &rest[at + bad..];
    }
}

/// Commands that only read; everything else is refused on a read-only
/// connection.
const READS: &str = "bitcount bitfield_ro bitpos dbsize dump echo eval_ro evalsha_ro exists expiretime fcall_ro geodist geohash \
    geopos georadius_ro georadiusbymember_ro geosearch get getbit getrange hexists hexpiretime hget hgetall hkeys hlen hmget \
    hpexpiretime hpttl hrandfield hscan hstrlen httl hvals info keys lastsave lcs lindex llen lolwut lpos lrange mget ping \
    pexpiretime pfcount pttl randomkey role scan scard sdiff select sinter sintercard sismember smembers smismember sort_ro \
    srandmember sscan strlen substr sunion time touch ttl type unwatch watch xinfo xlen xpending xrange xread xrevrange zcard \
    zcount zdiff zinter zintercard zlexcount zmscore zrandmember zrange zrangebylex zrangebyscore zrank zrevrange \
    zrevrangebylex zrevrangebyscore zrevrank zscan zscore zunion multi exec discard";
/// Read-only forms of commands whose other subcommands change things.
const READ_SUBCOMMANDS: &[(&str, &str)] = &[
    ("acl", "cat getuser list users whoami log help"),
    ("client", "getname id info list getredir trackinginfo help"),
    ("cluster", "info keyslot myid nodes shards slots countkeysinslot getkeysinslot help"),
    ("command", ""),
    ("config", "get help"),
    ("function", "list stats dump help"),
    ("latency", "latest history doctor histogram graph help"),
    ("memory", "usage stats doctor malloc-stats help"),
    ("module", "list help"),
    ("object", ""),
    ("pubsub", ""),
    ("script", "exists show help"),
    ("slowlog", "get len help"),
];
/// Blocking or connection-changing commands the console cannot run.
const NOT_HERE: &[(&str, &str)] = &[
    ("subscribe", "Use the Pub/Sub tab"),
    ("psubscribe", "Use the Pub/Sub tab"),
    ("ssubscribe", "Use the Pub/Sub tab"),
    ("unsubscribe", "Use the Pub/Sub tab"),
    ("punsubscribe", "Use the Pub/Sub tab"),
    ("sunsubscribe", "Use the Pub/Sub tab"),
    ("monitor", "MONITOR streams without end and is not supported"),
    ("sync", "Replication commands are not supported"),
    ("psync", "Replication commands are not supported"),
    ("auth", "Sign in with the connection settings"),
    ("hello", "The protocol is chosen by SQLvanta"),
    ("reset", "Not supported in the console"),
    ("quit", "Close the tab instead"),
    ("blpop", "Blocking commands would stall the console"),
    ("brpop", "Blocking commands would stall the console"),
    ("blmove", "Blocking commands would stall the console"),
    ("blmpop", "Blocking commands would stall the console"),
    ("brpoplpush", "Blocking commands would stall the console"),
    ("bzpopmin", "Blocking commands would stall the console"),
    ("bzpopmax", "Blocking commands would stall the console"),
    ("bzmpop", "Blocking commands would stall the console"),
    ("wait", "Blocking commands would stall the console"),
    ("waitaof", "Blocking commands would stall the console"),
];

/// Offered for completion when the server does not list its commands.
pub const COMMON: &str = "acl append bgrewriteaof bgsave bitcount client command config copy dbsize decr decrby del dump echo \
    eval exists expire expireat flushall flushdb geoadd geodist geosearch get getdel getex getrange getset hdel hexists \
    hget hgetall hincrby hkeys hlen hmget hrandfield hscan hset hsetnx hvals incr incrby incrbyfloat info keys lindex \
    linsert llen lmove lpop lpos lpush lrange lrem lset ltrim memory mget mset msetnx object persist pexpire pfadd pfcount \
    ping psetex pttl publish pubsub randomkey rename renamenx restore rpop rpush sadd save scan scard sdiff select set \
    setex setnx setrange shutdown sinter sismember slowlog smembers smove sort spop srandmember srem sscan strlen sunion \
    time touch ttl type unlink xack xadd xclaim xdel xgroup xinfo xlen xpending xrange xread xrevrange xtrim zadd zcard \
    zcount zincrby zinter zpopmax zpopmin zrange zrank zrem zrevrange zscan zscore zunion";

fn word(args: &[Vec<u8>], i: usize) -> String {
    args.get(i).map(|a| String::from_utf8_lossy(a).to_ascii_lowercase()).unwrap_or_default()
}

/// Why the console will not run this command at all.
pub fn unsupported(args: &[Vec<u8>]) -> Option<&'static str> {
    let name = word(args, 0);
    if matches!(name.as_str(), "xread" | "xreadgroup") && (1..args.len()).any(|i| word(args, i) == "block") {
        return Some("Blocking commands would stall the console");
    }
    NOT_HERE.iter().find(|n| n.0 == name).map(|n| n.1)
}

/// Whether the command changes data or the server.
pub fn is_write(args: &[Vec<u8>]) -> bool {
    let name = word(args, 0);
    if let Some((_, subs)) = READ_SUBCOMMANDS.iter().find(|s| s.0 == name) {
        return !(subs.is_empty() || subs.split(' ').any(|s| s == word(args, 1)));
    }
    !READS.split_whitespace().any(|c| c == name)
}

/// A question to ask before running commands that destroy data, stall or
/// reconfigure the server.
pub fn danger(args: &[Vec<u8>]) -> Option<String> {
    let (name, sub) = (word(args, 0), word(args, 1));
    let what = match (name.as_str(), sub.as_str()) {
        ("flushall", _) => "removes every key of every database",
        ("flushdb", _) => "removes every key of this database",
        ("shutdown", _) => "stops the server",
        ("keys", _) => "walks all keys and blocks the server while it does (the key browser uses SCAN instead)",
        ("debug", _) => "can crash or stall the server",
        ("swapdb", _) => "swaps the contents of two databases",
        ("config", "set" | "rewrite" | "resetstat") => "changes the server's configuration",
        ("replicaof" | "slaveof" | "failover", _) => "changes replication",
        ("cluster", "reset" | "failover" | "forget" | "flushslots" | "delslots" | "setslot") => "changes the cluster",
        ("script" | "function", "flush" | "delete" | "kill") => "removes or stops scripts",
        ("client", "kill" | "pause") => "disconnects or stalls clients",
        ("module", "load" | "unload" | "loadex") => "changes the server's modules",
        ("acl", "setuser" | "deluser" | "load" | "save") => "changes who may sign in",
        ("save", _) => "blocks the server while it writes to disk",
        ("migrate", _) => "moves keys to another server",
        _ => return None,
    };
    Some(format!("{} {what}. Run it?", name.to_ascii_uppercase()))
}

fn number(f: f64) -> String {
    if f.is_infinite() {
        (if f > 0.0 { "inf" } else { "-inf" }).to_string()
    } else {
        f.to_string()
    }
}

/// A reply laid out like `redis-cli`; very long replies are cut.
pub fn format(value: &Value) -> String {
    let mut out = String::new();
    let mut lines = 5000;
    write(&mut out, value, 0, &mut lines);
    out
}

fn write(out: &mut String, value: &Value, indent: usize, lines: &mut usize) {
    let bulk = |out: &mut String, b: &[u8]| {
        let cut = &b[..b.len().min(64 * 1024)];
        out.push('"');
        out.push_str(&escaped(cut));
        out.push('"');
        if cut.len() < b.len() {
            out.push_str(&std::format!(" … ({} bytes in all)", b.len()));
        }
    };
    let list = |out: &mut String, items: &mut dyn Iterator<Item = (String, &Value)>, lines: &mut usize, total: usize| {
        if total == 0 {
            out.push_str("(empty)");
            return;
        }
        let width = total.to_string().len();
        for (i, (label, v)) in items.enumerate() {
            if *lines == 0 {
                out.push_str(&std::format!("\n{}… ({total} items in all)", " ".repeat(indent)));
                return;
            }
            *lines -= 1;
            if i > 0 {
                out.push('\n');
                out.push_str(&" ".repeat(indent));
            }
            let head = std::format!("{:>width$}) {label}", i + 1);
            out.push_str(&head);
            write(out, v, indent + head.chars().count(), lines);
        }
    };
    match value {
        Value::Nil => out.push_str("(nil)"),
        Value::Int(n) => out.push_str(&std::format!("(integer) {n}")),
        Value::BulkString(b) => {
            // Reports such as INFO read better as they are.
            match std::str::from_utf8(b) {
                Ok(s) if indent == 0 && s.contains('\n') && !s.chars().any(|c| c.is_control() && !matches!(c, '\r' | '\n' | '\t')) => {
                    out.push_str(s.replace('\r', "").trim_end())
                }
                _ => bulk(out, b),
            }
        }
        Value::SimpleString(s) => out.push_str(s),
        Value::Okay => out.push_str("OK"),
        Value::Array(a) | Value::Set(a) => list(out, &mut a.iter().map(|v| (String::new(), v)), lines, a.len()),
        Value::Map(m) => {
            let label = |k: &Value| match k {
                Value::BulkString(b) => std::format!("{} → ", quoted(b)),
                Value::SimpleString(s) => std::format!("{s} → "),
                other => std::format!("{} → ", format(other)),
            };
            list(out, &mut m.iter().map(|(k, v)| (label(k), v)), lines, m.len())
        }
        Value::Double(f) => out.push_str(&std::format!("(double) {}", number(*f))),
        Value::Boolean(b) => out.push_str(if *b { "(true)" } else { "(false)" }),
        Value::VerbatimString { text, .. } => out.push_str(text),
        Value::BigNumber(n) => out.push_str(&std::format!("(big number) {n:?}")),
        Value::Attribute { data, .. } => write(out, data, indent, lines),
        Value::Push { data, .. } => list(out, &mut data.iter().map(|v| (String::new(), v)), lines, data.len()),
        Value::ServerError(e) => out.push_str(&std::format!("(error) {e:?}")),
        _ => out.push_str("(unknown reply)"),
    }
}

/// The reply of one console line.
#[derive(Debug, Clone)]
pub enum Outcome {
    Reply(String),
    /// `SELECT` succeeded: the console is now in this database.
    Selected(u32),
}

impl RedisSession {
    /// Names of the commands the server knows, for completion.
    pub async fn command_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.query(self.home(), redis::cmd("COMMAND").arg("LIST")).await.unwrap_or_default();
        // Subcommands are listed as `acl|cat`.
        names.iter_mut().for_each(|n| *n = n.replace('|', " ").to_ascii_lowercase());
        if names.is_empty() {
            names = COMMON.split_whitespace().map(str::to_string).collect();
        }
        names.sort();
        names
    }

    /// Run one line of the console on its connection. Confirmation of
    /// dangerous commands is the caller's duty; read-only is enforced here.
    pub async fn console(&self, conn: &mut MultiplexedConnection, args: &[Vec<u8>]) -> Result<Outcome> {
        let Some(name) = args.first() else { return Err(Error::invalid("Type a command")) };
        if let Some(why) = unsupported(args) {
            return Err(Error::invalid(why));
        }
        if self.profile.read_only && is_write(args) {
            return Err(Error::invalid(std::format!(
                "{} is not allowed: this connection is read-only",
                String::from_utf8_lossy(name).to_ascii_uppercase()
            )));
        }
        let mut cmd = redis::cmd(&String::from_utf8_lossy(name));
        args[1..].iter().for_each(|a| {
            cmd.arg(a.as_slice());
        });
        let value: Value = cmd.query_async(conn).await.map_err(err)?;
        if word(args, 0) == "select" && value == Value::Okay {
            if let Ok(db) = word(args, 1).parse() {
                return Ok(Outcome::Selected(db));
            }
        }
        Ok(Outcome::Reply(format(&value)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &str) -> Vec<Vec<u8>> {
        split(s).unwrap()
    }

    #[test]
    fn quoting_round_trips() {
        assert_eq!(args(r#"set "a b\x00\n" 'it\'s' plain"#), [b"set".to_vec(), b"a b\0\n".to_vec(), b"it's".to_vec(), b"plain".to_vec()]);
        for bytes in [&b"k"[..], b"two words", b"\xff\xfe\x00bin", b"quote\"back\\", b"", "schl\u{fc}ssel".as_bytes()] {
            assert_eq!(args(&format!("x {}", quoted(bytes)))[1], bytes, "{}", quoted(bytes));
        }
        assert!(split("get \"a").is_err());
        assert!(split("get \"a\"b").is_err());
        assert_eq!(escaped(b"a\xffb"), "a\\xffb");
    }

    #[test]
    fn reads_writes_and_dangers() {
        for r in ["GET a", "scan 0", "config get maxmemory", "slowlog get", "xread streams s 0", "pubsub channels", "select 2"] {
            assert!(!is_write(&args(r)), "{r}");
        }
        for w in ["set a 1", "flushdb", "config set maxmemory 1", "eval x 0", "sort a store b", "client kill id 1", "unknowncmd"] {
            assert!(is_write(&args(w)), "{w}");
        }
        for d in ["flushall", "FLUSHDB", "config set a b", "shutdown", "keys *", "debug sleep 1", "acl setuser x"] {
            assert!(danger(&args(d)).is_some(), "{d}");
        }
        assert!(danger(&args("get keys")).is_none() && danger(&args("config get x")).is_none());
        assert!(unsupported(&args("subscribe a")).is_some() && unsupported(&args("xread block 0 streams a $")).is_some());
    }

    #[test]
    fn replies_look_like_the_cli() {
        let v = Value::Array(vec![Value::BulkString(b"a".to_vec()), Value::Array(vec![Value::Int(1), Value::Nil])]);
        assert_eq!(format(&v), "1) \"a\"\n2) 1) (integer) 1\n   2) (nil)");
        assert_eq!(format(&Value::Array(vec![])), "(empty)");
        assert_eq!(format(&Value::BulkString(b"# Server\r\nx:1\r\n".to_vec())), "# Server\nx:1");
    }
}
