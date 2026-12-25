//! SSH jump hosts against throwaway OpenSSH servers. Skipped unless set:
//!   SQLVANTA_TEST_JUMP      user:password@host:port  first hop, from here
//!   SQLVANTA_TEST_JUMP_NEXT user@host:port           second server, from the first
//!   SQLVANTA_TEST_JUMP_KEY   private key of the second server's user
//!   SQLVANTA_TEST_JUMP_PG    postgres URL with password, as seen from the servers
//! The first server must also be reachable from the second under the host name
//! in SQLVANTA_TEST_JUMP_BACK (host:port).

use sqlvanta_core::engine::Session;
use sqlvanta_core::profile::{ConnectionProfile, JumpHost, Secret, SshConfig};
use sqlvanta_core::tunnel::KnownHosts;

fn split(s: &str) -> (&str, &str, u16) {
    let (who, addr) = s.rsplit_once('@').expect("user@host:port");
    let (host, port) = addr.rsplit_once(':').expect("host:port");
    (who, host, port.parse().expect("port"))
}

#[tokio::test]
async fn postgres_through_two_and_three_servers() {
    let var = |n: &str| std::env::var(n).ok();
    let (Some(first), Some(next), Some(back), Some(key), Some(pg)) = (
        var("SQLVANTA_TEST_JUMP"),
        var("SQLVANTA_TEST_JUMP_NEXT"),
        var("SQLVANTA_TEST_JUMP_BACK"),
        var("SQLVANTA_TEST_JUMP_KEY"),
        var("SQLVANTA_TEST_JUMP_PG"),
    ) else {
        eprintln!("skipped: SQLVANTA_TEST_JUMP not set");
        return;
    };
    // The test servers' keys are new on every run.
    sqlvanta_core::tunnel::set_host_key_asker(|_| true);
    let data = tempfile::tempdir().unwrap();
    std::env::set_var("SQLVANTA_DATA_DIR", data.path());
    let (cred, host1, port1) = split(&first);
    let (user1, password1) = cred.split_once(':').unwrap();
    let (user2, host2, port2) = split(&next);
    let (back_host, back_port) = back.rsplit_once(':').unwrap();
    let (mut profile, pg_password) = ConnectionProfile::from_url("jump", &pg).unwrap();
    let pg_password = pg_password.unwrap();

    let hop1 = JumpHost { host: host1.into(), port: port1, username: user1.into(), secret: Secret::new(password1), ..Default::default() };
    profile.ssh = SshConfig {
        enabled: true,
        host: host2.into(),
        port: port2,
        username: user2.into(),
        key_path: key.clone(),
        use_agent: false,
        jumps: vec![hop1.clone()],
    };
    // The database's name only resolves inside, so success proves the path;
    // further connections must stay in the tunnel too.
    let session = Session::connect_with_ssh(profile.clone(), Some(&pg_password), None).await.expect("two servers");
    let mut conn = session.conn().await.expect("a second connection through the tunnel");
    assert!(!conn.list_databases().await.unwrap().is_empty());
    let mut tab = session.dedicated(30).await.expect("a query tab through the tunnel");
    assert!(!tab.list_databases().await.unwrap().is_empty());
    assert_eq!(session.profile().host, profile.host, "the real host is shown");
    drop((conn, tab));
    session.disconnect().await;

    let known = KnownHosts::default_store().unwrap();
    for (h, p) in [(host1, port1), (host2, port2)] {
        assert!(known.get(h, p).is_some_and(|f| f.starts_with("SHA256:")), "{h}:{p}");
    }

    // Three: out, on to the second, and back to the first by its inner name.
    let hop2 = JumpHost { host: host2.into(), port: port2, username: user2.into(), key_path: key.clone(), ..Default::default() };
    let mut three = profile.clone();
    three.ssh = SshConfig {
        enabled: true,
        host: back_host.into(),
        port: back_port.parse().unwrap(),
        username: user1.into(),
        jumps: vec![hop1, hop2],
        ..Default::default()
    };
    let report = Session::test_with_ssh(&three, Some(&pg_password), Some(password1)).await.expect("three servers");
    assert!(!report.info.version.is_empty());

    // A wrong password names the hop it was for.
    let mut wrong = three.clone();
    wrong.ssh.jumps[0].secret = Secret::new("not-it");
    let err = Session::test_with_ssh(&wrong, Some(&pg_password), Some(password1)).await.unwrap_err().to_string();
    assert!(err.contains("jump host 1") && err.contains("authentication failed") && !err.contains("not-it"), "{err}");

    // Each hop's key is checked: a changed one on the second stops there.
    known.forget(host2, port2).unwrap();
    known.check_or_add(host2, port2, "SHA256:bogus").unwrap();
    let err = Session::test_with_ssh(&profile, Some(&pg_password), None).await.unwrap_err().to_string();
    assert!(err.contains("changed") && err.contains(host2), "{err}");
}
