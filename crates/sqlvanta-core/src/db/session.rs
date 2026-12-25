//! Connections to a server.
//!
//! A [`Session`] owns a small connection pool used for metadata and
//! background work, and hands out dedicated connections for query tabs so
//! that each tab has its own transaction and session variables.

use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use mysql_async::prelude::*;
use mysql_async::{ClientIdentity, Compression, Conn, Opts, OptsBuilder, Pool, PoolConstraints, PoolOpts, SslOpts};
use serde::{Deserialize, Serialize};

use crate::auth::{self, AuthKind};
use crate::profile::{ConnectionProfile, SslMode};
use crate::sql::{quote_literal, split_statements, BACKSLASH_ESCAPES_ON};
use crate::{Error, Result};

/// Which server family we are talking to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Flavor {
    MySql,
    MariaDb,
    Postgres,
    SqlServer,
    Sqlite,
    Oracle,
    MongoDb,
    Redis,
    Valkey,
}

impl Flavor {
    pub fn name(self) -> &'static str {
        match self {
            Flavor::MySql => "MySQL",
            Flavor::MariaDb => "MariaDB",
            Flavor::Postgres => "PostgreSQL",
            Flavor::SqlServer => "SQL Server",
            Flavor::Sqlite => "SQLite",
            Flavor::Oracle => "Oracle",
            Flavor::MongoDb => "MongoDB",
            Flavor::Redis => "Redis",
            Flavor::Valkey => "Valkey",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerInfo {
    /// Full `@@version` string, e.g. `8.4.3` or `11.4.4-MariaDB-ubu2404`.
    pub version: String,
    pub flavor: Flavor,
    pub major: u16,
    pub minor: u16,
    pub patch: u16,
    pub tls: bool,
    pub current_user: String,
}

impl ServerInfo {
    pub fn parse_version(version: &str) -> (Flavor, u16, u16, u16) {
        let flavor = if version.to_ascii_lowercase().contains("mariadb") { Flavor::MariaDb } else { Flavor::MySql };
        // MariaDB 10.x used to report "5.5.5-10.x.y-MariaDB" over the wire.
        let v = version.strip_prefix("5.5.5-").unwrap_or(version);
        let nums: Vec<u16> =
            v.split(|c: char| !c.is_ascii_digit()).filter(|s| !s.is_empty()).take(3).map(|s| s.parse().unwrap_or(0)).collect();
        (flavor, nums.first().copied().unwrap_or(0), nums.get(1).copied().unwrap_or(0), nums.get(2).copied().unwrap_or(0))
    }

    /// `version >= (major, minor, patch)`
    pub fn at_least(&self, major: u16, minor: u16, patch: u16) -> bool {
        (self.major, self.minor, self.patch) >= (major, minor, patch)
    }

    pub fn is_mariadb(&self) -> bool {
        self.flavor == Flavor::MariaDb
    }

    /// Whether `CHECK` constraints are enforced and listed in
    /// `information_schema.CHECK_CONSTRAINTS`.
    pub fn supports_check_constraints(&self) -> bool {
        match self.flavor {
            Flavor::MySql => self.at_least(8, 0, 16),
            Flavor::MariaDb => self.at_least(10, 2, 1),
            _ => true,
        }
    }

    /// `ALTER TABLE ... RENAME COLUMN`.
    pub fn supports_rename_column(&self) -> bool {
        match self.flavor {
            Flavor::MySql => self.at_least(8, 0, 0),
            Flavor::MariaDb => self.at_least(10, 5, 2),
            _ => true,
        }
    }

    /// Statement for a per-session execution timeout (0 disables it).
    pub fn timeout_statement(&self, secs: u64) -> Option<String> {
        match self.flavor {
            // Applies to read-only SELECT statements only.
            Flavor::MySql if self.at_least(5, 7, 8) => Some(format!("SET SESSION max_execution_time = {}", secs * 1000)),
            Flavor::MariaDb if self.at_least(10, 1, 1) => Some(format!("SET SESSION max_statement_time = {secs}")),
            _ => None,
        }
    }

    pub fn label(&self) -> String {
        format!("{} {}.{}.{}", self.flavor.name(), self.major, self.minor, self.patch)
    }
}

/// Result of a connection test.
#[derive(Debug, Clone)]
pub struct TestReport {
    pub info: ServerInfo,
    pub connect_time: Duration,
    pub ping_time: Duration,
}

/// An open session to one server, built from a profile.
pub struct Session {
    pub profile: ConnectionProfile,
    pub info: ServerInfo,
    opts: Opts,
    /// The pool and the token it signs in with (empty for passwords).
    pool: Mutex<(zeroize::Zeroizing<String>, Pool)>,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("target", &self.profile.display_target())
            .field("server", &self.info.version)
            .finish_non_exhaustive()
    }
}

fn ssl_opts(profile: &ConnectionProfile) -> Option<SslOpts> {
    let ca_path = profile.ssl_ca_path.trim().to_string();
    let ca = move || {
        if ca_path.is_empty() {
            Vec::new()
        } else {
            vec![PathBuf::from(ca_path.clone()).into()]
        }
    };
    let (cert, key) = (profile.ssl_cert_path.trim(), profile.ssl_key_path.trim());
    let identity =
        (!cert.is_empty() && !key.is_empty()).then(|| ClientIdentity::new(PathBuf::from(cert).into(), PathBuf::from(key).into()));
    let opts = match profile.ssl_mode {
        SslMode::Disabled => None,
        SslMode::Preferred | SslMode::Required => {
            Some(SslOpts::default().with_danger_accept_invalid_certs(true).with_danger_skip_domain_validation(true))
        }
        SslMode::VerifyCa | SslMode::VerifyIdentity => Some(
            SslOpts::default()
                .with_root_certs(ca())
                // With a CA file, only that one is trusted.
                .with_disable_built_in_roots(!profile.ssl_ca_path.trim().is_empty())
                .with_danger_skip_domain_validation(!profile.checks_host_name()),
        ),
    };
    // Through a tunnel the certificate names the real server, not 127.0.0.1.
    let name = profile.via_tunnel.as_ref().map(|(host, _)| host.clone());
    opts.map(|o| o.with_client_identity(identity).with_danger_tls_hostname_override(name))
}

/// Statements run on every new session and again after the pool resets one,
/// in this order.
fn session_statements(profile: &ConnectionProfile) -> Vec<String> {
    let charset = match profile.charset.trim() {
        "" => "utf8mb4",
        c => c,
    };
    let mut v = vec![format!("SET NAMES {charset}")];
    if let Some(mode) = &profile.sql_mode {
        v.push(format!("SET SESSION sql_mode = {}", quote_literal(mode.trim())));
    }
    if profile.idle_timeout_secs > 0 {
        v.push(format!("SET SESSION wait_timeout = {}", profile.idle_timeout_secs));
    }
    if profile.read_only {
        v.push("SET SESSION TRANSACTION READ ONLY".to_string());
    }
    v.extend(split_statements(&profile.init_sql).into_iter().map(|s| s.sql));
    v
}

/// Pooled connections run the program's own statements only, so they always
/// read backslashes the way those are written. Query tabs and scripts use
/// [`Session::dedicated`], which keeps the server's `sql_mode`.
fn pool_of(opts: Opts) -> Pool {
    let mut setup = opts.setup().to_vec();
    // The driver runs these from the end of the list: this one comes last.
    setup.insert(0, BACKSLASH_ESCAPES_ON.to_string());
    Pool::new(OptsBuilder::from_opts(opts).setup(setup))
}

/// Build driver options. `with_tls` = false forces plain TCP (used for the
/// fallback of [`SslMode::Preferred`]).
fn build_opts(profile: &ConnectionProfile, password: Option<&str>, with_tls: bool) -> Opts {
    // The driver runs these from the end of the list.
    let mut setup = session_statements(profile);
    setup.reverse();
    let socket = Some(profile.socket.trim()).filter(|s| !s.is_empty() && cfg!(unix));
    let ssl = if with_tls && socket.is_none() { ssl_opts(profile) } else { None };
    // A clear-text password only ever travels inside TLS or an SSH tunnel.
    // LDAP, PAM and every token sign-in use it.
    let cleartext = if profile.auth.is_token() {
        ssl.is_some()
    } else {
        (profile.cleartext_plugin || profile.auth == AuthKind::Ldap) && (ssl.is_some() || profile.ssh.enabled)
    };
    let db = profile.first_database();
    let builder = OptsBuilder::default()
        .ip_or_hostname(profile.host.trim())
        .tcp_port(profile.port)
        .user(Some(profile.username.clone()))
        .pass(password.map(str::to_string))
        .db_name(if db.is_empty() { None } else { Some(db.to_string()) })
        .setup(setup)
        .socket(socket.map(str::to_string))
        .compression(profile.compress.then(Compression::default))
        .enable_cleartext_plugin(cleartext)
        .tcp_keepalive(Some(Duration::from_secs(60)))
        .client_found_rows(true)
        .prefer_socket(false)
        .stmt_cache_size(32)
        .pool_opts(
            PoolOpts::default()
                .with_constraints(PoolConstraints::new(0, profile.pool_max.max(1)).expect("valid constraints"))
                .with_inactive_connection_ttl(Duration::from_secs(300))
                .with_ttl_check_interval(Duration::from_secs(60)),
        )
        .ssl_opts(ssl);
    builder.into()
}

fn connect_timeout(profile: &ConnectionProfile) -> Duration {
    Duration::from_secs(profile.connect_timeout_secs.clamp(1, 300))
}

async fn open_conn(profile: &ConnectionProfile, opts: Opts) -> Result<Conn> {
    let target = format!("{}:{}", profile.host, profile.port);
    match tokio::time::timeout(connect_timeout(profile), Conn::new(opts)).await {
        Err(_) => Err(Error::Timeout(target)),
        Ok(Ok(c)) => Ok(c),
        Ok(Err(e)) => Err(match e {
            mysql_async::Error::Server(_) => Error::from(e),
            mysql_async::Error::Io(io) => Error::Connect { target, reason: io.to_string() },
            other => Error::Connect { target, reason: other.to_string() },
        }),
    }
}

/// Connect once, applying the TLS fallback for `Preferred` mode. Returns the
/// connection and the options that worked.
async fn connect_with_fallback(profile: &ConnectionProfile, password: Option<&str>) -> Result<(Conn, Opts, bool)> {
    let opts = build_opts(profile, password, true);
    let tls = opts.ssl_opts().is_some();
    match open_conn(profile, opts.clone()).await {
        Ok(c) => Ok((c, opts, tls)),
        Err(Error::Connect { reason, .. })
            if profile.ssl_mode == SslMode::Preferred
                && !auth::tls_required(profile)
                && (reason.contains("does not have this capability")
                    || reason.to_ascii_lowercase().contains("ssl")
                    || reason.to_ascii_lowercase().contains("tls")) =>
        {
            tracing::info!("server {} does not support TLS, falling back to plain TCP", profile.display_target());
            let plain = build_opts(profile, password, false);
            let c = open_conn(profile, plain.clone()).await?;
            Ok((c, plain, false))
        }
        Err(e) => Err(e),
    }
}

async fn read_server_info(conn: &mut Conn, tls: bool) -> Result<ServerInfo> {
    let row: Option<(String, String)> = conn.query_first("SELECT @@version, CURRENT_USER()").await?;
    let (version, current_user) = row.unwrap_or_default();
    let (flavor, major, minor, patch) = ServerInfo::parse_version(&version);
    Ok(ServerInfo { version, flavor, major, minor, patch, tls, current_user })
}

impl Session {
    /// Test a profile without keeping the connection.
    pub async fn test(profile: &ConnectionProfile, password: Option<&str>) -> Result<TestReport> {
        crate::init_tls();
        profile.validate()?;
        let started = Instant::now();
        let secret = auth::secret(profile, password.unwrap_or_default()).await?;
        let password = profile.auth.is_token().then_some(secret.as_str()).or(password);
        let (mut conn, _, tls) = connect_with_fallback(profile, password).await?;
        let connect_time = started.elapsed();
        let p = Instant::now();
        conn.ping().await?;
        let ping_time = p.elapsed();
        let info = read_server_info(&mut conn, tls).await?;
        let _ = conn.disconnect().await;
        Ok(TestReport { info, connect_time, ping_time })
    }

