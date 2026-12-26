//! SSH tunnelling (local port forwarding) for database connections.
//!
//! # Usage
//!
//! ```no_run
//! # async fn demo(profile: sqlvanta_core::profile::ConnectionProfile) -> sqlvanta_core::Result<()> {
//! use sqlvanta_core::tunnel::apply_tunnel;
//! // `ssh_secret` is the SSH password, or the key passphrase when
//! // `profile.ssh.key_path` is set (vault key `<profile-id>:ssh`).
//! let (effective, tunnel) = apply_tunnel(&profile, Some("ssh-secret")).await?;
//! // Connect using `effective` (host = 127.0.0.1, port = tunnel's local port)
//! // and keep `tunnel` alive for as long as the database session is in use.
//! drop(tunnel); // closes the listener and the SSH session
//! # Ok(()) }
//! ```
//!
//! [`Tunnel::open`] connects to the SSH server, authenticates (private key if
//! a key path is configured, password otherwise), binds `127.0.0.1:0` and
//! forwards every accepted local connection through a `direct-tcpip` channel to
//! the remote host and port, as seen from the SSH server.
//!
//! With jump hosts ([`SshConfig::jumps`]) the SSH connection to each next
//! server runs through the one before, like OpenSSH's `ProxyJump`: every
//! server is signed in to from this computer and has its host key checked
//! here. Nothing is run on any of them, so the SSH agent is never forwarded.
//!
//! # Host keys
//!
//! The first time a `host:port` is seen, the person is asked to confirm its
//! SHA-256 fingerprint (see [`set_host_key_asker`]); without an answer the
//! connection is refused. A confirmed key is stored in `known_hosts.json` in
//! the data directory. Later connections must present the same key, otherwise
//! [`Error::Invalid`] is returned. Remove the entry (see [`forget_host`]) to
//! accept a new key.
//!
//! # TLS caveat
//!
//! The rewritten profile points at `127.0.0.1`, so database TLS settings that
//! verify the host name (`VerifyIdentity`) will compare the certificate with
//! `127.0.0.1` rather than the real server name and will usually fail. Use
//! `VerifyCa` or lower with tunnels (the SSH channel is already encrypted).

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use russh::client::{self, AuthResult, Handler};
use russh::keys::agent::client::{AgentClient, AgentStream};
use russh::keys::{HashAlg, PrivateKeyWithHashAlg, PublicKeyOrCertificate};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::config;
use crate::profile::{ConnectionProfile, SshConfig};
use crate::store::{restrict_permissions, write_atomic};
use crate::{Error, Result};

const KNOWN_HOSTS_FILE: &str = "known_hosts.json";

// ---------------------------------------------------------------------------
// Known hosts (trust on first use)
// ---------------------------------------------------------------------------

/// A server key that is not trusted yet, as shown to the person.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownHostKey {
    pub host: String,
    pub port: u16,
    /// Such as `ssh-ed25519`.
    pub key_type: String,
    /// `SHA256:...`
    pub fingerprint: String,
}

/// Asks whether to trust a new server key. It may block until answered.
pub type HostKeyAsker = Arc<dyn Fn(&UnknownHostKey) -> bool + Send + Sync>;

static ASKER: RwLock<Option<HostKeyAsker>> = RwLock::new(None);

/// How this program asks about new host keys. Without it they are refused.
pub fn set_host_key_asker(ask: impl Fn(&UnknownHostKey) -> bool + Send + Sync + 'static) {
    *ASKER.write().unwrap() = Some(Arc::new(ask));
}

/// Held while `known_hosts.json` is read and rewritten.
static FILE_LOCK: Mutex<()> = Mutex::new(());

/// One question at a time, so that a key just confirmed is not asked again.
static ASKING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Result of checking a host key against the store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostKeyStatus {
    /// The host is not in the store.
    Unknown,
    /// First time this host was seen; the fingerprint was recorded.
    NewlyTrusted,
    /// The stored fingerprint matches.
    Known,
    /// The stored fingerprint differs. Holds the stored fingerprint.
    Changed(String),
}

