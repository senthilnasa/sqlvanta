//! Keeping passwords, hosts, user names and connection names out of what is
//! sent. Schema names are sent on purpose; this is for free text such as a
//! server's error message or the SQL in the editor.

use std::sync::OnceLock;

use regex::Regex;

use crate::profile::{ConnectionProfile, EngineKind};

#[derive(Debug, Clone, Default)]
pub struct Redactor {
    words: Vec<Regex>,
    /// Also hide the passwords of console commands such as `AUTH`.
    redis: bool,
}

fn patterns() -> &'static [(Regex, &'static str)] {
    static PATTERNS: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        // A string literal, with doubled or escaped quotes.
        let lit = r#"(?:N?'(?:[^'\\]|\\.|'')*'?|"(?:[^"\\]|\\.|"")*"?|\$\$.*?\$\$)"#;
        let secret = format!(
            r"(?is)\b(identified\s+(?:with\s+\S+\s+)?(?:by|as)(?:\s+password)?|(?:old_)?password|passwd|pwd|secret|master_password)(\s*(?:=|\()?\s*){lit}"
        );
        // 'user'@'host' as MySQL writes it, and addresses.
        let account = r#"(?:'[^'\n]*'|`[^`\n]*`|"[^"\n]*")@(?:'[^'\n]*'|`[^`\n]*`|"[^"\n]*")"#;
        let ip = r"\b(?:\d{1,3}\.){3}\d{1,3}\b";
        let url = r#"(?i)\b(?:mysql|mariadb|postgres(?:ql)?|sqlserver|mssql|mongodb(?:\+srv)?|rediss?)://[^\s'"]+"#;
        // `pwd: "x"` as MongoDB writes it.
        let field = format!(r#"(?is)\b(password|passwd|pwd|secret)(["']?\s*:\s*){lit}"#);
        [(secret.as_str(), "$1$2'***'"), (field.as_str(), "$1$2'***'"), (account, "'<user>'@'<host>'"), (url, "<connection url>"), (ip, "<address>")]
            .into_iter()
            .map(|(p, with)| (Regex::new(p).expect("a valid pattern"), with))
            .collect()
    })
}

impl Redactor {
    /// Hides what identifies this connection.
    pub fn for_profile(p: &ConnectionProfile) -> Self {
        // For SQLite the "host" is the path of the file.
        let web = crate::http_tunnel::address(&p.http_tunnel.url).map(|u| u.host).unwrap_or_default();
        let mut words = vec![p.host.as_str(), p.name.as_str(), p.ssh.host.as_str(), p.ssh.username.as_str()];
        words.extend([p.http_tunnel.url.as_str(), web.as_str()]);
        if p.engine != EngineKind::Sqlite {
            words.push(p.username.as_str());
        }
        let mut out = Self::new(&words);
        out.redis = p.engine == EngineKind::Redis;
        out
    }

    pub fn new(words: &[&str]) -> Self {
        let mut words: Vec<&str> = words.iter().map(|w| w.trim()).filter(|w| w.chars().count() >= 2).collect();
        // Longest first, so that a name holding another goes whole.
        words.sort_by_key(|w| std::cmp::Reverse(w.len()));
        words.dedup();
        let words = words
            .into_iter()
            .filter_map(|w| {
                let edge = |c: Option<char>| if c.is_some_and(|c| c.is_alphanumeric() || c == '_') { r"\b" } else { "" };
                Regex::new(&format!("(?i){}{}{}", edge(w.chars().next()), regex::escape(w), edge(w.chars().last()))).ok()
            })
            .collect();
        Self { words, redis: false }
    }

    pub fn clean(&self, text: &str) -> String {
        let mut out = text.to_string();
        if self.redis {
            out = out.split('\n').map(redis_line).collect::<Vec<_>>().join("\n");
        }
        for (pattern, with) in patterns() {
            out = pattern.replace_all(&out, *with).into_owned();
        }
        for word in &self.words {
            out = word.replace_all(&out, "<hidden>").into_owned();
        }
        out
    }
}

