//! Connections to a server.
//!
//! A [`Session`] owns a small connection pool used for metadata and
//! background work, and hands out dedicated connections for query tabs so
//! that each tab has its own transaction and session variables.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use mysql_async::prelude::*;
use mysql_async::{Conn, Opts, OptsBuilder, Pool, PoolConstraints, PoolOpts, SslOpts};
use serde::{Deserialize, Serialize};

use crate::profile::{ConnectionProfile, SslMode};
use crate::sql::split_statements;
use crate::{Error, Result};

/// Which server family we are talking to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Flavor {
    MySql,
    MariaDb,
    Postgres,
    SqlServer,
    Sqlite,
}

impl Flavor {
    pub fn name(self) -> &'static str {
        match self {
            Flavor::MySql => "MySQL",
            Flavor::MariaDb => "MariaDB",
            Flavor::Postgres => "PostgreSQL",
            Flavor::SqlServer => "SQL Server",
            Flavor::Sqlite => "SQLite",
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
        let flavor = if version.to_ascii_lowercase().contains("mariadb") {
            Flavor::MariaDb
        } else {
            Flavor::MySql
        };
        // MariaDB 10.x used to report "5.5.5-10.x.y-MariaDB" over the wire.
        let v = version.strip_prefix("5.5.5-").unwrap_or(version);
        let nums: Vec<u16> = v
            .split(|c: char| !c.is_ascii_digit())
            .filter(|s| !s.is_empty())
            .take(3)
            .map(|s| s.parse().unwrap_or(0))
            .collect();
        (
            flavor,
            nums.first().copied().unwrap_or(0),
            nums.get(1).copied().unwrap_or(0),
            nums.get(2).copied().unwrap_or(0),
        )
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
            Flavor::MySql if self.at_least(5, 7, 8) => {
                Some(format!("SET SESSION max_execution_time = {}", secs * 1000))
            }
            Flavor::MariaDb if self.at_least(10, 1, 1) => {
                Some(format!("SET SESSION max_statement_time = {secs}"))
            }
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
    pool: Pool,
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
    match profile.ssl_mode {
        SslMode::Disabled => None,
        SslMode::Preferred => Some(
            SslOpts::default()
                .with_danger_accept_invalid_certs(true)
                .with_danger_skip_domain_validation(true),
        ),
        SslMode::VerifyCa => Some(
            SslOpts::default()
                .with_root_certs(ca())
                .with_danger_skip_domain_validation(true),
        ),
        SslMode::VerifyIdentity => Some(SslOpts::default().with_root_certs(ca())),
    }
}

/// Build driver options. `with_tls` = false forces plain TCP (used for the
/// fallback of [`SslMode::Preferred`]).
fn build_opts(profile: &ConnectionProfile, password: Option<&str>, with_tls: bool) -> Opts {
    let mut init: Vec<String> = vec!["SET NAMES utf8mb4".to_string()];
    if profile.read_only {
        init.push("SET SESSION TRANSACTION READ ONLY".to_string());
    }
    for stmt in split_statements(&profile.init_sql) {
        init.push(stmt.sql);
    }
    let db = profile.database.trim();
    let builder = OptsBuilder::default()
        .ip_or_hostname(profile.host.trim())
        .tcp_port(profile.port)
        .user(Some(profile.username.clone()))
        .pass(password.map(str::to_string))
        .db_name(if db.is_empty() { None } else { Some(db.to_string()) })
        .init(init)
        .tcp_keepalive(Some(Duration::from_secs(60)))
        .client_found_rows(true)
        .prefer_socket(false)
        .stmt_cache_size(32)
        .pool_opts(
            PoolOpts::default()
                .with_constraints(
                    PoolConstraints::new(0, profile.pool_max.max(1)).expect("valid constraints"),
                )
                .with_inactive_connection_ttl(Duration::from_secs(300))
                .with_ttl_check_interval(Duration::from_secs(60)),
        )
        .ssl_opts(if with_tls { ssl_opts(profile) } else { None });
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
            mysql_async::Error::Io(io) => Error::Connect {
                target,
                reason: io.to_string(),
            },
            other => Error::Connect {
                target,
                reason: other.to_string(),
            },
        }),
    }
}

