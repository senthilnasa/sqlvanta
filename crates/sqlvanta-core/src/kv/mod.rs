//! Redis and Valkey. A key-value store, so it has its own session type and is
//! used through the functions here, not through [`crate::engine::Connection`].
//! Keys and values are bytes throughout.

pub mod admin;
pub mod commands;
pub mod keys;
pub mod transfer;

use std::collections::HashMap;
use std::time::{Duration, Instant};

use redis::aio::MultiplexedConnection;
use redis::{AsyncConnectionConfig, Client, ConnectionAddr, IntoConnectionInfo, RedisConnectionInfo, TlsCertificates};
use tokio::sync::Mutex;

use crate::db::session::{Flavor, ServerInfo, TestReport};
use crate::profile::{ConnectionProfile, SslMode};
use crate::{Error, Result};

/// How long a command may take.
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(60);

/// An open Redis session.
pub struct RedisSession {
    pub profile: ConnectionProfile,
    /// Where to connect: the local end of a tunnel if there is one, while
    /// `profile` names the server itself.
    route: Box<ConnectionProfile>,
    pub info: ServerInfo,
    /// The server is one node of a cluster: only its own keys are shown.
    pub cluster: bool,
    password: zeroize::Zeroizing<String>,
    /// One connection per database, as `SELECT` changes a whole connection.
    conns: Mutex<HashMap<u32, MultiplexedConnection>>,
}

impl std::fmt::Debug for RedisSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RedisSession").field("target", &self.profile.display_target()).finish_non_exhaustive()
    }
}

pub(crate) fn err(e: redis::RedisError) -> Error {
    if e.is_timeout() {
        Error::Timeout("the Redis server".into())
    } else if e.is_connection_dropped() || e.is_io_error() {
        Error::ConnectionLost(e.to_string())
    } else {
        // "NOPERM this user has no permissions…" and the like.
        Error::Invalid(match (e.code(), e.detail()) {
            (Some(code), Some(detail)) => format!("{code} {detail}"),
            _ => e.to_string(),
        })
    }
}

fn client(profile: &ConnectionProfile, password: &str, db: u32) -> Result<Client> {
    let host = profile.host.trim().to_string();
    let addr = match profile.ssl_mode {
        SslMode::Disabled => ConnectionAddr::Tcp(host, profile.port),
        mode => ConnectionAddr::TcpTls { host, port: profile.port, insecure: !mode.verifies(), tls_params: None },
    };
    let mut settings = RedisConnectionInfo::default().set_db(db.into());
    if !profile.username.trim().is_empty() {
        settings = settings.set_username(profile.username.trim());
    }
    if !password.is_empty() {
        settings = settings.set_password(password);
    }
    let info = addr.into_connection_info().map_err(err)?.set_redis_settings(settings);
    let read = |path: &str| std::fs::read(path).map_err(|e| Error::invalid(format!("Cannot read {path}: {e}")));
    let ca = profile.ssl_ca_path.trim();
    let cert = profile.ssl_cert_path.trim();
    let custom = profile.ssl_mode.verifies() && !ca.is_empty();
    if profile.ssl_mode != SslMode::Disabled && (custom || !cert.is_empty()) {
        let client_tls = match cert.is_empty() {
            true => None,
            false => Some(redis::ClientTlsConfig { client_cert: read(cert)?, client_key: read(profile.ssl_key_path.trim())? }),
        };
        let root_cert = custom.then(|| read(ca)).transpose()?;
        let mut built = Client::build_with_tls(info, TlsCertificates { client_tls, root_cert }).map_err(err)?;
        if !profile.ssl_mode.verifies() {
            // Keep the certificate unchecked when only a client one is given.
            let mut info = built.get_connection_info().clone();
            let mut addr = info.addr().clone();
            if let ConnectionAddr::TcpTls { insecure, .. } = &mut addr {
                *insecure = true;
            }
            info = info.set_addr(addr);
            built = Client::open(info).map_err(err)?;
        }
        return Ok(built);
    }
    Client::open(info).map_err(err)
}

async fn open(profile: &ConnectionProfile, password: &str, db: u32) -> Result<MultiplexedConnection> {
    crate::init_tls();
    let config = AsyncConnectionConfig::new()
        .set_connection_timeout(Some(Duration::from_secs(profile.connect_timeout_secs.max(1))))
        .set_response_timeout(Some(RESPONSE_TIMEOUT));
    let target = profile.display_target();
    client(profile, password, db)?.get_multiplexed_async_connection_with_config(&config).await.map_err(|e| {
        let reason = match err(e) {
            Error::Timeout(_) => return Error::Timeout(target.clone()),
            other => other.to_string(),
        };
        Error::Connect { target: target.clone(), reason }
    })
}