/// File-backed `host:port -> fingerprint` map.
#[derive(Clone)]
pub struct KnownHosts {
    path: PathBuf,
    /// Replaces the program's asker.
    ask: Option<HostKeyAsker>,
}

impl std::fmt::Debug for KnownHosts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KnownHosts").field("path", &self.path).finish_non_exhaustive()
    }
}

impl KnownHosts {
    pub fn at(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into(), ask: None }
    }

    /// The store in the application data directory.
    pub fn default_store() -> Result<Self> {
        Ok(Self::at(config::data_dir()?.join(KNOWN_HOSTS_FILE)))
    }

    /// Ask `ask` about new keys instead of the program's asker.
    pub fn asking(mut self, ask: impl Fn(&UnknownHostKey) -> bool + Send + Sync + 'static) -> Self {
        self.ask = Some(Arc::new(ask));
        self
    }

    /// A missing file is empty. A damaged one is an error, so that the pinned
    /// keys are neither ignored nor overwritten.
    fn load(&self) -> Result<BTreeMap<String, String>> {
        let broken = |why: String| {
            Error::Invalid(format!("Cannot read the trusted SSH keys in {} ({why}). Fix or delete that file", self.path.display()))
        };
        match std::fs::read(&self.path) {
            Ok(data) => serde_json::from_slice(&data).map_err(|e| broken(e.to_string())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
            Err(e) => Err(broken(e.to_string())),
        }
    }

    fn save(&self, map: &BTreeMap<String, String>) -> Result<()> {
        write_atomic(&self.path, &serde_json::to_vec_pretty(map)?)?;
        restrict_permissions(&self.path);
        Ok(())
    }

    pub fn get(&self, host: &str, port: u16) -> Option<String> {
        self.load().ok()?.get(&host_id(host, port)).cloned()
    }

    /// Check `fingerprint` for `host:port` without recording anything.
    pub fn check(&self, host: &str, port: u16, fingerprint: &str) -> Result<HostKeyStatus> {
        Ok(match self.load()?.get(&host_id(host, port)) {
            Some(f) if f == fingerprint => HostKeyStatus::Known,
            Some(f) => HostKeyStatus::Changed(f.clone()),
            None => HostKeyStatus::Unknown,
        })
    }

    /// Check `fingerprint` for `host:port`, recording it on first use.
    pub fn check_or_add(&self, host: &str, port: u16, fingerprint: &str) -> Result<HostKeyStatus> {
        let _lock = FILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        match self.check(host, port, fingerprint)? {
            HostKeyStatus::Unknown => {
                let mut map = self.load()?;
                map.insert(host_id(host, port), fingerprint.to_string());
                self.save(&map)?;
                Ok(HostKeyStatus::NewlyTrusted)
            }
            known => Ok(known),
        }
    }

    /// Remove a stored key; returns whether an entry existed.
    pub fn forget(&self, host: &str, port: u16) -> Result<bool> {
        let _lock = FILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut map = self.load()?;
        let removed = map.remove(&host_id(host, port)).is_some();
        if removed {
            self.save(&map)?;
        }
        Ok(removed)
    }

    /// Ask about a new key and record it when it is confirmed.
    async fn confirm(&self, key: UnknownHostKey) -> Result<()> {
        let _asking = ASKING.lock().await;
        if self.check(&key.host, key.port, &key.fingerprint)? == HostKeyStatus::Known {
            return Ok(());
        }
        let Some(ask) = self.ask.clone().or_else(|| ASKER.read().unwrap().clone()) else {
            return Err(Error::Invalid(format!(
                "The SSH server {}:{} is not trusted yet ({} key {}). Connect to it once in the app and confirm \
                 the key, or run sqlvanta-cli with --accept-new-host-key",
                key.host, key.port, key.key_type, key.fingerprint
            )));
        };
        let question = key.clone();
        if !tokio::task::spawn_blocking(move || ask(&question)).await.unwrap_or(false) {
            return Err(Error::Invalid(format!("The key of the SSH server {}:{} was not confirmed", key.host, key.port)));
        }
        match self.check_or_add(&key.host, key.port, &key.fingerprint)? {
            HostKeyStatus::Changed(old) => Err(changed_key(&key.host, key.port, &old, &key.fingerprint)),
            _ => {
                tracing::info!("trusting new SSH host key for {}:{} ({})", key.host, key.port, key.fingerprint);
                Ok(())
            }
        }
    }
}