    /// Open a session. The first connection is made eagerly so that errors
    /// (wrong password, unreachable host) surface immediately.
    pub async fn connect(profile: ConnectionProfile, password: Option<&str>) -> Result<Session> {
        crate::init_tls();
        profile.validate()?;
        let secret = auth::secret(&profile, password.unwrap_or_default()).await?;
        let token = profile.auth.is_token();
        let password = token.then_some(secret.as_str()).or(password);
        let (mut conn, opts, tls) = connect_with_fallback(&profile, password).await?;
        let info = read_server_info(&mut conn, tls).await?;
        let _ = conn.disconnect().await;
        let kept = if token { secret.clone() } else { Default::default() };
        let pool = Mutex::new((kept, pool_of(opts.clone())));
        tracing::info!("connected to {} ({})", profile.display_target(), info.version);
        Ok(Session { profile, info, opts, pool })
    }

    /// A pooled connection for short metadata / background operations.
    pub async fn conn(&self) -> Result<Conn> {
        let target = format!("{}:{}", self.profile.host, self.profile.port);
        let pool = self.current_pool().await?;
        match tokio::time::timeout(connect_timeout(&self.profile), pool.get_conn()).await {
            Err(_) => Err(Error::Timeout(target)),
            Ok(r) => r.map_err(Error::from),
        }
    }

