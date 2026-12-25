//! Oracle over an SSH tunnel and over TCPS. Skipped unless these are set next
//! to `SQLVANTA_TEST_ORACLE_URL`:
//!   SQLVANTA_TEST_ORACLE_SSH     user:password@host:port of an SSH server that reaches the URL's host
//!   SQLVANTA_TEST_ORACLE_TCPS    TCPS port of the URL's host
//!   SQLVANTA_TEST_ORACLE_WALLET  folder of a wallet that trusts the server's certificate
//!   SQLVANTA_TEST_ORACLE_BADWALLET  folder of a wallet that does not

use sqlvanta_core::engine::Session;
use sqlvanta_core::profile::{ConnectionProfile, SshConfig, SslMode};

fn profile() -> Option<(ConnectionProfile, String)> {
    let url = std::env::var("SQLVANTA_TEST_ORACLE_URL").ok().filter(|u| !u.is_empty())?;
    let (mut p, pw) = ConnectionProfile::from_url("oracle-net-test", &url).expect("oracle:// URL");
    p.ssl_mode = SslMode::Disabled;
    Some((p, pw.expect("password in the URL")))
}

async fn one_row(session: &Session, sql: &str) -> String {
    let mut c = session.dedicated(0).await.expect("connection");
    let out = c.execute_script(sql, &Default::default(), &Default::default(), |_, _| {}).await;
    assert!(out[0].error.is_none(), "{:?}", out[0].error);
    out[0].result_sets[0].rows[0][0].display()
}

#[tokio::test]
async fn through_an_ssh_tunnel() {
    let (Some((mut p, pw)), Ok(ssh)) = (profile(), std::env::var("SQLVANTA_TEST_ORACLE_SSH")) else {
        println!("SQLVANTA_TEST_ORACLE_SSH not set: skipped");
        return;
    };
    let (cred, addr) = ssh.rsplit_once('@').expect("user:password@host:port");
    let (user, secret) = cred.split_once(':').expect("user:password");
    let (host, port) = addr.rsplit_once(':').expect("host:port");
    // The host key is confirmed here and recorded in a store of the test's own.
    sqlvanta_core::tunnel::set_host_key_asker(|_| true);
    let dir = tempfile::tempdir().unwrap();
    std::env::set_var("SQLVANTA_DATA_DIR", dir.path());
    p.ssh = SshConfig { enabled: true, host: host.into(), port: port.parse().unwrap(), username: user.into(), ..Default::default() };
    let real = p.host.clone();
    let session = Session::connect_with_ssh(p.clone(), Some(&pw), Some(secret)).await.expect("connect through the tunnel");
    assert_eq!(session.profile().host, real);
    assert_eq!(one_row(&session, "SELECT 'through' FROM dual").await, "through");
    session.disconnect().await;
    let wrong = Session::connect_with_ssh(p, Some(&pw), Some("definitely-wrong")).await;
    assert!(wrong.is_err());
}

#[tokio::test]
async fn over_tcps() {
    let (Some((mut p, pw)), Ok(port), Ok(wallet)) =
        (profile(), std::env::var("SQLVANTA_TEST_ORACLE_TCPS"), std::env::var("SQLVANTA_TEST_ORACLE_WALLET"))
    else {
        println!("SQLVANTA_TEST_ORACLE_TCPS or _WALLET not set: skipped");
        return;
    };
    p.port = port.parse().expect("port");
    p.ssl_ca_path = wallet;
    for mode in [SslMode::VerifyCa, SslMode::VerifyIdentity] {
        p.ssl_mode = mode;
        let session = Session::connect(p.clone(), Some(&pw)).await.expect("connect over TCPS");
        assert_eq!(one_row(&session, "SELECT SYS_CONTEXT('USERENV', 'NETWORK_PROTOCOL') FROM dual").await, "tcps");
        session.disconnect().await;
    }
    if let Ok(other) = std::env::var("SQLVANTA_TEST_ORACLE_BADWALLET") {
        p.ssl_ca_path = other;
        assert!(Session::connect(p, Some(&pw)).await.is_err(), "an untrusted certificate is refused");
    }
}