fn changed_key(host: &str, port: u16, old: &str, now: &str) -> Error {
    Error::Invalid(format!(
        "SSH host key for {host}:{port} changed (was {old}, now {now}). \
         This could be a man-in-the-middle attack; if the server was \
         reinstalled, remove its entry from {KNOWN_HOSTS_FILE} and retry"
    ))
}

fn host_id(host: &str, port: u16) -> String {
    format!("{}:{}", host.trim().to_ascii_lowercase(), port)
}

/// Forget the trusted key of an SSH server (use after a legitimate key change).
pub fn forget_host(host: &str, port: u16) -> Result<bool> {
    KnownHosts::default_store()?.forget(host, port)
}

/// SHA-256 fingerprint (`SHA256:...`) of a server key, for display in the UI.
pub fn fingerprint(key: &PublicKeyOrCertificate) -> String {
    match key {
        PublicKeyOrCertificate::PublicKey { key, .. } => key.fingerprint(HashAlg::Sha256).to_string(),
        PublicKeyOrCertificate::Certificate(c) => c.public_key().fingerprint(HashAlg::Sha256).to_string(),
    }
}

// ---------------------------------------------------------------------------
// SSH client handler
// ---------------------------------------------------------------------------

/// Why a server key was not accepted.
enum Refused {
    /// To be confirmed, after which the sign-in is tried again.
    Unknown(UnknownHostKey),
    Failed(Error),
}

impl From<Error> for Refused {
    fn from(e: Error) -> Self {
        Self::Failed(e)
    }
}

struct ClientHandler {
    host: String,
    port: u16,
    store: KnownHosts,
    /// Filled when the host key check fails, to give a precise error.
    problem: Arc<Mutex<Option<Refused>>>,
}

impl Handler for ClientHandler {
    type Error = russh::Error;

    async fn check_server_key(&mut self, key: &PublicKeyOrCertificate) -> std::result::Result<bool, Self::Error> {
        let fp = fingerprint(key);
        let refused = match self.store.check(&self.host, self.port, &fp) {
            Ok(HostKeyStatus::Known) => return Ok(true),
            Ok(HostKeyStatus::Changed(old)) => Refused::Failed(changed_key(&self.host, self.port, &old, &fp)),
            Ok(_) => {
                Refused::Unknown(UnknownHostKey { host: self.host.clone(), port: self.port, key_type: key_type(key), fingerprint: fp })
            }
            Err(e) => Refused::Failed(e),
        };
        *self.problem.lock().unwrap() = Some(refused);
        Ok(false)
    }
}

fn key_type(key: &PublicKeyOrCertificate) -> String {
    match key {
        PublicKeyOrCertificate::PublicKey { key, .. } => key.algorithm().as_str().to_string(),
        PublicKeyOrCertificate::Certificate(c) => c.public_key().algorithm().as_str().to_string(),
    }
}

// ---------------------------------------------------------------------------
// Tunnel
// ---------------------------------------------------------------------------

/// A running local port forward. Dropping it closes everything.
pub struct Tunnel {
    local_addr: SocketAddr,
    shutdown: watch::Sender<bool>,
    _task: JoinHandle<()>,
    /// Why the last forwarded connection failed, when that is known.
    problem: Arc<Mutex<Option<String>>>,
}

impl std::fmt::Debug for Tunnel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tunnel").field("local_addr", &self.local_addr).finish()
    }
}