    /// A new dedicated connection (not pooled) for a query tab or a long
    /// running job such as a backup.
    pub async fn dedicated(&self) -> Result<Conn> {
        open_conn(&self.profile, self.current_opts().await?.0).await
    }

    /// The options of a new physical connection: with a fresh token when the
    /// sign-in uses one.
    async fn current_opts(&self) -> Result<(Opts, zeroize::Zeroizing<String>)> {
        if !self.profile.auth.is_token() {
            return Ok((self.opts.clone(), Default::default()));
        }
        // `self.profile` names the real server, which is what the token is for.
        let token = auth::secret(&self.profile, "").await?;
        let opts = OptsBuilder::from_opts(self.opts.clone()).pass(Some(token.to_string()));
        Ok((opts.into(), token))
    }

    /// The pool, replaced when its token is no longer the current one.
    async fn current_pool(&self) -> Result<Pool> {
        let (opts, token) = self.current_opts().await?;
        let mut pool = self.pool.lock().unwrap();
        if pool.0 != token {
            let old = std::mem::replace(&mut *pool, (token, pool_of(opts))).1;
            tokio::spawn(old.disconnect());
        }
        Ok(pool.1.clone())
    }

    /// Kill the running statement of connection `id` (from `Conn::id`).
    pub async fn kill_query(&self, id: u32) -> Result<()> {
        let mut c = self.conn().await?;
        c.query_drop(format!("KILL QUERY {id}")).await?;
        Ok(())
    }

