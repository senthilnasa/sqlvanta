//! Connection profiles. Passwords are never part of a profile on disk; they
//! live in the encrypted [`crate::vault::Vault`], keyed by profile id.

use serde::{Deserialize, Serialize};
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::auth::AuthKind;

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
    /// `database` holds the service name (or SID).
    Oracle,
    MongoDb,
    /// Redis and Valkey.
    Redis,
}

impl EngineKind {
    pub const ALL: [EngineKind; 7] = [
        EngineKind::MySql,
        EngineKind::Postgres,
        EngineKind::SqlServer,
        EngineKind::Sqlite,
        EngineKind::Oracle,
        EngineKind::MongoDb,
        EngineKind::Redis,
    ];

    pub fn label(self) -> &'static str {
        match self {
            EngineKind::MySql => "MySQL / MariaDB",
            EngineKind::Postgres => "PostgreSQL",
            EngineKind::SqlServer => "SQL Server",
            EngineKind::Sqlite => "SQLite",
            EngineKind::Oracle => "Oracle",
            EngineKind::MongoDb => "MongoDB",
            EngineKind::Redis => "Redis / Valkey",
        }
    }

    pub fn default_port(self) -> u16 {
        match self {
            EngineKind::MySql => 3306,
            EngineKind::Postgres => 5432,
            EngineKind::SqlServer => 1433,
            EngineKind::Sqlite => 0,
            EngineKind::Oracle => 1521,
            EngineKind::MongoDb => 27017,
            EngineKind::Redis => 6379,
        }
    }

    pub fn default_user(self) -> &'static str {
        match self {
            EngineKind::MySql => "root",
            EngineKind::Postgres => "postgres",
            EngineKind::SqlServer => "sa",
            EngineKind::Sqlite | EngineKind::MongoDb | EngineKind::Redis => "",
            EngineKind::Oracle => "system",
        }
    }

    /// Whether the engine talks to a network server (false for SQLite).
    pub fn is_networked(self) -> bool {
        !matches!(self, EngineKind::Sqlite)
    }

    /// Whether the engine speaks SQL (false for MongoDB and Redis, which
    /// have their own tools).
    pub fn is_sql(self) -> bool {
        !matches!(self, EngineKind::MongoDb | EngineKind::Redis)
    }
}

/// A secret that is only held in memory: never serialized, never printed.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Secret(Zeroizing<String>);

impl Secret {
    pub fn new(s: impl Into<String>) -> Self {
        Self(Zeroizing::new(s.into()))
    }

    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0.is_empty() { "Secret(empty)" } else { "Secret(***)" })
    }
}

/// An SSH server on the way to the tunnel's server, like OpenSSH's
/// `ProxyJump`. Its password or key passphrase is stored in the vault under
/// `<profile-id>:ssh:<hop-id>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct JumpHost {
    pub id: Uuid,
    pub host: String,
    pub port: u16,
    pub username: String,
    /// As [`SshConfig::key_path`].
    pub key_path: String,
    pub use_agent: bool,
    /// Filled in before connecting.
    #[serde(skip)]
    pub secret: Secret,
}

impl Default for JumpHost {
    fn default() -> Self {
        Self {
            id: Uuid::new_v4(),
            host: String::new(),
            port: 22,
            username: String::new(),
            key_path: String::new(),
            use_agent: false,
            secret: Secret::default(),
        }
    }
}

/// Settings of the sign-in methods that are not a plain password. None of
/// them is a secret.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AuthOptions {
    /// AWS profile; empty = the environment's credentials or `default`.
    pub aws_profile: String,
    /// AWS region; empty = taken from the host name or the AWS settings.
    pub aws_region: String,
    /// Microsoft Entra tenant (id or domain); empty = the account's own.
    pub entra_tenant: String,
    /// Application (client) id for the device-code sign-in.
    pub entra_client: String,
    /// Google service-account key file; empty = use `gcloud`.
    pub google_key_file: String,
    /// Kerberos service name of PostgreSQL; empty = `postgres`.
    pub krb_service: String,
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
    /// Private key file (OpenSSH, PEM or PuTTY `.ppk`). Empty = password
    /// authentication.
    pub key_path: String,
    /// Sign in with a key held by the SSH agent (OpenSSH agent or Pageant).
    pub use_agent: bool,
    /// Hosts to go through first, in order.
    pub jumps: Vec<JumpHost>,
}

