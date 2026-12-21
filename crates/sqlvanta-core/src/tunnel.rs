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
//! # Host keys
//!
//! Trust-on-first-use: the first time a `host:port` is seen, its SHA-256
//! fingerprint is stored in `known_hosts.json` in the data directory. Later
//! connections must present the same key, otherwise [`Error::Invalid`] is
//! returned. Remove the entry (see [`forget_host`]) to accept a new key.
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
use std::sync::{Arc, Mutex};
use std::time::Duration;

use russh::client::{self, AuthResult, Handler};
use russh::keys::{HashAlg, PrivateKeyWithHashAlg, PublicKeyOrCertificate};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::config;
use crate::profile::{ConnectionProfile, SshConfig};
use crate::{Error, Result};

const KNOWN_HOSTS_FILE: &str = "known_hosts.json";

// ---------------------------------------------------------------------------
// Known hosts (trust on first use)
// ---------------------------------------------------------------------------

/// Result of checking a host key against the store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostKeyStatus {
    /// First time this host was seen; the fingerprint was recorded.
    NewlyTrusted,
    /// The stored fingerprint matches.
    Known,
    /// The stored fingerprint differs. Holds the stored fingerprint.
    Changed(String),
}

/// File-backed `host:port -> fingerprint` map.
#[derive(Debug, Clone)]
pub struct KnownHosts {
    path: PathBuf,
}

impl KnownHosts {
    pub fn at(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// The store in the application data directory.
    pub fn default_store() -> Result<Self> {
        Ok(Self::at(config::data_dir()?.join(KNOWN_HOSTS_FILE)))
    }

    fn load(&self) -> BTreeMap<String, String> {
        std::fs::read_to_string(&self.path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    fn save(&self, map: &BTreeMap<String, String>) -> Result<()> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&self.path, serde_json::to_vec_pretty(map)?)?;
        Ok(())
    }

    pub fn get(&self, host: &str, port: u16) -> Option<String> {
        self.load().get(&host_id(host, port)).cloned()
    }

    /// Check `fingerprint` for `host:port`, recording it on first use.
    pub fn check_or_add(&self, host: &str, port: u16, fingerprint: &str) -> Result<HostKeyStatus> {
        let mut map = self.load();
        let id = host_id(host, port);
        match map.get(&id) {
            Some(f) if f == fingerprint => Ok(HostKeyStatus::Known),
            Some(f) => Ok(HostKeyStatus::Changed(f.clone())),
            None => {
                map.insert(id, fingerprint.to_string());
                self.save(&map)?;
                Ok(HostKeyStatus::NewlyTrusted)
            }
        }
    }

    /// Remove a stored key; returns whether an entry existed.
    pub fn forget(&self, host: &str, port: u16) -> Result<bool> {
        let mut map = self.load();
        let removed = map.remove(&host_id(host, port)).is_some();
        if removed {
            self.save(&map)?;
        }
        Ok(removed)
    }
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
        PublicKeyOrCertificate::PublicKey { key, .. } => {
            key.fingerprint(HashAlg::Sha256).to_string()
        }
        PublicKeyOrCertificate::Certificate(c) => {
            c.public_key().fingerprint(HashAlg::Sha256).to_string()
        }
    }
}

// ---------------------------------------------------------------------------
// SSH client handler
// ---------------------------------------------------------------------------

struct ClientHandler {
    host: String,
    port: u16,
    store: KnownHosts,
    /// Filled when the host key check fails, to give a precise error.
    problem: Arc<Mutex<Option<Error>>>,
}

impl Handler for ClientHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        key: &PublicKeyOrCertificate,
    ) -> std::result::Result<bool, Self::Error> {
        let fp = fingerprint(key);
        let verdict = match self.store.check_or_add(&self.host, self.port, &fp) {
            Ok(HostKeyStatus::Known) => Ok(true),
            Ok(HostKeyStatus::NewlyTrusted) => {
                tracing::info!(
                    "trusting new SSH host key for {}:{} ({fp})",
                    self.host,
                    self.port
                );
                Ok(true)
            }
            Ok(HostKeyStatus::Changed(old)) => Err(Error::Invalid(format!(
                "SSH host key for {}:{} changed (was {old}, now {fp}). \
                 This could be a man-in-the-middle attack; if the server was \
                 reinstalled, remove its entry from {KNOWN_HOSTS_FILE} and retry",
                self.host, self.port
            ))),
            Err(e) => Err(e),
        };
        match verdict {
            Ok(v) => Ok(v),
            Err(e) => {
                *self.problem.lock().unwrap() = Some(e);
                Ok(false)
            }
        }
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
}

impl std::fmt::Debug for Tunnel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tunnel")
            .field("local_addr", &self.local_addr)
            .finish()
    }
}

fn connect_err(cfg: &SshConfig, reason: impl Into<String>) -> Error {
    Error::Connect {
        target: format!("SSH server {}:{}", cfg.host, cfg.port),
        reason: reason.into(),
    }
}