/// One server of the chain.
struct Hop<'a> {
    host: &'a str,
    port: u16,
    username: &'a str,
    key_path: &'a str,
    use_agent: bool,
    secret: Option<&'a str>,
    /// `SSH server` or `SSH jump host 2`, for messages.
    what: String,
}

impl Hop<'_> {
    fn target(&self) -> String {
        format!("{} {}:{}", self.what, self.host, self.port)
    }

    fn err(&self, reason: impl Into<String>) -> Error {
        Error::Connect { target: self.target(), reason: reason.into() }
    }
}

/// The jump hosts, then the server.
fn hops<'a>(cfg: &'a SshConfig, secret: Option<&'a str>) -> Vec<Hop<'a>> {
    let jumps = cfg.jumps.iter().enumerate().map(|(i, j)| Hop {
        host: j.host.trim(),
        port: j.port,
        username: &j.username,
        key_path: &j.key_path,
        use_agent: j.use_agent,
        secret: Some(j.secret.expose()),
        what: format!("SSH jump host {}", i + 1),
    });
    let server = Hop {
        host: cfg.host.trim(),
        port: cfg.port,
        username: &cfg.username,
        key_path: &cfg.key_path,
        use_agent: cfg.use_agent,
        secret,
        what: "SSH server".into(),
    };
    jumps.chain([server]).collect()
}

impl Tunnel {
    /// Open a tunnel to `remote_host:remote_port` (resolved by the SSH server).
    ///
    /// `secret` is the SSH password, or the key passphrase when
    /// `cfg.key_path` is set.
    pub async fn open(cfg: &SshConfig, secret: Option<&str>, remote_host: &str, remote_port: u16, timeout: Duration) -> Result<Tunnel> {
        Self::open_with(cfg, secret, remote_host, remote_port, timeout, KnownHosts::default_store()?).await
    }

    /// A forward run by someone else, stopped through `shutdown`.
    pub(crate) fn from_parts(
        local_addr: SocketAddr,
        shutdown: watch::Sender<bool>,
        task: JoinHandle<()>,
        problem: Arc<Mutex<Option<String>>>,
    ) -> Tunnel {
        Tunnel { local_addr, shutdown, _task: task, problem }
    }

    /// Why the last forwarded connection failed (the HTTP tunnel only).
    pub fn problem(&self) -> Option<String> {
        self.problem.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Like [`Tunnel::open`] with an explicit known-hosts store.
    pub async fn open_with(
        cfg: &SshConfig,
        secret: Option<&str>,
        remote_host: &str,
        remote_port: u16,
        timeout: Duration,
        store: KnownHosts,
    ) -> Result<Tunnel> {
        if cfg.host.trim().is_empty() {
            return Err(Error::invalid("SSH host is required"));
        }
        if cfg.username.trim().is_empty() {
            return Err(Error::invalid("SSH username is required"));
        }
        if cfg.jumps.iter().any(|j| j.host.trim().is_empty() || j.username.trim().is_empty()) {
            return Err(Error::invalid("Every SSH jump host needs a host and a user name"));
        }
        let mut chain: Vec<client::Handle<ClientHandler>> = Vec::new();
        for hop in hops(cfg, secret) {
            // The first hop is a TCP connection, each next one a channel of
            // the hop before. The time the person takes to confirm a new key
            // does not count against the timeout.
            let handle = loop {
                let login = ssh_login(&hop, chain.last(), store.clone());
                match tokio::time::timeout(timeout, login).await {
                    Ok(Ok(handle)) => break handle,
                    Ok(Err(Refused::Unknown(key))) => store.confirm(key).await?,
                    Ok(Err(Refused::Failed(e))) => return Err(e),
                    Err(_) => return Err(Error::Timeout(hop.target())),
                }
            };
            chain.push(handle);
        }
        let handle = Arc::new(chain.pop().expect("the server is always a hop"));

        let server = hops(cfg, None).pop().expect("the server is always a hop");
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.map_err(|e| server.err(format!("cannot open a local port: {e}")))?;
        let local_addr = listener.local_addr()?;
        let (shutdown, mut stop) = watch::channel(false);
        let remote_host = remote_host.to_string();

        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = stop.changed() => break,
                    accepted = listener.accept() => {
                        let Ok((mut sock, peer)) = accepted else { continue };
                        let handle = handle.clone();
                        let host = remote_host.clone();
                        let mut stop = stop.clone();
                        tokio::spawn(async move {
                            let chan = handle
                                .channel_open_direct_tcpip(
                                    host.clone(),
                                    remote_port as u32,
                                    peer.ip().to_string(),
                                    peer.port() as u32,
                                )
                                .await;
                            let chan = match chan {
                                Ok(c) => c,
                                Err(e) => {
                                    tracing::warn!("SSH tunnel cannot reach {host}:{remote_port}: {e}");
                                    return;
                                }
                            };
                            let mut stream = chan.into_stream();
                            tokio::select! {
                                _ = stop.changed() => {}
                                _ = tokio::io::copy_bidirectional(&mut sock, &mut stream) => {}
                            }
                        });
                    }
                }
            }
            let _ = handle.disconnect(russh::Disconnect::ByApplication, "tunnel closed", "en").await;
            // The outer hops carry the inner ones: closed last.
            while let Some(jump) = chain.pop() {
                let _ = jump.disconnect(russh::Disconnect::ByApplication, "tunnel closed", "en").await;
            }
        });

        Ok(Tunnel { local_addr, shutdown, _task: task, problem: Arc::default() })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn local_port(&self) -> u16 {
        self.local_addr.port()
    }

    /// Stop forwarding and close the SSH session.
    pub fn close(self) {}
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        // The forwarding task notices the signal (or the dropped sender),
        // disconnects the SSH session and exits on its own.
        let _ = self.shutdown.send(true);
    }
}