impl Default for SshConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            host: String::new(),
            port: 22,
            username: String::new(),
            key_path: String::new(),
            use_agent: false,
            jumps: Vec::new(),
        }
    }
}

/// HTTP tunnel settings. Its key is stored in the vault under
/// `<profile-id>:http`, never in the profile. See [`crate::http_tunnel`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HttpConfig {
    pub enabled: bool,
    /// Address of the tunnel script.
    pub url: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SslMode {
    /// Plain TCP.
    Disabled,
    /// Encrypt if the server can, else plain TCP (MySQL, PostgreSQL, SQL
    /// Server). Any server certificate is accepted.
    #[default]
    Preferred,
    /// Encrypt or fail, but accept any server certificate.
    Required,
    /// Encrypt and verify the certificate chain against the CA file, without
    /// checking the host name. Without a CA file the host name is checked too.
    VerifyCa,
    /// Encrypt and verify both the chain and the host name.
    VerifyIdentity,
}

impl SslMode {
    pub const ALL: [SslMode; 5] = [SslMode::Disabled, SslMode::Preferred, SslMode::Required, SslMode::VerifyCa, SslMode::VerifyIdentity];

    pub fn label(self) -> &'static str {
        match self {
            SslMode::Disabled => "Disabled",
            SslMode::Preferred => "Preferred - encrypts if the server can",
            SslMode::Required => "Required (no verification)",
            SslMode::VerifyCa => "Verify CA",
            SslMode::VerifyIdentity => "Verify CA + host name",
        }
    }

    /// The label for one engine: the MongoDB and Redis drivers never fall
    /// back to plain TCP, so there "Preferred" is in fact required.
    pub fn label_for(self, engine: EngineKind) -> &'static str {
        match self {
            SslMode::Preferred if !engine.is_sql() => SslMode::Required.label(),
            m => m.label(),
        }
    }

    /// Whether the server's certificate is checked.
    pub fn verifies(self) -> bool {
        matches!(self, SslMode::VerifyCa | SslMode::VerifyIdentity)
    }
}

/// How MongoDB verifies the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum MongoMechanism {
    /// SCRAM, the version chosen with the server.
    #[default]
    Default,
    #[serde(rename = "SCRAM-SHA-1")]
    ScramSha1,
    #[serde(rename = "SCRAM-SHA-256")]
    ScramSha256,
    /// The client certificate is the identity.
    #[serde(rename = "MONGODB-X509")]
    X509,
}

impl MongoMechanism {
    pub const ALL: [MongoMechanism; 4] =
        [MongoMechanism::Default, MongoMechanism::ScramSha256, MongoMechanism::ScramSha1, MongoMechanism::X509];

    pub fn label(self) -> &'static str {
        match self {
            MongoMechanism::Default => "SCRAM (negotiated)",
            MongoMechanism::ScramSha1 => "SCRAM-SHA-1",
            MongoMechanism::ScramSha256 => "SCRAM-SHA-256",
            MongoMechanism::X509 => "X.509 client certificate",
        }
    }
}

