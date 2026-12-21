//! Connection profiles. Passwords are never part of a profile on disk; they
//! live in the encrypted [`crate::vault::Vault`], keyed by profile id.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{Error, Result};

/// Database engine of a connection profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum EngineKind {
    /// MySQL and MariaDB (detected after connecting).
    #[default]
    MySql,
    Postgres,
    SqlServer,
    /// `host` holds the database file path.
    Sqlite,
}

impl EngineKind {
    pub const ALL: [EngineKind; 4] = [
        EngineKind::MySql,
        EngineKind::Postgres,
        EngineKind::SqlServer,
        EngineKind::Sqlite,
    ];

    pub fn label(self) -> &'static str {
        match self {
            EngineKind::MySql => "MySQL / MariaDB",
            EngineKind::Postgres => "PostgreSQL",
            EngineKind::SqlServer => "SQL Server",
            EngineKind::Sqlite => "SQLite",
        }
    }

    pub fn default_port(self) -> u16 {
        match self {
            EngineKind::MySql => 3306,
            EngineKind::Postgres => 5432,
            EngineKind::SqlServer => 1433,
            EngineKind::Sqlite => 0,
        }
    }

    pub fn default_user(self) -> &'static str {
        match self {
            EngineKind::MySql => "root",
            EngineKind::Postgres => "postgres",
            EngineKind::SqlServer => "sa",
            EngineKind::Sqlite => "",
        }
    }

    /// Whether the engine talks to a network server (false for SQLite).
    pub fn is_networked(self) -> bool {
        !matches!(self, EngineKind::Sqlite)
    }
}

/// SSH tunnel settings. The SSH password / key passphrase is stored in the
/// vault under `<profile-id>:ssh`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SshConfig {
    pub enabled: bool,
    pub host: String,
    pub port: u16,
    pub username: String,
    /// Private key file (OpenSSH format). Empty = password authentication.
    pub key_path: String,
}

impl Default for SshConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            host: String::new(),
            port: 22,
            username: String::new(),
            key_path: String::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SslMode {
    /// Plain TCP.
    Disabled,
    /// Encrypt, but accept any server certificate.
    #[default]
    Preferred,
    /// Encrypt and verify the certificate chain (system roots or the CA
    /// file), without checking the host name.
    VerifyCa,
    /// Encrypt and verify both the chain and the host name.
    VerifyIdentity,
}

impl SslMode {
    pub const ALL: [SslMode; 4] = [
        SslMode::Disabled,
        SslMode::Preferred,
        SslMode::VerifyCa,
        SslMode::VerifyIdentity,
    ];

