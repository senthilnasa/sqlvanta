//! Integration test for SSH tunnelling. Skipped unless these are set:
//!   SQLVANTA_TEST_SSH            user:password@host:port   (SSH server)
//!   SQLVANTA_TEST_SSH_TARGET     host:port as seen from the SSH server (e.g. mysql:3306)
//!   SQLVANTA_TEST_MYSQL_PASSWORD root password of the target MySQL
//! Optional: SQLVANTA_TEST_SSH_KEY  path to a private key authorised for the same user.

use std::time::Duration;

use sqlvanta_core::db::Session;
use sqlvanta_core::profile::{ConnectionProfile, SshConfig};
use sqlvanta_core::tunnel::{apply_tunnel, KnownHosts, Tunnel};
use sqlvanta_core::Error;

struct Env {
    user: String,
    password: String,
    host: String,
    port: u16,
    target_host: String,
    target_port: u16,
    mysql_password: String,
}

fn env() -> Option<Env> {
    let ssh = std::env::var("SQLVANTA_TEST_SSH").ok()?;
    let target = std::env::var("SQLVANTA_TEST_SSH_TARGET").ok()?;
    let mysql_password = std::env::var("SQLVANTA_TEST_MYSQL_PASSWORD").ok()?;
    let (cred, addr) = ssh.rsplit_once('@')?;
    let (user, password) = cred.split_once(':')?;
    let (host, port) = addr.rsplit_once(':')?;
    let (th, tp) = target.rsplit_once(':')?;
    Some(Env {
        user: user.into(),
        password: password.into(),
        host: host.into(),
        port: port.parse().ok()?,
        target_host: th.into(),
        target_port: tp.parse().ok()?,
        mysql_password,
    })
}

fn profile(e: &Env, key: &str) -> ConnectionProfile {
    ConnectionProfile {
        host: e.target_host.clone(),
        port: e.target_port,
        username: "root".into(),
        ssl_mode: sqlvanta_core::profile::SslMode::Disabled,
        ssh: SshConfig {
            enabled: true,
            host: e.host.clone(),
            port: e.port,
            username: e.user.clone(),
            key_path: key.into(),
        },
        ..Default::default()
    }
}

async fn select_one(p: &ConnectionProfile, pw: &str) {
    let report = Session::test(p, Some(pw))
        .await
        .expect("MySQL reachable through the tunnel");
    assert!(!report.info.version.is_empty());
}

#[tokio::test]
async fn password_tunnel_reaches_mysql() {
    let Some(e) = env() else {
        eprintln!("skipped: SQLVANTA_TEST_SSH not set");
        return;
    };
    // The tunnel must honour the default (data-dir) known_hosts; use env override.
    let dir = tempfile::tempdir().unwrap();
    std::env::set_var("SQLVANTA_DATA_DIR", dir.path());
    let p = profile(&e, "");
    let (eff, tunnel) = apply_tunnel(&p, Some(&e.password))
        .await
        .expect("tunnel opens");
    let tunnel = tunnel.expect("tunnel present");
    assert_eq!(eff.host, "127.0.0.1");
    assert_eq!(eff.port, tunnel.local_port());
    select_one(&eff, &e.mysql_password).await;

    // Host key was recorded on first use and is accepted again.
    let kh = KnownHosts::default_store().unwrap();
    assert!(kh
        .get(&e.host, e.port)
        .is_some_and(|f| f.starts_with("SHA256:")));
    drop(tunnel);

    // Wrong password -> clear connect error.
    let err = Tunnel::open(
        &p.ssh,
        Some("definitely-wrong"),
        &e.target_host,
        e.target_port,
        Duration::from_secs(10),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, Error::Connect { ref reason, .. } if reason.contains("authentication")),
        "{err}"
    );

    // Changed host key is rejected.
    kh.forget(&e.host, e.port).unwrap();
    kh.check_or_add(&e.host, e.port, "SHA256:bogus").unwrap();
    let err = Tunnel::open(
        &p.ssh,
        Some(&e.password),
        &e.target_host,
        e.target_port,
        Duration::from_secs(10),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, Error::Invalid(ref m) if m.contains("changed")),
        "{err}"
    );
}

#[tokio::test]
async fn closed_tunnel_stops_listening() {
    let Some(e) = env() else { return };
    let dir = tempfile::tempdir().unwrap();
    let kh = KnownHosts::at(dir.path().join("k.json"));
    let p = profile(&e, "");
    let t = Tunnel::open_with(
        &p.ssh,
        Some(&e.password),
        &e.target_host,
        e.target_port,
        Duration::from_secs(10),
        kh,
    )
    .await
    .unwrap();
    let addr = t.local_addr();
    assert!(tokio::net::TcpStream::connect(addr).await.is_ok());
    t.close();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        tokio::net::TcpStream::connect(addr).await.is_err(),
        "listener should be gone"
    );
}

#[tokio::test]
async fn key_tunnel_reaches_mysql() {
    let Some(e) = env() else { return };
    let Ok(key) = std::env::var("SQLVANTA_TEST_SSH_KEY") else {
        eprintln!("skipped: SQLVANTA_TEST_SSH_KEY not set");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let kh = KnownHosts::at(dir.path().join("k.json"));
    let p = profile(&e, &key);
    let pass = std::env::var("SQLVANTA_TEST_SSH_KEY_PASSPHRASE").ok();
    let t = Tunnel::open_with(
        &p.ssh,
        pass.as_deref(),
        &e.target_host,
        e.target_port,
        Duration::from_secs(10),
        kh,
    )
    .await
    .expect("key auth");
    let mut eff = p.clone();
    eff.host = "127.0.0.1".into();
    eff.port = t.local_port();
    select_one(&eff, &e.mysql_password).await;
}