/// Settings only MongoDB has. None of them is a secret.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MongoOptions {
    /// `host` is a DNS name with SRV records (`mongodb+srv://`).
    pub srv: bool,
    /// Database that holds the user; empty = `admin`.
    pub auth_source: String,
    pub mechanism: MongoMechanism,
    pub replica_set: String,
    /// Talk to this one member only.
    pub direct: bool,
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
    /// Database selected after connecting (optional). MySQL and SQL Server
    /// accept several separated by `;`: the first is selected and only these
    /// are listed (see [`ConnectionProfile::databases`]).
    pub database: String,
    /// Oracle: `database` is a SID, not a service name.
    pub oracle_sid: bool,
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
    /// MySQL: compress the client/server protocol.
    pub compress: bool,
    /// MySQL: `wait_timeout` of the sessions in seconds (0 = server default).
    pub idle_timeout_secs: u64,
    /// Ping idle query connections this often, in seconds (0 = never).
    pub keepalive_secs: u64,
    /// MySQL `sql_mode` of the sessions; `None` keeps the server's value.
    pub sql_mode: Option<String>,
    /// Character set for `SET NAMES`; empty = `utf8mb4`.
    pub charset: String,
    /// PEM client certificate and key for mutual TLS.
    pub ssl_cert_path: String,
    pub ssl_key_path: String,
    /// Unix socket to use instead of host and port (not on Windows).
    pub socket: String,
    /// Allow `mysql_clear_password` (LDAP / PAM). Only sent over TLS or SSH.
    pub cleartext_plugin: bool,
    /// How to sign in. See [`ConnectionProfile::auth_kind`].
    pub auth: AuthKind,
    pub auth_options: AuthOptions,
    pub ssh: SshConfig,
    pub http_tunnel: HttpConfig,
    pub mongo: MongoOptions,
    /// The server's own address while `host` and `port` point at a tunnel.
    #[serde(skip)]
    pub via_tunnel: Option<(String, u16)>,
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
            oracle_sid: false,
            ssl_mode: SslMode::Preferred,
            ssl_ca_path: String::new(),
            connect_timeout_secs: 10,
            read_only: false,
            save_password: true,
            init_sql: String::new(),
            color: None,
            pool_max: 4,
            notes: String::new(),
            compress: false,
            idle_timeout_secs: 0,
            keepalive_secs: 0,
            sql_mode: None,
            charset: String::new(),
            ssl_cert_path: String::new(),
            ssl_key_path: String::new(),
            socket: String::new(),
            cleartext_plugin: false,
            auth: AuthKind::Password,
            auth_options: AuthOptions::default(),
            ssh: SshConfig::default(),
            http_tunnel: HttpConfig::default(),
            mongo: MongoOptions::default(),
            via_tunnel: None,
            ephemeral: false,
        }
    }
}

impl ConnectionProfile {
    /// `user@host:port` — safe to display and log (no password).
    pub fn display_target(&self) -> String {
        if self.engine == EngineKind::Sqlite {
            return self.host.clone();
        }
        if !self.engine.is_sql() {
            let at = if self.username.is_empty() { String::new() } else { format!("{}@", self.username) };
            let port = if self.has_port() { format!(":{}", self.port) } else { String::new() };
            return format!("{at}{}{port}", self.host);
        }
        format!("{}@{}:{}", self.username, self.host, self.port)
    }

    /// Whether `port` is used: not with a MongoDB SRV name or a list of hosts.
    pub fn has_port(&self) -> bool {
        !(self.engine == EngineKind::MongoDb && (self.mongo.srv || self.host.contains(',')))
    }

    /// The sign-in method in use; older files only had the clear-text switch.
    pub fn auth_kind(&self) -> AuthKind {
        match self.auth {
            AuthKind::Password if self.cleartext_plugin && self.engine == EngineKind::MySql => AuthKind::Ldap,
            a => a,
        }
    }

    /// Change the sign-in method, keeping the MySQL plugin switch in step.
    pub fn set_auth(&mut self, auth: AuthKind) {
        self.auth = auth;
        self.cleartext_plugin = self.engine == EngineKind::MySql && auth == AuthKind::Ldap;
    }

    /// Whether connecting needs a password from the user.
    pub fn needs_password(&self) -> bool {
        if self.engine == EngineKind::MongoDb && (self.mongo.mechanism == MongoMechanism::X509 || self.username.is_empty()) {
            return false;
        }
        self.engine.is_networked() && self.auth_kind().uses_password()
    }

    /// The server's real address, also while connected through a tunnel.
    pub fn endpoint(&self) -> (&str, u16) {
        match &self.via_tunnel {
            Some((h, p)) => (h, *p),
            None => (self.host.trim(), self.port),
        }
    }

    /// Whether the server's certificate must name the host. "Verify CA"
    /// without a CA file would otherwise accept any publicly issued one.
    pub fn checks_host_name(&self) -> bool {
        self.ssl_mode == SslMode::VerifyIdentity || (self.ssl_mode == SslMode::VerifyCa && self.ssl_ca_path.trim().is_empty())
    }

