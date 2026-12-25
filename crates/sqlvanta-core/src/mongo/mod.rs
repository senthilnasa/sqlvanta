//! MongoDB. It is not a SQL database, so it has its own session type and is
//! used through the functions here, not through [`crate::engine::Connection`].

pub mod admin;
pub mod data;
pub mod files;
pub mod json;
pub mod shell;

use std::path::PathBuf;
use std::time::{Duration, Instant};

pub use mongodb::bson::{doc, Bson, Document};
use mongodb::options::{AuthMechanism, ClientOptions, Credential, ServerAddress, Tls, TlsOptions};
use mongodb::Client;

use crate::db::session::{Flavor, ServerInfo, TestReport};
use crate::profile::{ConnectionProfile, MongoMechanism, SslMode};
use crate::{Error, Result};

/// An open MongoDB client.
pub struct MongoSession {
    pub profile: ConnectionProfile,
    pub info: ServerInfo,
    pub(crate) client: Client,
}

impl std::fmt::Debug for MongoSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MongoSession").field("target", &self.profile.display_target()).finish_non_exhaustive()
    }
}

/// The driver's errors as short texts; they never carry the password.
pub(crate) fn err(e: mongodb::error::Error) -> Error {
    use mongodb::error::{ErrorKind, WriteFailure};
    let text = |code: i32, name: &str, message: &str| {
        let name = if name.is_empty() { String::new() } else { format!("{name}, ") };
        Error::Invalid(format!("{message} ({name}code {code})"))
    };
    match *e.kind {
        ErrorKind::Command(ref c) => text(c.code, &c.code_name, &c.message),
        ErrorKind::Write(WriteFailure::WriteError(ref w)) => text(w.code, w.code_name.as_deref().unwrap_or(""), &w.message),
        ErrorKind::Write(WriteFailure::WriteConcernError(ref w)) => text(w.code, &w.code_name, &w.message),
        ErrorKind::Authentication { ref message, .. } => Error::Invalid(format!("Authentication failed: {message}")),
        ErrorKind::ServerSelection { ref message, .. } => Error::ConnectionLost(shorten(message)),
        ErrorKind::Io(ref io) => Error::ConnectionLost(io.to_string()),
        ref other => Error::Driver(shorten(&other.to_string())),
    }
}

/// Server selection errors carry a dump of the whole topology; keep the
/// reason the servers gave.
fn shorten(message: &str) -> String {
    let reason = message.split("Error: ").nth(1).map(|r| r.split(", labels").next().unwrap_or(r));
    match reason {
        Some(r) if r.len() < message.len() => format!("no server answered: {}", r.trim_end_matches([' ', '}', ']', ','])),
        _ => message.chars().take(300).collect(),
    }
}

/// The hosts of the profile; `port` applies to a single host without one.
fn addresses(profile: &ConnectionProfile) -> Result<Vec<ServerAddress>> {
    let host = profile.host.trim();
    if !host.contains(',') {
        return Ok(vec![ServerAddress::Tcp { host: host.to_string(), port: Some(profile.port) }]);
    }
    host.split(',').map(str::trim).filter(|h| !h.is_empty()).map(|h| ServerAddress::parse(h).map_err(err)).collect()
}

async fn options(profile: &ConnectionProfile, password: &str) -> Result<ClientOptions> {
    let m = &profile.mongo;
    let mut o = if m.srv {
        // Looks up the SRV and TXT records; the URL holds no secrets.
        ClientOptions::parse(format!("mongodb+srv://{}/", profile.host.trim())).await.map_err(err)?
    } else {
        let mut o = ClientOptions::default();
        o.hosts = addresses(profile)?;
        o
    };
    let timeout = Duration::from_secs(profile.connect_timeout_secs.max(1));
    o.connect_timeout = Some(timeout);
    o.server_selection_timeout = Some(timeout);
    o.app_name = Some("SQLvanta".into());
    o.max_pool_size = Some(profile.pool_max.clamp(2, 32) as u32);
    if !m.replica_set.trim().is_empty() {
        o.repl_set_name = Some(m.replica_set.trim().to_string());
    }
    // Through a tunnel the other members cannot be reached.
    if m.direct || profile.via_tunnel.is_some() {
        o.direct_connection = Some(true);
    }
    let user = profile.username.trim();
    let auth_source = match m.auth_source.trim() {
        "" => None,
        s => Some(s.to_string()),
    };
    if m.mechanism == MongoMechanism::X509 {
        let mut c = Credential::default();
        c.mechanism = Some(AuthMechanism::MongoDbX509);
        c.username = (!user.is_empty()).then(|| user.to_string());
        c.source = Some("$external".into());
        o.credential = Some(c);
    } else if !user.is_empty() {
        let mut c = Credential::default();
        c.username = Some(user.to_string());
        c.password = Some(password.to_string());
        // As in a connection string: authSource, else the named database.
        c.source = auth_source.or_else(|| Some(profile.database.trim().to_string()).filter(|d| !d.is_empty()));
        c.mechanism = match m.mechanism {
            MongoMechanism::ScramSha1 => Some(AuthMechanism::ScramSha1),
            MongoMechanism::ScramSha256 => Some(AuthMechanism::ScramSha256),
            _ => None,
        };
        o.credential = Some(c);
    }
    o.tls = match profile.ssl_mode {
        SslMode::Disabled => Some(Tls::Disabled),
        mode => {
            let mut t = TlsOptions::default();
            if mode == SslMode::Preferred {
                t.allow_invalid_certificates = Some(true);
            }
            let ca = profile.ssl_ca_path.trim();
            if !ca.is_empty() && mode != SslMode::Preferred {
                t.ca_file_path = Some(PathBuf::from(ca));
            }
            let cert = profile.ssl_cert_path.trim();
            if !cert.is_empty() {
                t.cert_key_file_path = Some(PathBuf::from(cert));
            }
            Some(Tls::Enabled(t))
        }
    };
    Ok(o)
}