/// Connect once, applying the TLS fallback for `Preferred` mode. Returns the
/// connection and the options that worked.
async fn connect_with_fallback(
    profile: &ConnectionProfile,
    password: Option<&str>,
) -> Result<(Conn, Opts, bool)> {
    let opts = build_opts(profile, password, true);
    let tls = opts.ssl_opts().is_some();
    match open_conn(profile, opts.clone()).await {
        Ok(c) => Ok((c, opts, tls)),
        Err(Error::Connect { reason, .. })
            if profile.ssl_mode == SslMode::Preferred
                && (reason.contains("does not have this capability")
                    || reason.to_ascii_lowercase().contains("ssl")
                    || reason.to_ascii_lowercase().contains("tls")) =>
        {
            tracing::info!(
                "server {} does not support TLS, falling back to plain TCP",
                profile.display_target()
            );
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
    Ok(ServerInfo {
        version,
        flavor,
        major,
        minor,
        patch,
        tls,
        current_user,
    })
}

impl Session {
    /// Test a profile without keeping the connection.
    pub async fn test(profile: &ConnectionProfile, password: Option<&str>) -> Result<TestReport> {
        profile.validate()?;
        let started = Instant::now();
        let (mut conn, _, tls) = connect_with_fallback(profile, password).await?;
        let connect_time = started.elapsed();
        let p = Instant::now();
        conn.ping().await?;
        let ping_time = p.elapsed();
        let info = read_server_info(&mut conn, tls).await?;
        let _ = conn.disconnect().await;
        Ok(TestReport {
            info,
            connect_time,
            ping_time,
        })
    }

    /// Open a session. The first connection is made eagerly so that errors
    /// (wrong password, unreachable host) surface immediately.
    pub async fn connect(profile: ConnectionProfile, password: Option<&str>) -> Result<Session> {
        profile.validate()?;
        let (mut conn, opts, tls) = connect_with_fallback(&profile, password).await?;
        let info = read_server_info(&mut conn, tls).await?;
        let _ = conn.disconnect().await;
        let pool = Pool::new(opts.clone());
        tracing::info!("connected to {} ({})", profile.display_target(), info.version);
        Ok(Session {
            profile,
            info,
            opts,
            pool,
        })
    }

    /// A pooled connection for short metadata / background operations.
    pub async fn conn(&self) -> Result<Conn> {
        let target = format!("{}:{}", self.profile.host, self.profile.port);
        match tokio::time::timeout(connect_timeout(&self.profile), self.pool.get_conn()).await {
            Err(_) => Err(Error::Timeout(target)),
            Ok(r) => r.map_err(Error::from),
        }
    }

    /// A new dedicated connection (not pooled) for a query tab or a long
    /// running job such as a backup.
    pub async fn dedicated(&self) -> Result<Conn> {
        open_conn(&self.profile, self.opts.clone()).await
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
        let _ = self.pool.disconnect().await;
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
        assert_eq!(
            ServerInfo::parse_version("11.4.4-MariaDB-ubu2404"),
            (Flavor::MariaDb, 11, 4, 4)
        );
        assert_eq!(
            ServerInfo::parse_version("5.5.5-10.6.12-MariaDB-log"),
            (Flavor::MariaDb, 10, 6, 12)
        );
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
    fn read_only_profiles_set_session_read_only() {
        let p = ConnectionProfile {
            read_only: true,
            init_sql: "SET time_zone = '+00:00'; SET @x = 1".into(),
            ..Default::default()
        };
        let o = build_opts(&p, None, false);
        assert!(o.init().iter().any(|s| s.contains("READ ONLY")));
        assert_eq!(o.init().len(), 4);
    }
}