/// A console line without the passwords it holds; other lines as they are.
fn redis_line(line: &str) -> String {
    let words: Vec<&str> = line.split_whitespace().collect();
    let is = |i: usize, w: &str| words.get(i).is_some_and(|x| x.trim_matches(['"', '\'']).eq_ignore_ascii_case(w));
    // From this word on, nothing is kept.
    let from = if is(0, "auth") {
        Some(1)
    } else if is(0, "hello") || is(0, "migrate") {
        (1..words.len()).find(|&i| is(i, "auth") || is(i, "auth2")).map(|i| i + 1)
    } else if is(0, "config") && is(1, "set") {
        let secret = |w: &&str| ["pass", "auth", "user"].iter().any(|p| w.to_ascii_lowercase().contains(p));
        words.iter().skip(2).any(secret).then_some(2)
    } else if is(0, "acl") && is(1, "setuser") {
        let rule = |w: &&str| w.trim_start_matches(['"', '\'']).starts_with(['>', '<', '#', '!']);
        words.iter().skip(3).any(rule).then_some(3)
    } else {
        None
    };
    match from {
        Some(n) if n < words.len() => format!("{} ***", words[..n].join(" ")),
        _ => line.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passwords_accounts_and_the_connection_disappear() {
        let p = ConnectionProfile {
            name: "Payroll PROD".into(),
            host: "db.corp.example".into(),
            username: "svc_pay".into(),
            ..Default::default()
        };
        let r = Redactor::for_profile(&p);
        let text = "Access denied for user 'svc_pay'@'10.1.2.3' on Payroll PROD (db.corp.example)";
        let got = r.clean(text);
        for secret in ["svc_pay", "10.1.2.3", "Payroll PROD", "db.corp.example"] {
            assert!(!got.contains(secret), "{got}");
        }
        for sql in [
            "CREATE USER a IDENTIFIED BY 'hunter2'",
            "ALTER USER a IDENTIFIED WITH mysql_native_password BY 'hunter2'",
            "CREATE ROLE a PASSWORD 'hunter2'",
            "SET PASSWORD = PASSWORD('hunter2')",
            "CREATE LOGIN a WITH PASSWORD = N'hunter2'",
            "create user a identified by \"hunter2\"",
            "CREATE ROLE a PASSWORD $$hunter2$$",
            "-- postgres://me:hunter2@example.org/db",
        ] {
            assert!(!r.clean(sql).contains("hunter2"), "{}", r.clean(sql));
        }
        assert_eq!(r.clean("SELECT id, password_hash FROM users WHERE name = 'x'"), "SELECT id, password_hash FROM users WHERE name = 'x'");
    }

    #[test]
    fn mongodb_and_redis_passwords_disappear() {
        let mongo = Redactor::for_profile(&ConnectionProfile { engine: EngineKind::MongoDb, ..Default::default() });
        for text in [
            r#"db.createUser({user: "a", pwd: "hunter2", roles: []})"#,
            r#"{ "createUser": "a", "password": 'hunter2' }"#,
            "mongodb+srv://me:hunter2@cluster.example/db",
            "rediss://:hunter2@cache.example:6380",
        ] {
            assert!(!mongo.clean(text).contains("hunter2"), "{}", mongo.clean(text));
        }
        let redis = Redactor::for_profile(&ConnectionProfile { engine: EngineKind::Redis, ..Default::default() });
        for line in [
            "AUTH hunter2",
            "auth me hunter2",
            "HELLO 3 AUTH me hunter2",
            "migrate h 6379 k 0 100 AUTH hunter2",
            "config set requirepass hunter2",
            "CONFIG SET masterauth \"hunter2\"",
            "acl setuser bob on >hunter2 ~* +@all",
            "get a\nAUTH hunter2\nget b",
        ] {
            assert!(!redis.clean(line).contains("hunter2"), "{}", redis.clean(line));
        }
        for plain in ["get auth:1", "config set maxmemory 100mb", "acl setuser bob on ~* +get", "set k v"] {
            assert_eq!(redis.clean(plain), plain);
        }
    }

    #[test]
    fn short_and_empty_names_are_left_alone() {
        let r = Redactor::new(&["", "a", "sa"]);
        assert_eq!(r.clean("a sales as sa"), "a sales as <hidden>");
    }
}