async fn open(profile: &ConnectionProfile, password: &str) -> Result<(Client, ServerInfo)> {
    profile.validate()?;
    let client = Client::with_options(options(profile, password).await?).map_err(err)?;
    let admin = client.database("admin");
    let target = profile.display_target();
    let connect_error = |e: mongodb::error::Error| match err(e) {
        Error::ConnectionLost(reason) => Error::Connect { target: target.clone(), reason },
        other => Error::Connect { target: target.clone(), reason: other.to_string() },
    };
    admin.run_command(doc! { "ping": 1 }).await.map_err(connect_error)?;
    let build = admin.run_command(doc! { "buildInfo": 1 }).await.map_err(err)?;
    let version = build.get_str("version").unwrap_or("").to_string();
    let (_, major, minor, patch) = ServerInfo::parse_version(&version);
    // Fails without sign-in rights on some servers; the name is only shown.
    let status = admin.run_command(doc! { "connectionStatus": 1 }).await.unwrap_or_default();
    let current_user = status
        .get_document("authInfo")
        .ok()
        .and_then(|a| a.get_array("authenticatedUsers").ok())
        .and_then(|u| u.first())
        .and_then(Bson::as_document)
        .map(|u| format!("{}@{}", u.get_str("user").unwrap_or(""), u.get_str("db").unwrap_or("")))
        .unwrap_or_default();
    let tls = profile.ssl_mode != SslMode::Disabled;
    Ok((client, ServerInfo { version, flavor: Flavor::MongoDb, major, minor, patch, tls, current_user }))
}

impl MongoSession {
    pub async fn connect(profile: ConnectionProfile, password: Option<&str>) -> Result<Self> {
        crate::init_tls();
        let (client, info) = open(&profile, password.unwrap_or("")).await?;
        tracing::info!("connected to {} (MongoDB {})", profile.display_target(), info.version);
        Ok(Self { profile, info, client })
    }

    pub async fn test(profile: &ConnectionProfile, password: Option<&str>) -> Result<TestReport> {
        crate::init_tls();
        let started = Instant::now();
        let (client, info) = open(profile, password.unwrap_or("")).await?;
        let connect_time = started.elapsed();
        let p = Instant::now();
        client.database("admin").run_command(doc! { "ping": 1 }).await.map_err(err)?;
        let ping_time = p.elapsed();
        client.shutdown().await;
        Ok(TestReport { info, connect_time, ping_time })
    }

    pub async fn disconnect(self) {
        self.client.shutdown().await;
    }

    pub fn read_only(&self) -> bool {
        self.profile.read_only
    }

    /// Every operation that changes something starts here.
    pub(crate) fn writable(&self) -> Result<()> {
        if self.profile.read_only {
            return Err(Error::invalid("This connection is read-only"));
        }
        Ok(())
    }

    /// Run a command and give back the reply.
    pub(crate) async fn command(&self, db: &str, command: Document) -> Result<Document> {
        let reply = self.client.database(db).run_command(command).await.map_err(err)?;
        if let Ok(errors) = reply.get_array("writeErrors") {
            if let Some(first) = errors.first().and_then(Bson::as_document) {
                let message = first.get_str("errmsg").unwrap_or("write failed");
                return Err(Error::invalid(message.to_string()));
            }
        }
        Ok(reply)
    }

    /// Run a command that returns a cursor, keeping at most `limit` documents
    /// (0 = all). The flag says whether there were more.
    pub(crate) async fn cursor(&self, db: &str, command: Document, limit: usize) -> Result<(Vec<Document>, bool)> {
        use futures_util::TryStreamExt;
        let mut cursor = self.client.database(db).run_cursor_command(command).await.map_err(err)?;
        let mut out = Vec::new();
        while let Some(d) = cursor.try_next().await.map_err(err)? {
            if limit > 0 && out.len() >= limit {
                return Ok((out, true));
            }
            out.push(d);
        }
        Ok((out, false))
    }
}