async fn ssh_login(
    hop: &Hop<'_>,
    via: Option<&client::Handle<ClientHandler>>,
    store: KnownHosts,
) -> std::result::Result<client::Handle<ClientHandler>, Refused> {
    let config = Arc::new(client::Config { keepalive_interval: Some(Duration::from_secs(30)), keepalive_max: 3, ..Default::default() });
    let problem = Arc::new(Mutex::new(None));
    let handler = ClientHandler { host: hop.host.to_string(), port: hop.port, store, problem: problem.clone() };
    let connected = match via {
        None => client::connect(config, (hop.host, hop.port), handler).await,
        Some(previous) => {
            let channel = previous
                .channel_open_direct_tcpip(hop.host.to_string(), hop.port as u32, "127.0.0.1".to_string(), 0)
                .await
                .map_err(|e| hop.err(format!("the previous hop cannot reach it ({e})")))?;
            client::connect_stream(config, channel.into_stream(), handler).await
        }
    };
    let mut handle = match connected {
        Ok(h) => h,
        Err(e) => {
            if let Some(p) = problem.lock().unwrap().take() {
                return Err(p);
            }
            return Err(hop.err(describe_connect_error(&e)).into());
        }
    };

    if hop.use_agent {
        agent_login(&mut handle, hop).await?;
        return Ok(handle);
    }
    let key_path = hop.key_path.trim();
    let auth = if key_path.is_empty() {
        handle.authenticate_password(hop.username.to_string(), hop.secret.unwrap_or_default()).await
    } else {
        let key = russh::keys::load_secret_key(Path::new(key_path), hop.secret.filter(|s| !s.is_empty()))
            .map_err(|e| hop.err(format!("cannot load private key {key_path}: {e}")))?;
        let hash = handle.best_supported_rsa_hash().await.ok().flatten().flatten();
        handle.authenticate_publickey(hop.username.to_string(), PrivateKeyWithHashAlg::new(Arc::new(key), hash)).await
    };
    match auth {
        Ok(AuthResult::Success) => Ok(handle),
        Ok(AuthResult::Failure { .. }) => Err(hop
            .err(format!(
                "authentication failed for user '{}' ({})",
                hop.username,
                if key_path.is_empty() { "password" } else { "private key" }
            ))
            .into()),
        Err(e) => Err(hop.err(format!("authentication error: {e}")).into()),
    }
}

