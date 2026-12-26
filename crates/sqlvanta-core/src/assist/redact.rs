//! Keeping passwords, hosts, user names and connection names out of what is
//! sent. Schema names are sent on purpose; this is for free text such as a
//! server's error message or the SQL in the editor.

use std::sync::OnceLock;

use regex::Regex;

use crate::profile::{ConnectionProfile, EngineKind};

#[derive(Debug, Clone, Default)]
pub struct Redactor {
    words: Vec<Regex>,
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
        let url = r#"(?i)\b(?:mysql|mariadb|postgres(?:ql)?|sqlserver|mssql)://[^\s'"]+"#;
        [(secret.as_str(), "$1$2'***'"), (account, "'<user>'@'<host>'"), (url, "<connection url>"), (ip, "<address>")]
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
        Self::new(&words)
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
        Self { words }
    }

    pub fn clean(&self, text: &str) -> String {
        let mut out = text.to_string();
        for (pattern, with) in patterns() {
            out = pattern.replace_all(&out, *with).into_owned();
        }
        for word in &self.words {
            out = word.replace_all(&out, "<hidden>").into_owned();
        }
        out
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
    fn short_and_empty_names_are_left_alone() {
        let r = Redactor::new(&["", "a", "sa"]);
        assert_eq!(r.clean("a sales as sa"), "a sales as <hidden>");
    }
}