impl Tunnel {
    /// Open a tunnel to `remote_host:remote_port` (resolved by the SSH server).
    ///
    /// `secret` is the SSH password, or the key passphrase when
    /// `cfg.key_path` is set.
    pub async fn open(
        cfg: &SshConfig,
        secret: Option<&str>,
        remote_host: &str,
        remote_port: u16,
        timeout: Duration,
    ) -> Result<Tunnel> {
        Self::open_with(
            cfg,
            secret,
            remote_host,
            remote_port,
            timeout,
            KnownHosts::default_store()?,
        )
        .await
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
        let target = format!("SSH server {}:{}", cfg.host, cfg.port);
        let handle = match tokio::time::timeout(timeout, ssh_login(cfg, secret, store)).await {
            Ok(r) => r?,
            Err(_) => return Err(Error::Timeout(target)),
        };
        let handle = Arc::new(handle);

        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .map_err(|e| connect_err(cfg, format!("cannot open a local port: {e}")))?;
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
            let _ = handle
                .disconnect(russh::Disconnect::ByApplication, "tunnel closed", "en")
                .await;
        });

        Ok(Tunnel {
            local_addr,
            shutdown,
            _task: task,
        })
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
    cfg: &SshConfig,
    secret: Option<&str>,
    store: KnownHosts,
) -> Result<client::Handle<ClientHandler>> {
    let config = Arc::new(client::Config {
        keepalive_interval: Some(Duration::from_secs(30)),
        keepalive_max: 3,
        ..Default::default()
    });
    let problem = Arc::new(Mutex::new(None));
    let handler = ClientHandler {
        host: cfg.host.clone(),
        port: cfg.port,
        store,
        problem: problem.clone(),
    };
    let mut handle = match client::connect(config, (cfg.host.as_str(), cfg.port), handler).await {
        Ok(h) => h,
        Err(e) => {
            if let Some(p) = problem.lock().unwrap().take() {
                return Err(p);
            }
            return Err(connect_err(cfg, describe_connect_error(&e)));
        }
    };

    let auth = if cfg.key_path.trim().is_empty() {
        handle
            .authenticate_password(cfg.username.clone(), secret.unwrap_or_default())
            .await
    } else {
        let key = russh::keys::load_secret_key(
            Path::new(cfg.key_path.trim()),
            secret.filter(|s| !s.is_empty()),
        )
        .map_err(|e| {
            connect_err(
                cfg,
                format!("cannot load private key {}: {e}", cfg.key_path),
            )
        })?;
        let hash = handle
            .best_supported_rsa_hash()
            .await
            .ok()
            .flatten()
            .flatten();
        handle
            .authenticate_publickey(
                cfg.username.clone(),
                PrivateKeyWithHashAlg::new(Arc::new(key), hash),
            )
            .await
    };
    match auth {
        Ok(AuthResult::Success) => Ok(handle),
        Ok(AuthResult::Failure { .. }) => Err(connect_err(
            cfg,
            format!(
                "authentication failed for user '{}' ({})",
                cfg.username,
                if cfg.key_path.trim().is_empty() {
                    "password"
                } else {
                    "private key"
                }
            ),
        )),
        Err(e) => Err(connect_err(cfg, format!("authentication error: {e}"))),
    }
}

fn describe_connect_error(e: &russh::Error) -> String {
    match e {
        russh::Error::IO(io) => format!("host unreachable ({io})"),
        russh::Error::UnknownKey => "the server's host key was rejected".to_string(),
        other => format!("SSH handshake failed: {other}"),
    }
}

/// If the profile has SSH enabled, open a tunnel to its database host/port and
/// return a copy of the profile that connects through it (`127.0.0.1:<port>`).
/// Keep the returned [`Tunnel`] alive while the profile is in use.
pub async fn apply_tunnel(
    profile: &ConnectionProfile,
    ssh_secret: Option<&str>,
) -> Result<(ConnectionProfile, Option<Tunnel>)> {
    if !profile.ssh.enabled {
        return Ok((profile.clone(), None));
    }
    let timeout = Duration::from_secs(profile.connect_timeout_secs.max(1));
    let tunnel = Tunnel::open(
        &profile.ssh,
        ssh_secret,
        &profile.host,
        profile.port,
        timeout,
    )
    .await?;
    let mut p = profile.clone();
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
        assert_eq!(
            kh.check_or_add("Host", 22, "SHA256:a").unwrap(),
            HostKeyStatus::NewlyTrusted
        );
        assert_eq!(
            kh.check_or_add("host", 22, "SHA256:a").unwrap(),
            HostKeyStatus::Known
        );
        assert_eq!(
            kh.check_or_add("host", 22, "SHA256:b").unwrap(),
            HostKeyStatus::Changed("SHA256:a".into())
        );
        // A different port is a different host.
        assert_eq!(
            kh.check_or_add("host", 2222, "SHA256:b").unwrap(),
            HostKeyStatus::NewlyTrusted
        );
        assert!(kh.forget("host", 22).unwrap());
        assert!(!kh.forget("host", 22).unwrap());
        assert_eq!(kh.get("host", 22), None);
        assert_eq!(
            kh.check_or_add("host", 22, "SHA256:b").unwrap(),
            HostKeyStatus::NewlyTrusted
        );
    }

    #[test]
    fn corrupt_store_is_treated_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("k.json");
        std::fs::write(&p, "not json").unwrap();
        let kh = KnownHosts::at(&p);
        assert_eq!(
            kh.check_or_add("h", 22, "SHA256:x").unwrap(),
            HostKeyStatus::NewlyTrusted
        );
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
        let cfg = SshConfig {
            enabled: true,
            host: "127.0.0.1".into(),
            port: 1,
            username: "u".into(),
            key_path: String::new(),
        };
        let dir = tempfile::tempdir().unwrap();
        let r = Tunnel::open_with(
            &cfg,
            None,
            "db",
            3306,
            Duration::from_secs(5),
            KnownHosts::at(dir.path().join("k.json")),
        )
        .await;
        assert!(
            matches!(r, Err(Error::Connect { .. }) | Err(Error::Timeout(_))),
            "{r:?}"
        );
    }
}