    pub fn label(self) -> &'static str {
        match self {
            SslMode::Disabled => "Disabled",
            SslMode::Preferred => "Required (no verification)",
            SslMode::VerifyCa => "Verify CA",
            SslMode::VerifyIdentity => "Verify CA + host name",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ConnectionProfile {
    pub id: Uuid,
    pub name: String,
    pub engine: EngineKind,
    /// Folder shown in the connection manager (empty = top level).
    pub group: String,
    pub host: String,
    pub port: u16,
    pub username: String,
    /// Database selected after connecting (optional).
    pub database: String,
    pub ssl_mode: SslMode,
    /// PEM file with the CA certificate(s) for `VerifyCa` / `VerifyIdentity`.
    pub ssl_ca_path: String,
    pub connect_timeout_secs: u64,
    /// Refuse statements that modify data or schema.
    pub read_only: bool,
    /// Store the password in the vault. If false, it is asked on connect.
    pub save_password: bool,
    /// SQL run on every new session, e.g. `SET time_zone = '+00:00'`.
    pub init_sql: String,
    /// Colour tag (RGB) for the connection, to tell production apart.
    pub color: Option<[u8; 3]>,
    /// Maximum pooled connections for metadata / background work.
    pub pool_max: usize,
    pub notes: String,
    pub ssh: SshConfig,
    /// Not persisted: profiles created from environment variables.
    #[serde(skip)]
    pub ephemeral: bool,
}

impl Default for ConnectionProfile {
    fn default() -> Self {
        Self {
            id: Uuid::new_v4(),
            name: "New connection".into(),
            engine: EngineKind::MySql,
            group: String::new(),
            host: "127.0.0.1".into(),
            port: 3306,
            username: "root".into(),
            database: String::new(),
            ssl_mode: SslMode::Preferred,
            ssl_ca_path: String::new(),
            connect_timeout_secs: 10,
            read_only: false,
            save_password: true,
            init_sql: String::new(),
            color: None,
            pool_max: 4,
            notes: String::new(),
            ssh: SshConfig::default(),
            ephemeral: false,
        }
    }
}

impl ConnectionProfile {
    /// `user@host:port` — safe to display and log (no password).
    pub fn display_target(&self) -> String {
        format!("{}@{}:{}", self.username, self.host, self.port)
    }

    pub fn validate(&self) -> Result<()> {
        if self.name.trim().is_empty() {
            return Err(Error::invalid("Connection name is required"));
        }
        if self.host.trim().is_empty() {
            return Err(Error::invalid(if self.engine == EngineKind::Sqlite {
                "Database file is required"
            } else {
                "Host is required"
            }));
        }
        if self.engine == EngineKind::Sqlite {
            return Ok(());
        }
        if self.port == 0 {
            return Err(Error::invalid("Port must be between 1 and 65535"));
        }
        if self.username.trim().is_empty() {
            return Err(Error::invalid("User name is required"));
        }
        if self.ssh.enabled && (self.ssh.host.trim().is_empty() || self.ssh.username.trim().is_empty()) {
            return Err(Error::invalid("SSH tunnel needs a host and a user name"));
        }
        if matches!(self.ssl_mode, SslMode::VerifyCa | SslMode::VerifyIdentity)
            && !self.ssl_ca_path.trim().is_empty()
            && !std::path::Path::new(self.ssl_ca_path.trim()).exists()
        {
            return Err(Error::invalid(format!(
                "CA certificate file not found: {}",
                self.ssl_ca_path
            )));
        }
        Ok(())
    }

    /// Parse `mysql://user[:password]@host[:port][/database][?ssl=disabled|preferred|verify_ca|verify_identity]`.
    /// Returns the profile and the password, if one was given.
    pub fn from_url(name: &str, url: &str) -> Result<(Self, Option<String>)> {
        if let Some(path) = url.strip_prefix("sqlite://") {
            let p = ConnectionProfile {
                name: name.to_string(),
                engine: EngineKind::Sqlite,
                host: path.to_string(),
                port: 0,
                username: String::new(),
                ssl_mode: SslMode::Disabled,
                ephemeral: true,
                id: Uuid::new_v5(&Uuid::NAMESPACE_URL, format!("env:{name}").as_bytes()),
                ..Default::default()
            };
            p.validate()?;
            return Ok((p, None));
        }
        let (engine, rest) = if let Some(r) = url.strip_prefix("mysql://").or_else(|| url.strip_prefix("mariadb://")) {
            (EngineKind::MySql, r)
        } else if let Some(r) = url.strip_prefix("postgres://").or_else(|| url.strip_prefix("postgresql://")) {
            (EngineKind::Postgres, r)
        } else if let Some(r) = url.strip_prefix("sqlserver://").or_else(|| url.strip_prefix("mssql://")) {
            (EngineKind::SqlServer, r)
        } else {
            return Err(Error::invalid(
                "URL must start with mysql://, mariadb://, postgres://, sqlserver:// or sqlite://",
            ));
        };
        let (main, query) = match rest.split_once('?') {
            Some((m, q)) => (m, Some(q)),
            None => (rest, None),
        };
        let (auth, hostpart) = match main.rsplit_once('@') {
            Some((a, h)) => (Some(a), h),
            None => (None, main),
        };
        let (hostport, db) = match hostpart.split_once('/') {
            Some((h, d)) => (h, d),
            None => (hostpart, ""),
        };
        let (host, port) = if let Some(stripped) = hostport.strip_prefix('[') {
            // [ipv6]:port
            let (h, p) = stripped
                .split_once(']')
                .ok_or_else(|| Error::invalid("Invalid IPv6 host"))?;
            (h.to_string(), p.strip_prefix(':').unwrap_or(""))
        } else {
            match hostport.rsplit_once(':') {
                Some((h, p)) => (h.to_string(), p),
                None => (hostport.to_string(), ""),
            }
        };
        let port = if port.is_empty() {
            engine.default_port()
        } else {
            port.parse::<u16>()
                .map_err(|_| Error::invalid(format!("Invalid port '{port}'")))?
        };
        let (user, password) = match auth {
            Some(a) => match a.split_once(':') {
                Some((u, p)) => (percent_decode(u), Some(percent_decode(p))),
                None => (percent_decode(a), None),
            },
            None => (engine.default_user().to_string(), None),
        };
        let mut p = ConnectionProfile {
            name: name.to_string(),
            engine,
            host,
            port,
            username: user,
            database: percent_decode(db),
            ephemeral: true,
            ..Default::default()
        };
        if let Some(q) = query {
            for pair in q.split('&') {
                if let Some((k, v)) = pair.split_once('=') {
                    match (k, v) {
                        ("ssl" | "ssl-mode" | "sslmode", v) => {
                            p.ssl_mode = match v.to_ascii_lowercase().as_str() {
                                "disabled" | "false" | "0" => SslMode::Disabled,
                                "preferred" | "required" | "true" | "1" => SslMode::Preferred,
                                "verify_ca" => SslMode::VerifyCa,
                                "verify_identity" => SslMode::VerifyIdentity,
                                other => {
                                    return Err(Error::invalid(format!("Unknown ssl mode '{other}'")))
                                }
                            }
                        }
                        ("ssl-ca" | "ssl_ca", v) => p.ssl_ca_path = percent_decode(v),
                        ("read-only" | "read_only", v) => p.read_only = v == "1" || v == "true",
                        _ => {}
                    }
                }
            }
        }
        p.id = Uuid::new_v5(&Uuid::NAMESPACE_URL, format!("env:{name}").as_bytes());
        p.validate()?;
        Ok((p, password))
    }
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = (
                b.get(i + 1).and_then(|c| (*c as char).to_digit(16)),
                b.get(i + 2).and_then(|c| (*c as char).to_digit(16)),
            ) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Profiles defined through the environment, for containers and CI:
///
/// `SQLVANTA_CONNECTIONS="Local MySQL=mysql://root@mysql:3306,Local MariaDB=mysql://root@mariadb:3306"`
///
/// Passwords can be supplied separately as `SQLVANTA_PASSWORD_<N>` where
/// `<N>` is the 1-based position in the list, so they do not appear in the
/// URL. Returns `(profile, password)` pairs.
pub fn profiles_from_env() -> Vec<(ConnectionProfile, Option<String>)> {
    let Ok(list) = std::env::var("SQLVANTA_CONNECTIONS") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (idx, entry) in list.split(',').map(str::trim).filter(|e| !e.is_empty()).enumerate() {
        let (name, url) = match entry.split_once('=') {
            Some((n, u)) if u.contains("://") => (n.trim().to_string(), u.trim()),
            _ => (format!("Connection {}", idx + 1), entry),
        };
        match ConnectionProfile::from_url(&name, url) {
            Ok((p, pw)) => {
                let env_pw = std::env::var(format!("SQLVANTA_PASSWORD_{}", idx + 1)).ok();
                out.push((p, env_pw.or(pw)));
            }
            Err(e) => tracing::warn!("ignoring SQLVANTA_CONNECTIONS entry {}: {e}", idx + 1),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_full_url() {
        let (p, pw) =
            ConnectionProfile::from_url("x", "mysql://app:s%40cret@db.example.com:3307/shop?ssl=verify_identity")
                .unwrap();
        assert_eq!(p.username, "app");
        assert_eq!(pw.as_deref(), Some("s@cret"));
        assert_eq!(p.host, "db.example.com");
        assert_eq!(p.port, 3307);
        assert_eq!(p.database, "shop");
        assert_eq!(p.ssl_mode, SslMode::VerifyIdentity);
        assert!(p.ephemeral);
    }

    #[test]
    fn parse_minimal_url() {
        let (p, pw) = ConnectionProfile::from_url("x", "mariadb://localhost").unwrap();
        assert_eq!(p.username, "root");
        assert_eq!(p.port, 3306);
        assert!(pw.is_none());
    }

    #[test]
    fn parse_other_engines() {
        let (p, _) = ConnectionProfile::from_url("x", "postgres://u@h/db").unwrap();
        assert_eq!((p.engine, p.port), (EngineKind::Postgres, 5432));
        let (p, _) = ConnectionProfile::from_url("x", "sqlserver://sa:pw@h").unwrap();
        assert_eq!((p.engine, p.port, p.username.as_str()), (EngineKind::SqlServer, 1433, "sa"));
        let (p, _) = ConnectionProfile::from_url("x", "sqlite:///tmp/a.db").unwrap();
        assert_eq!((p.engine, p.host.as_str()), (EngineKind::Sqlite, "/tmp/a.db"));
    }

    #[test]
    fn parse_ipv6() {
        let (p, _) = ConnectionProfile::from_url("x", "mysql://u@[::1]:3310").unwrap();
        assert_eq!(p.host, "::1");
        assert_eq!(p.port, 3310);
    }

    #[test]
    fn bad_urls() {
        assert!(ConnectionProfile::from_url("x", "oracle://a").is_err());
        assert!(ConnectionProfile::from_url("x", "mysql://u@h:99999").is_err());
        assert!(ConnectionProfile::from_url("x", "mysql://u@h?ssl=bogus").is_err());
    }

    #[test]
    fn stable_env_ids() {
        let (a, _) = ConnectionProfile::from_url("same", "mysql://u@h").unwrap();
        let (b, _) = ConnectionProfile::from_url("same", "mysql://u@h2").unwrap();
        assert_eq!(a.id, b.id);
    }

    #[test]
    fn display_target_has_no_password() {
        let (p, _) = ConnectionProfile::from_url("x", "mysql://u:pw@h:1").unwrap();
        assert!(!p.display_target().contains("pw"));
    }

    #[test]
    fn validation() {
        let mut p = ConnectionProfile::default();
        assert!(p.validate().is_ok());
        p.host.clear();
        assert!(p.validate().is_err());
    }
}