type Agent = AgentClient<Box<dyn AgentStream + Send + Unpin>>;

/// The running SSH agent: `SSH_AUTH_SOCK` on Unix; the OpenSSH agent pipe,
/// else Pageant, on Windows.
async fn ssh_agent() -> std::result::Result<Agent, russh::keys::Error> {
    #[cfg(unix)]
    {
        Ok(AgentClient::connect_env().await?.dynamic())
    }
    #[cfg(windows)]
    {
        match AgentClient::connect_named_pipe(r"\\.\pipe\openssh-ssh-agent").await {
            Ok(a) => Ok(a.dynamic()),
            Err(_) => Ok(AgentClient::connect_pageant().await?.dynamic()),
        }
    }
}

/// Try every key the agent holds.
async fn agent_login(handle: &mut client::Handle<ClientHandler>, hop: &Hop<'_>) -> Result<()> {
    let mut agent = ssh_agent().await.map_err(|e| hop.err(format!("no SSH agent is running ({e})")))?;
    let keys = agent.request_identities().await.map_err(|e| hop.err(format!("the SSH agent did not list its keys: {e}")))?;
    if keys.is_empty() {
        return Err(hop.err("the SSH agent holds no keys (add one with ssh-add or in Pageant)"));
    }
    let hash = handle.best_supported_rsa_hash().await.ok().flatten().flatten();
    for identity in keys {
        let key = identity.public_key().into_owned();
        let hash = if key.algorithm().is_rsa() { hash } else { None };
        match handle.authenticate_publickey_with(hop.username.to_string(), key, hash, &mut agent).await {
            Ok(AuthResult::Success) => return Ok(()),
            Ok(AuthResult::Failure { .. }) => {}
            Err(e) => tracing::warn!("the SSH agent could not sign with one of its keys: {e}"),
        }
    }
    Err(hop.err(format!("none of the SSH agent's keys was accepted for user '{}'", hop.username)))
}

fn describe_connect_error(e: &russh::Error) -> String {
    match e {
        russh::Error::IO(io) => format!("host unreachable ({io})"),
        russh::Error::UnknownKey => "the server's host key was rejected".to_string(),
        other => format!("SSH handshake failed: {other}"),
    }
}