    /// Check the server is reachable.
    pub async fn ping(&self) -> Result<Duration> {
        let mut c = self.conn().await?;
        let t = Instant::now();
        c.ping().await?;
        Ok(t.elapsed())
    }

    pub async fn disconnect(self) {
        let pool = self.pool.lock().unwrap().1.clone();
        let _ = pool.disconnect().await;
    }
}

/// Run setup statements on a fresh dedicated connection for a query tab.
pub async fn prepare_tab_conn(conn: &mut Conn, info: &ServerInfo, timeout_secs: u64) -> Result<()> {
    if timeout_secs > 0 {
        if let Some(stmt) = info.timeout_statement(timeout_secs) {
            conn.query_drop(stmt).await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_parsing() {
        assert_eq!(ServerInfo::parse_version("8.4.3"), (Flavor::MySql, 8, 4, 3));
        assert_eq!(ServerInfo::parse_version("11.4.4-MariaDB-ubu2404"), (Flavor::MariaDb, 11, 4, 4));
        assert_eq!(ServerInfo::parse_version("5.5.5-10.6.12-MariaDB-log"), (Flavor::MariaDb, 10, 6, 12));
        assert_eq!(ServerInfo::parse_version("8.0.36-0ubuntu0.22.04.1"), (Flavor::MySql, 8, 0, 36));
    }

    #[test]
    fn opts_have_no_password_in_debug_target() {
        let p = ConnectionProfile::default();
        assert!(!p.display_target().contains("secret"));
        let o = build_opts(&p, Some("secret"), true);
        assert_eq!(o.pass(), Some("secret"));
        assert!(o.ssl_opts().is_some());
        let o = build_opts(&p, None, false);
        assert!(o.ssl_opts().is_none());
    }

    #[test]
    fn session_statements_in_order() {
        let p = ConnectionProfile {
            read_only: true,
            sql_mode: Some("ANSI".into()),
            idle_timeout_secs: 60,
            init_sql: "SET time_zone = '+00:00'; SET @x = 1".into(),
            ..Default::default()
        };
        let want = [
            "SET NAMES utf8mb4",
            "SET SESSION sql_mode = 'ANSI'",
            "SET SESSION wait_timeout = 60",
            "SET SESSION TRANSACTION READ ONLY",
            "SET time_zone = '+00:00'",
            "SET @x = 1",
        ];
        assert_eq!(session_statements(&p), want);
        assert_eq!(build_opts(&p, None, false).setup().len(), want.len());
    }

    #[test]
    fn cleartext_needs_tls_or_a_tunnel() {
        let mut p = ConnectionProfile { cleartext_plugin: true, ..Default::default() };
        assert!(build_opts(&p, None, true).enable_cleartext_plugin());
        assert!(!build_opts(&p, None, false).enable_cleartext_plugin());
        p.ssh.enabled = true;
        assert!(build_opts(&p, None, false).enable_cleartext_plugin());
    }
}