/// The `name:value` lines of `INFO`.
pub(crate) fn info_field<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    text.lines().find_map(|l| l.strip_prefix(name)?.strip_prefix(':')).map(str::trim)
}

async fn hello(conn: &mut MultiplexedConnection, profile: &ConnectionProfile) -> Result<(ServerInfo, bool)> {
    redis::cmd("PING")
        .query_async::<String>(conn)
        .await
        .map_err(|e| Error::Connect { target: profile.display_target(), reason: err(e).to_string() })?;
    // Restricted users may not run INFO or ACL WHOAMI.
    let info: Vec<u8> = redis::cmd("INFO").query_async(conn).await.unwrap_or_default();
    let info = String::from_utf8_lossy(&info);
    let valkey = info_field(&info, "valkey_version");
    let version = valkey.or_else(|| info_field(&info, "redis_version")).unwrap_or("").to_string();
    let (_, major, minor, patch) = ServerInfo::parse_version(&version);
    let current_user: String = redis::cmd("ACL").arg("WHOAMI").query_async(conn).await.unwrap_or_default();
    let flavor = if valkey.is_some() { Flavor::Valkey } else { Flavor::Redis };
    let cluster = info_field(&info, "cluster_enabled") == Some("1");
    let tls = profile.ssl_mode != SslMode::Disabled;
    Ok((ServerInfo { version, flavor, major, minor, patch, tls, current_user }, cluster))
}

fn database_of(profile: &ConnectionProfile) -> u32 {
    profile.database.trim().parse().unwrap_or(0)
}

impl RedisSession {
    pub async fn connect(profile: ConnectionProfile, password: Option<&str>) -> Result<Self> {
        profile.validate()?;
        let password = zeroize::Zeroizing::new(password.unwrap_or("").to_string());
        let db = database_of(&profile);
        let mut conn = open(&profile, &password, db).await?;
        let (info, cluster) = hello(&mut conn, &profile).await?;
        tracing::info!("connected to {} ({} {})", profile.display_target(), info.flavor.name(), info.version);
        let conns = Mutex::new(HashMap::from([(db, conn)]));
        Ok(Self { route: Box::new(profile.clone()), profile, info, cluster, password, conns })
    }

    pub async fn test(profile: &ConnectionProfile, password: Option<&str>) -> Result<TestReport> {
        profile.validate()?;
        let started = Instant::now();
        let mut conn = open(profile, password.unwrap_or(""), database_of(profile)).await?;
        let (info, _) = hello(&mut conn, profile).await?;
        let connect_time = started.elapsed();
        let p = Instant::now();
        redis::cmd("PING").query_async::<String>(&mut conn).await.map_err(err)?;
        Ok(TestReport { info, connect_time, ping_time: p.elapsed() })
    }

    /// The database the profile starts in.
    pub fn home(&self) -> u32 {
        database_of(&self.profile)
    }

    /// The shared connection of a database.
    pub(crate) async fn conn(&self, db: u32) -> Result<MultiplexedConnection> {
        let mut conns = self.conns.lock().await;
        if let Some(c) = conns.get(&db) {
            return Ok(c.clone());
        }
        let c = open(&self.route, &self.password, db).await?;
        conns.insert(db, c.clone());
        Ok(c)
    }

    /// A connection of its own, for the console.
    pub async fn dedicated(&self, db: u32) -> Result<MultiplexedConnection> {
        open(&self.route, &self.password, db).await
    }

    pub(crate) fn subscriber(&self) -> Result<Client> {
        client(&self.route, &self.password, 0)
    }

    /// Forget a broken connection, so that the next call opens a new one.
    pub async fn reset(&self) {
        self.conns.lock().await.clear();
    }

    pub fn read_only(&self) -> bool {
        self.profile.read_only
    }

    pub(crate) fn writable(&self) -> Result<()> {
        if self.profile.read_only {
            return Err(Error::invalid("This connection is read-only"));
        }
        Ok(())
    }

    /// Run one command on the shared connection of `db`.
    pub(crate) async fn query<T: redis::FromRedisValue>(&self, db: u32, cmd: &redis::Cmd) -> Result<T> {
        let mut c = self.conn(db).await?;
        match cmd.query_async(&mut c).await {
            Ok(v) => Ok(v),
            Err(e) => {
                let e = err(e);
                if e.is_connection_lost() {
                    self.reset().await;
                }
                Err(e)
            }
        }
    }

    pub(crate) async fn pipeline<T: redis::FromRedisValue>(&self, db: u32, pipe: &redis::Pipeline) -> Result<T> {
        let mut c = self.conn(db).await?;
        pipe.query_async(&mut c).await.map_err(err)
    }
}