/// If the profile has a tunnel (SSH or HTTP) enabled, open it to the database
/// host/port and return a copy of the profile that connects through it
/// (`127.0.0.1:<port>`). `secret` is the SSH password or key passphrase, or the
/// HTTP tunnel's key. Keep the returned [`Tunnel`] alive while the profile is
/// in use.
pub async fn apply_tunnel(profile: &ConnectionProfile, secret: Option<&str>) -> Result<(ConnectionProfile, Option<Tunnel>)> {
    if !profile.tunnelled() {
        return Ok((profile.clone(), None));
    }
    let timeout = Duration::from_secs(profile.connect_timeout_secs.max(1));
    let tunnel = if profile.http_tunnel.enabled {
        if profile.ssh.enabled {
            return Err(Error::invalid("Use either the SSH tunnel or the HTTP tunnel, not both"));
        }
        crate::http_tunnel::open(&profile.http_tunnel.url, secret, &profile.host, profile.port, timeout).await?
    } else {
        Tunnel::open(&profile.ssh, secret, &profile.host, profile.port, timeout).await?
    };
    let mut p = profile.clone();
    p.via_tunnel = Some((profile.host.trim().to_string(), profile.port));
    p.host = "127.0.0.1".to_string();
    p.port = tunnel.local_port();
    Ok((p, Some(tunnel)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tofu_flow() {
        let dir = tempfile::tempdir().unwrap();
        let kh = KnownHosts::at(dir.path().join("sub").join("known_hosts.json"));
        assert_eq!(kh.check_or_add("Host", 22, "SHA256:a").unwrap(), HostKeyStatus::NewlyTrusted);
        assert_eq!(kh.check_or_add("host", 22, "SHA256:a").unwrap(), HostKeyStatus::Known);
        assert_eq!(kh.check_or_add("host", 22, "SHA256:b").unwrap(), HostKeyStatus::Changed("SHA256:a".into()));
        // A different port is a different host.
        assert_eq!(kh.check_or_add("host", 2222, "SHA256:b").unwrap(), HostKeyStatus::NewlyTrusted);
        assert!(kh.forget("host", 22).unwrap());
        assert!(!kh.forget("host", 22).unwrap());
        assert_eq!(kh.get("host", 22), None);
        assert_eq!(kh.check_or_add("host", 22, "SHA256:b").unwrap(), HostKeyStatus::NewlyTrusted);
    }

    #[test]
    fn a_damaged_store_is_an_error_and_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("k.json");
        std::fs::write(&p, "not json").unwrap();
        let kh = KnownHosts::at(&p);
        let err = kh.check_or_add("h", 22, "SHA256:x").unwrap_err().to_string();
        assert!(err.contains("k.json") && err.contains("Fix or delete"), "{err}");
        assert!(kh.forget("h", 22).is_err());
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "not json");
    }

    #[test]
    fn hosts_added_at_the_same_time_are_all_kept() {
        let dir = tempfile::tempdir().unwrap();
        let kh = KnownHosts::at(dir.path().join("k.json"));
        std::thread::scope(|s| {
            for port in 1..=16 {
                let kh = &kh;
                s.spawn(move || kh.check_or_add("h", port, "SHA256:x").unwrap());
            }
        });
        assert!((1..=16).all(|port| kh.get("h", port).is_some()));
    }

    /// An SSH server that lets anyone in, on a port of its own.
    async fn ssh_server() -> u16 {
        struct Open;
        impl russh::server::Handler for Open {
            type Error = russh::Error;
            async fn auth_password(&mut self, _: &str, _: &str) -> std::result::Result<russh::server::Auth, russh::Error> {
                Ok(russh::server::Auth::Accept)
            }
        }
        let key = russh::keys::PrivateKey::random(&mut russh::keys::key::safe_rng(), russh::keys::Algorithm::Ed25519).unwrap();
        let config = Arc::new(russh::server::Config { keys: vec![key], ..Default::default() });
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let config = config.clone();
                tokio::spawn(async move {
                    if let Ok(session) = russh::server::run_stream(config, socket, Open).await {
                        let _ = session.await;
                    }
                });
            }
        });
        port
    }

    async fn open(port: u16, store: KnownHosts) -> Result<Tunnel> {
        let cfg = SshConfig { enabled: true, host: "127.0.0.1".into(), port, username: "u".into(), ..Default::default() };
        Tunnel::open_with(&cfg, Some("pw"), "db", 3306, Duration::from_secs(10), store).await
    }

    #[tokio::test]
    async fn a_new_key_is_stored_only_after_it_is_confirmed() {
        let port = ssh_server().await;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("k.json");

        let err = open(port, KnownHosts::at(&file)).await.unwrap_err().to_string();
        assert!(err.contains("SHA256:") && err.contains("ssh-ed25519") && err.contains("--accept-new-host-key"), "{err}");
        let err = open(port, KnownHosts::at(&file).asking(|_| false)).await.unwrap_err().to_string();
        assert!(err.contains("not confirmed"), "{err}");
        assert!(!file.exists(), "nothing is stored without a yes");

        let asked = Arc::new(Mutex::new(Vec::new()));
        let seen = asked.clone();
        let store = KnownHosts::at(&file).asking(move |key| {
            seen.lock().unwrap().push(key.clone());
            true
        });
        open(port, store.clone()).await.expect("confirmed");
        let asked_for = asked.lock().unwrap().clone();
        assert_eq!(asked_for.len(), 1);
        assert_eq!(KnownHosts::at(&file).get("127.0.0.1", port).as_ref(), Some(&asked_for[0].fingerprint));

        // A known key needs no question; a changed one is refused without one.
        open(port, KnownHosts::at(&file)).await.expect("known");
        KnownHosts::at(&file).forget("127.0.0.1", port).unwrap();
        KnownHosts::at(&file).check_or_add("127.0.0.1", port, "SHA256:other").unwrap();
        let err = open(port, store).await.unwrap_err().to_string();
        assert!(err.contains("changed"), "{err}");
        assert_eq!(asked.lock().unwrap().len(), 1);
    }

    /// Throwaway keys made only for this test.
    #[test]
    fn putty_keys_load() {
        let dir = tempfile::tempdir().unwrap();
        let v2 = "PuTTY-User-Key-File-2: ssh-ed25519\nEncryption: none\nComment: fixture\nPublic-Lines: 2\nAAAAC3NzaC1lZDI1NTE5AAAAIJJKYnl8LA8Z3gNCrGVGzuvLbMrTo/wmmu24UMIh\nQFim\nPrivate-Lines: 1\nAAAAINvxQEcWLjq+Y1RxMM/CtY2MO08HjiIiinxrDF09uxFE\nPrivate-MAC: 7ec0707272fb023ff1f68d8aa4ce8f1815689b5b\n";
        let v3 = "PuTTY-User-Key-File-3: ssh-ed25519\nEncryption: none\nComment: fixture\nPublic-Lines: 2\nAAAAC3NzaC1lZDI1NTE5AAAAIJJKYnl8LA8Z3gNCrGVGzuvLbMrTo/wmmu24UMIh\nQFim\nPrivate-Lines: 1\nAAAAINvxQEcWLjq+Y1RxMM/CtY2MO08HjiIiinxrDF09uxFE\nPrivate-MAC: d7356135b541e2e80dc775f5221c2563e721c2a0007d000b5fdf6520f93b0c74\n";
        let locked = "PuTTY-User-Key-File-2: ssh-ed25519\nEncryption: aes256-cbc\nComment: fixture\nPublic-Lines: 2\nAAAAC3NzaC1lZDI1NTE5AAAAIJJKYnl8LA8Z3gNCrGVGzuvLbMrTo/wmmu24UMIh\nQFim\nPrivate-Lines: 1\nn4yWWRN32ZerbqypixhRWJ6r+E/hw5PIetD1pNG4Mxiq7Aemi8h2uh/iYkrvLZAN\nPrivate-MAC: f30f1fe22030c0ec74f0ea87bf1578f9cc243f54\n";
        for (name, text, phrase) in [("v2", v2, None), ("v3", v3, None), ("enc", locked, Some("fixture-phrase"))] {
            let p = dir.path().join(format!("{name}.ppk"));
            std::fs::write(&p, text).unwrap();
            let key = russh::keys::load_secret_key(&p, phrase).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert!(
                key.public_key().to_openssh().unwrap().contains("AAAAC3NzaC1lZDI1NTE5AAAAIJJKYnl8LA8Z3gNCrGVGzuvLbMrTo/wmmu24UMIhQFim"),
                "{name}"
            );
        }
        assert!(russh::keys::load_secret_key(dir.path().join("enc.ppk"), Some("wrong")).is_err());
    }

    #[tokio::test]
    async fn disabled_profile_is_passthrough() {
        let p = ConnectionProfile::default();
        let (q, t) = apply_tunnel(&p, None).await.unwrap();
        assert!(t.is_none());
        assert_eq!(q.host, p.host);
        assert_eq!(q.port, p.port);
    }

    #[tokio::test]
    async fn unreachable_host_is_a_connect_error() {
        let cfg = SshConfig { enabled: true, host: "127.0.0.1".into(), port: 1, username: "u".into(), ..Default::default() };
        let dir = tempfile::tempdir().unwrap();
        let r = Tunnel::open_with(&cfg, None, "db", 3306, Duration::from_secs(5), KnownHosts::at(dir.path().join("k.json"))).await;
        assert!(matches!(r, Err(Error::Connect { .. }) | Err(Error::Timeout(_))), "{r:?}");
    }
}