    /// Whether the server is reached through an SSH or an HTTP tunnel.
    pub fn tunnelled(&self) -> bool {
        self.ssh.enabled || self.http_tunnel.enabled
    }

    /// The vault-key suffix of the secret the tunnel in use needs.
    pub fn tunnel_suffix(&self) -> &'static str {
        if self.http_tunnel.enabled {
            ":http"
        } else {
            ":ssh"
        }
    }

    /// The same secret's key in the operating system's credential store.
    pub fn tunnel_store_key(&self) -> String {
        format!("{}:{}", &self.tunnel_suffix()[1..], self.id)
    }

    /// Whether the server is this computer itself. A host behind a tunnel is
    /// not: "localhost" there names the far side.
    pub fn on_this_computer(&self) -> bool {
        !self.tunnelled() && self.endpoint().0.split(',').all(is_loopback)
    }

    /// Whether an open connection sends data unprotected over a network.
    /// `tls` is what the server reported.
    pub fn exposed(&self, tls: bool) -> bool {
        let local_socket = cfg!(unix) && !self.socket.trim().is_empty();
        self.engine.is_networked() && !tls && !self.tunnelled() && !local_socket && !self.on_this_computer()
    }

    /// The keys this connection may have in the operating system's credential
    /// store (see [`crate::jobs::secret_key`]).
    pub fn credential_store_keys(&self) -> Vec<String> {
        let id = self.id;
        let mut v = vec![format!("db:{id}"), format!("ssh:{id}")];
        v.extend(self.ssh.jumps.iter().map(|j| format!("ssh:{id}:ssh:{}", j.id)));
        if !self.http_tunnel.url.is_empty() {
            v.push(format!("http:{id}"));
        }
        v
    }

    /// The vault keys a connection may have, as suffixes of its id, that may be
    /// shared or exported. The HTTP tunnel's key (`:http`) is not one of them.
    pub fn secret_suffixes(&self) -> Vec<String> {
        let mut v = vec![String::new(), ":ssh".to_string()];
        v.extend(self.ssh.jumps.iter().map(|j| format!(":ssh:{}", j.id)));
        v
    }

    /// Put the jump hosts' saved secrets in place; `get` looks up a vault key
    /// of the connection `id`.
    pub fn load_jump_secrets(&mut self, id: Uuid, mut get: impl FnMut(&str) -> Option<Zeroizing<String>>) {
        for j in &mut self.ssh.jumps {
            if j.secret.is_empty() {
                if let Some(s) = get(&format!("{id}:ssh:{}", j.id)) {
                    j.secret = Secret(s);
                }
            }
        }
    }

    /// The databases named in [`Self::database`], split at `;`.
    pub fn databases(&self) -> Vec<&str> {
        // Oracle's `database` is the service name, not a schema.
        if self.engine == EngineKind::Oracle {
            return Vec::new();
        }
        self.database.split(';').map(str::trim).filter(|d| !d.is_empty()).collect()
    }

    /// The database the browser and new tabs open: in Oracle the user's own
    /// schema, elsewhere the first one named.
    pub fn start_database(&self) -> String {
        match self.engine {
            EngineKind::Oracle => self.username.split_whitespace().next().unwrap_or_default().to_uppercase(),
            _ => self.first_database().to_string(),
        }
    }

    /// The database to select after connecting; empty when none is named.
    pub fn first_database(&self) -> &str {
        self.databases().first().copied().unwrap_or("")
    }

    /// Whether the object browser and lists should show `name`: always, unless
    /// the connection names its databases (MySQL and SQL Server).
    pub fn shows_database(&self, name: &str) -> bool {
        let list = self.databases();
        !matches!(self.engine, EngineKind::MySql | EngineKind::SqlServer)
            || list.is_empty()
            || list.iter().any(|d| d.eq_ignore_ascii_case(name))
    }

    pub fn validate(&self) -> Result<()> {
        if self.name.trim().is_empty() {
            return Err(Error::invalid("Connection name is required"));
        }
        if self.host.trim().is_empty() {
            return Err(Error::invalid(if self.engine == EngineKind::Sqlite { "Database file is required" } else { "Host is required" }));
        }
        if self.engine == EngineKind::Sqlite {
            return Ok(());
        }
        if self.port == 0 && self.has_port() {
            return Err(Error::invalid("Port must be between 1 and 65535"));
        }
        crate::auth::validate(self)?;
        // MongoDB may run without authentication; Redis may have a password only.
        if self.username.trim().is_empty() && self.auth_kind().needs_username() && self.engine.is_sql() {
            return Err(Error::invalid("User name is required"));
        }
        if self.ssh.enabled && (self.ssh.host.trim().is_empty() || self.ssh.username.trim().is_empty()) {
            return Err(Error::invalid("SSH tunnel needs a host and a user name"));
        }
        if self.ssh.enabled && self.ssh.jumps.iter().any(|j| j.host.trim().is_empty() || j.username.trim().is_empty() || j.port == 0) {
            return Err(Error::invalid("Every SSH jump host needs a host, a port and a user name"));
        }
        if self.http_tunnel.enabled {
            if self.ssh.enabled {
                return Err(Error::invalid("Use either the SSH tunnel or the HTTP tunnel, not both"));
            }
            crate::http_tunnel::address(&self.http_tunnel.url)?;
            if !self.socket.trim().is_empty() {
                return Err(Error::invalid("A local socket cannot be used through an HTTP tunnel"));
            }
            if self.engine == EngineKind::MongoDb && (self.mongo.srv || self.host.contains(',')) {
                return Err(Error::invalid("An HTTP tunnel needs one MongoDB host, not an SRV name or a list"));
            }
        }
        if self.engine == EngineKind::Oracle && self.database.trim().is_empty() {
            return Err(Error::invalid("The service name (or SID) is required"));
        }
        if self.engine == EngineKind::MySql {
            let plain = |s: &str, more: &str| s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || more.contains(c));
            if !plain(self.charset.trim(), "") {
                return Err(Error::invalid("Invalid character set name"));
            }
            if !self.sql_mode.as_deref().is_none_or(|m| plain(m, ", ")) {
                return Err(Error::invalid("SQL mode may only hold mode names separated by commas"));
            }
            if !self.socket.trim().is_empty() && self.ssh.enabled {
                return Err(Error::invalid("A local socket cannot be used through an SSH tunnel"));
            }
        }
        if !self.engine.is_sql() {
            self.validate_nosql()?;
        }
        // MongoDB takes certificate and key in one file.
        if self.engine != EngineKind::MongoDb && self.ssl_cert_path.trim().is_empty() != self.ssl_key_path.trim().is_empty() {
            return Err(Error::invalid("A client certificate and its key must be given together"));
        }
        if self.engine == EngineKind::Oracle && self.ssl_mode == SslMode::Required {
            return Err(Error::invalid("Oracle cannot encrypt without checking the certificate: choose \"Verify CA\" on the SSL page"));
        }
        if self.ssl_mode.verifies() && !self.ssl_ca_path.trim().is_empty() && !std::path::Path::new(self.ssl_ca_path.trim()).exists() {
            return Err(Error::invalid(format!("CA certificate file not found: {}", self.ssl_ca_path)));
        }
        Ok(())
    }

    /// The TLS rules of the MongoDB and Redis drivers.
    fn validate_nosql(&self) -> Result<()> {
        if self.ssl_mode == SslMode::VerifyCa {
            return Err(Error::invalid("MongoDB and Redis connections verify the certificate and the host name together"));
        }
        // Through a tunnel the server is reached as 127.0.0.1, which its
        // certificate does not name.
        if self.tunnelled() && self.ssl_mode == SslMode::VerifyIdentity {
            return Err(Error::invalid(
                "Through an SSH tunnel the MongoDB and Redis drivers cannot check the server's host name: use \"Required (no \
                 verification)\" encryption",
            ));
        }
        match self.engine {
            EngineKind::Redis => {
                let db = self.database.trim();
                if !db.is_empty() && db.parse::<u32>().is_err() {
                    return Err(Error::invalid("The Redis database is a number, such as 0"));
                }
            }
            EngineKind::MongoDb => {
                if self.ssh.enabled && (self.mongo.srv || self.host.contains(',')) {
                    return Err(Error::invalid("An SSH tunnel needs one MongoDB host, not an SRV name or a list"));
                }
                if self.mongo.mechanism == MongoMechanism::X509 && (self.ssl_mode == SslMode::Disabled || self.ssl_cert_path.is_empty()) {
                    return Err(Error::invalid("X.509 sign-in needs TLS and a client certificate"));
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Parse `mysql://user[:password]@host[:port][/database][?ssl=disabled|preferred|required|verify_ca|verify_identity]`.
    /// Returns the profile and the password, if one was given.
    pub fn from_url(name: &str, url: &str) -> Result<(Self, Option<String>)> {
        if let Some(parsed) = crate::nosql_url::parse(name, url) {
            return parsed;
        }
        if let Some(path) = url.strip_prefix("sqlite://") {
            // `sqlite:///C:/data/a.db` is the usual way to write a Windows path.
            let path = match path.as_bytes() {
                [b'/', drive, b':', ..] if drive.is_ascii_alphabetic() => &path[1..],
                _ => path,
            };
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
        } else if let Some(r) = url.strip_prefix("oracle://") {
            (EngineKind::Oracle, r)
        } else {
            return Err(Error::invalid(
                "URL must start with mysql://, mariadb://, postgres://, sqlserver://, oracle://, sqlite://, mongodb://, \
                 mongodb+srv://, redis://, rediss:// or valkey://",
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
            let (h, p) = stripped.split_once(']').ok_or_else(|| Error::invalid("Invalid IPv6 host"))?;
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
            port.parse::<u16>().map_err(|_| Error::invalid(format!("Invalid port '{port}'")))?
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
        if engine == EngineKind::Oracle {
            // `?sid=NAME` connects by SID instead of the service name.
            if let Some(sid) = query.and_then(|q| q.split('&').find_map(|p| p.strip_prefix("sid="))) {
                p.database = percent_decode(sid);
                p.oracle_sid = true;
            }
        }
        if let Some(q) = query {
            for pair in q.split('&') {
                if let Some((k, v)) = pair.split_once('=') {
                    match (k, v) {
                        ("ssl" | "ssl-mode" | "sslmode", v) => {
                            p.ssl_mode = match v.to_ascii_lowercase().as_str() {
                                "disabled" | "false" | "0" => SslMode::Disabled,
                                // Oracle cannot encrypt without checking the chain: asking for TLS means TCPS.
                                "required" | "true" | "1" if engine == EngineKind::Oracle => SslMode::VerifyCa,
                                "preferred" => SslMode::Preferred,
                                "required" | "true" | "1" => SslMode::Required,
                                "verify_ca" => SslMode::VerifyCa,
                                "verify_identity" => SslMode::VerifyIdentity,
                                other => return Err(Error::invalid(format!("Unknown ssl mode '{other}'"))),
                            }
                        }
                        ("ssl-ca" | "ssl_ca", v) => p.ssl_ca_path = percent_decode(v),
                        ("read-only" | "read_only", v) => p.read_only = v == "1" || v == "true",
                        ("http-tunnel" | "http_tunnel", v) => {
                            p.http_tunnel = HttpConfig { enabled: true, url: percent_decode(v) };
                            crate::http_tunnel::address(&p.http_tunnel.url)?;
                        }
                        ("auth", v) => {
                            let kind = AuthKind::from_key(v).ok_or_else(|| Error::invalid(format!("Unknown sign-in method '{v}'")))?;
                            p.set_auth(kind);
                        }
                        ("aws-profile", v) => p.auth_options.aws_profile = percent_decode(v),
                        ("aws-region", v) => p.auth_options.aws_region = percent_decode(v),
                        ("tenant", v) => p.auth_options.entra_tenant = percent_decode(v),
                        ("client-id", v) => p.auth_options.entra_client = percent_decode(v),
                        ("google-key", v) => p.auth_options.google_key_file = percent_decode(v),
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

fn is_loopback(host: &str) -> bool {
    let h = host.trim().trim_start_matches('[').trim_end_matches(']').to_ascii_lowercase();
    // "." and "(local)" are SQL Server's names for this computer.
    matches!(h.as_str(), "localhost" | "." | "(local)")
        || h.ends_with(".localhost")
        || h.parse::<std::net::IpAddr>().is_ok_and(|a| a.is_loopback())
}

pub(crate) fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) =
                (b.get(i + 1).and_then(|c| (*c as char).to_digit(16)), b.get(i + 2).and_then(|c| (*c as char).to_digit(16)))
            {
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
    fn certificate_checks_per_engine() {
        for engine in EngineKind::ALL.into_iter().filter(|e| e.is_networked()) {
            let mut p = ConnectionProfile {
                engine,
                host: "db".into(),
                port: engine.default_port(),
                username: "app".into(),
                database: "1".into(),
                ssl_mode: SslMode::VerifyCa,
                ..Default::default()
            };
            assert_eq!(p.validate().is_ok(), engine.is_sql(), "verify CA: {engine:?}");
            p.ssl_mode = SslMode::VerifyIdentity;
            p.validate().unwrap_or_else(|e| panic!("verify identity: {engine:?}: {e}"));
        }
    }

    #[test]
    fn tls_modes_keep_their_meaning() {
        let mode = |json: &str| serde_json::from_str::<SslMode>(json).unwrap();
        assert_eq!(mode("\"preferred\""), SslMode::Preferred, "as written by 2.2.0");
        assert_eq!(mode("\"required\""), SslMode::Required);
        assert_eq!(ConnectionProfile::default().ssl_mode, SslMode::Preferred);
        for (value, want) in [("required", SslMode::Required), ("true", SslMode::Required), ("preferred", SslMode::Preferred)] {
            let (p, _) = ConnectionProfile::from_url("x", &format!("mysql://u@db?ssl-mode={value}")).unwrap();
            assert_eq!(p.ssl_mode, want, "{value}");
        }
        let oracle =
            ConnectionProfile { engine: EngineKind::Oracle, database: "X".into(), ssl_mode: SslMode::Required, ..Default::default() };
        assert!(oracle.validate().is_err(), "it would be plain TCP");
        let mut p = ConnectionProfile { ssl_mode: SslMode::VerifyCa, ..Default::default() };
        assert!(p.checks_host_name(), "no CA file");
        p.ssl_ca_path = "ca.pem".into();
        assert!(!p.checks_host_name());
    }

    #[test]
    fn exposed_connections() {
        let mut p = ConnectionProfile { host: "db.example.com".into(), ..Default::default() };
        assert!(p.exposed(false) && !p.exposed(true));
        for local in ["127.0.0.1", "localhost", "[::1]", "db.localhost"] {
            p.host = local.into();
            assert!(!p.exposed(false) && p.on_this_computer(), "{local}");
        }
        p.ssh.enabled = true;
        assert!(!p.exposed(false), "the tunnel encrypts");
        assert!(!p.on_this_computer(), "localhost of the SSH server");
    }

    #[test]
    fn credential_store_keys_match_the_job_keys() {
        let p = ConnectionProfile { ssh: SshConfig { jumps: vec![JumpHost::default()], ..Default::default() }, ..Default::default() };
        let (id, hop) = (p.id, p.ssh.jumps[0].id);
        assert_eq!(p.credential_store_keys(), [crate::jobs::secret_key(&p), format!("ssh:{id}"), format!("ssh:{id}:ssh:{hop}")]);
    }

    #[test]
    fn parse_full_url() {
        let (p, pw) = ConnectionProfile::from_url("x", "mysql://app:s%40cret@db.example.com:3307/shop?ssl=verify_identity").unwrap();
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
        let (p, _) = ConnectionProfile::from_url("x", "sqlite:///C:/data/a.db").unwrap();
        assert_eq!(p.host, "C:/data/a.db");
        assert_eq!(p.display_target(), "C:/data/a.db");
    }

    #[test]
    fn parse_oracle() {
        let (p, pw) = ConnectionProfile::from_url("x", "oracle://scott:ti%40ger@db/FREEPDB1").unwrap();
        assert_eq!((p.engine, p.port, p.database.as_str(), p.oracle_sid), (EngineKind::Oracle, 1521, "FREEPDB1", false));
        assert_eq!(pw.as_deref(), Some("ti@ger"));
        assert_eq!((p.first_database(), p.start_database().as_str()), ("", "SCOTT"));
        let (p, _) = ConnectionProfile::from_url("x", "oracle://system@db:1600?sid=ORCL").unwrap();
        assert_eq!((p.port, p.database.as_str(), p.oracle_sid), (1600, "ORCL", true));
    }

    #[test]
    fn parse_ipv6() {
        let (p, _) = ConnectionProfile::from_url("x", "mysql://u@[::1]:3310").unwrap();
        assert_eq!(p.host, "::1");
        assert_eq!(p.port, 3310);
    }

    #[test]
    fn bad_urls() {
        assert!(ConnectionProfile::from_url("x", "oracle://a").is_err()); // no service name
        assert!(ConnectionProfile::from_url("x", "db2://a").is_err());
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
    fn several_databases() {
        let p = ConnectionProfile { database: " shop ; ;logs".into(), ..Default::default() };
        assert_eq!(p.databases(), ["shop", "logs"]);
        assert_eq!(p.first_database(), "shop");
        assert!(p.shows_database("LOGS") && !p.shows_database("mysql"));
        assert!(ConnectionProfile::default().shows_database("mysql"));
        let pg = ConnectionProfile { engine: EngineKind::Postgres, ..p };
        assert!(pg.shows_database("public"));
    }

    #[test]
    fn session_options_are_checked() {
        let p = ConnectionProfile { sql_mode: Some("ANSI'; DROP".into()), ..Default::default() };
        assert!(p.validate().is_err());
        let p = ConnectionProfile { charset: "latin1; x".into(), ..Default::default() };
        assert!(p.validate().is_err());
        let p = ConnectionProfile { ssl_cert_path: "c.pem".into(), ..Default::default() };
        assert!(p.validate().is_err());
    }

    #[test]
    fn validation() {
        let mut p = ConnectionProfile::default();
        assert!(p.validate().is_ok());
        p.host.clear();
        assert!(p.validate().is_err());
    }

    #[test]
    fn old_files_load_and_secrets_are_never_written_or_printed() {
        let old = r#"{"id":"6f9619ff-8b86-d011-b42d-00cf4fc964ff","name":"Old","engine":"postgres","host":"h","port":5432,
                      "username":"u","ssh":{"enabled":true,"host":"b","port":22,"username":"s","key_path":""}}"#;
        let mut p: ConnectionProfile = serde_json::from_str(old).unwrap();
        assert!(p.validate().is_ok());
        assert_eq!((p.auth_kind(), p.ssh.jumps.len(), &p.auth_options), (AuthKind::Password, 0, &AuthOptions::default()));
        p.ssh.jumps.push(JumpHost { secret: Secret::new("hop-password-42"), ..Default::default() });
        let written = serde_json::to_string(&p).unwrap();
        assert!(!written.contains("hop-password-42") && !written.contains("secret"));
        assert!(!format!("{p:?}").contains("hop-password-42"));
        let id = p.id;
        assert_eq!(p.secret_suffixes(), ["".to_string(), ":ssh".into(), format!(":ssh:{}", p.ssh.jumps[0].id)]);
        let mut q: ConnectionProfile = serde_json::from_str(&written).unwrap();
        assert!(q.ssh.jumps[0].secret.is_empty());
        q.load_jump_secrets(id, |k| k.ends_with(&q_suffix(&p)).then(|| Zeroizing::new("back".into())));
        assert_eq!(q.ssh.jumps[0].secret.expose(), "back");
    }

    fn q_suffix(p: &ConnectionProfile) -> String {
        format!(":ssh:{}", p.ssh.jumps[0].id)
    }

    #[test]
    fn sign_in_from_a_url() {
        let (p, _) =
            ConnectionProfile::from_url("x", "postgres://u@db/x?auth=aws_iam&aws-region=eu-west-1&aws-profile=dev&ssl=verify_identity")
                .unwrap();
        assert_eq!((p.auth_kind(), p.auth_options.aws_region.as_str()), (AuthKind::AwsIam, "eu-west-1"));
        assert!(ConnectionProfile::from_url("x", "postgres://u@db?auth=magic").is_err());
    }
}
