//! The per-connection session options against real servers.
//!
//! Uses `SQLVANTA_TEST_MYSQL_URL` and `SQLVANTA_TEST_MARIADB_URL` (skipped
//! when unset). Mutual TLS also needs `SQLVANTA_TEST_CLIENT_CERT_DIR`, a
//! folder with the MySQL server's `client-cert.pem` and `client-key.pem`.

use mysql_async::prelude::*;
use sqlvanta_core::db::Session;
use sqlvanta_core::engine::Session as EngineSession;
use sqlvanta_core::profile::ConnectionProfile;

fn server(var: &str) -> Option<(ConnectionProfile, Option<String>)> {
    let url = std::env::var(var).ok().filter(|s| !s.trim().is_empty())?;
    Some(ConnectionProfile::from_url("test", &url).expect("valid test url"))
}

async fn value(c: &mut mysql_async::Conn, sql: &str) -> String {
    let row: Option<mysql_async::Row> = c.query_first(sql).await.unwrap_or_else(|e| panic!("{sql}\n=> {e}"));
    let mut row = row.expect("a row");
    let n = row.len() - 1;
    row.take::<String, usize>(n).unwrap_or_default()
}

#[tokio::test]
async fn session_options_apply_and_survive_the_pool() {
    for var in ["SQLVANTA_TEST_MYSQL_URL", "SQLVANTA_TEST_MARIADB_URL"] {
        let Some((mut p, password)) = server(var) else { continue };
        p.database = "information_schema; mysql".into();
        p.compress = true;
        p.idle_timeout_secs = 1234;
        p.sql_mode = Some("ANSI_QUOTES,STRICT_TRANS_TABLES".into());
        p.charset = "latin1".into();
        p.read_only = true;
        p.pool_max = 1;
        p.init_sql = "SET @a = 1; SET @a = @a + 1".into();
        let s = Session::connect(p, password.as_deref()).await.expect(var);
        // The second round gets the connection the pool has reset.
        for round in 0..2 {
            let mut c = s.conn().await.unwrap();
            assert_eq!(value(&mut c, "SELECT DATABASE()").await, "information_schema", "{var} {round}");
            assert_eq!(value(&mut c, "SELECT CAST(@@wait_timeout AS CHAR)").await, "1234", "{var} {round}");
            let mode = value(&mut c, "SELECT @@sql_mode").await;
            assert!(mode.contains("ANSI_QUOTES") && mode.contains("STRICT_TRANS_TABLES"), "{var} {round}: {mode}");
            assert_eq!(value(&mut c, "SELECT @@character_set_client").await, "latin1", "{var} {round}");
            assert_eq!(value(&mut c, "SELECT CAST(@a AS CHAR)").await, "2", "{var} {round}");
            assert_eq!(value(&mut c, "SHOW SESSION STATUS LIKE 'Compression'").await, "ON", "{var} {round}");
            let write = c.query_drop("CREATE DATABASE sv_t_should_not_exist").await;
            assert!(write.is_err(), "{var} {round}: read-only was lost");
        }
        s.disconnect().await;
    }
}

#[tokio::test]
async fn server_defaults_stay_without_the_options() {
    for var in ["SQLVANTA_TEST_MYSQL_URL", "SQLVANTA_TEST_MARIADB_URL"] {
        let Some((p, password)) = server(var) else { continue };
        let s = EngineSession::connect(p, password.as_deref()).await.expect(var);
        let mut tab = s.dedicated(0).await.unwrap();
        tab.ping().await.unwrap();
        let sqlvanta_core::engine::Connection::MySql(c) = &mut tab else { panic!("not MySQL") };
        assert_eq!(value(c, "SELECT IF(@@sql_mode = @@global.sql_mode, 'y', 'n')").await, "y", "{var}");
        assert_eq!(value(c, "SELECT @@character_set_client").await, "utf8mb4", "{var}");
        assert_eq!(value(c, "SHOW SESSION STATUS LIKE 'Compression'").await, "OFF", "{var}");
    }
}

#[tokio::test]
async fn client_certificate_signs_in() {
    let (Some((p, password)), Ok(dir)) = (server("SQLVANTA_TEST_MYSQL_URL"), std::env::var("SQLVANTA_TEST_CLIENT_CERT_DIR")) else {
        return;
    };
    let user = format!("sv_t_x509_{}", std::process::id());
    let admin = Session::connect(p.clone(), password.as_deref()).await.unwrap();
    let mut a = admin.conn().await.unwrap();
    let secret = format!("Aa1!{}", uuid::Uuid::new_v4().simple());
    a.query_drop(format!("CREATE USER '{user}'@'%' IDENTIFIED BY '{secret}' REQUIRE X509")).await.unwrap();

    let mut q = ConnectionProfile { username: user.clone(), database: String::new(), ..p };
    let without = Session::test(&q, Some(&secret)).await;
    q.ssl_cert_path = format!("{dir}/client-cert.pem");
    q.ssl_key_path = format!("{dir}/client-key.pem");
    let with = Session::test(&q, Some(&secret)).await;
    a.query_drop(format!("DROP USER '{user}'@'%'")).await.unwrap();
    assert!(without.is_err(), "the server let the user in without a certificate");
    assert!(with.expect("sign in with the certificate").info.tls);
}

/// MariaDB's `client_ed25519` sign-in, on a server that has the plugin.
#[tokio::test]
async fn mariadb_ed25519_signs_in() {
    let Some((p, password)) = server("SQLVANTA_TEST_MARIADB_URL") else { return };
    let admin = Session::connect(p.clone(), password.as_deref()).await.unwrap();
    let mut a = admin.conn().await.unwrap();
    let plugin: Option<String> =
        a.query_first("SELECT plugin_status FROM information_schema.plugins WHERE plugin_name = 'ed25519'").await.unwrap();
    if plugin.as_deref() != Some("ACTIVE") {
        eprintln!("the MariaDB server has no auth_ed25519 plugin: skipping");
        return;
    }
    let user = format!("sv_t_ed25519_{}", std::process::id());
    let secret = format!("Aa1!{}", uuid::Uuid::new_v4().simple());
    a.query_drop(format!("CREATE USER '{user}'@'%' IDENTIFIED VIA ed25519 USING PASSWORD('{secret}')")).await.unwrap();

    let q = ConnectionProfile { username: user.clone(), database: String::new(), ..p };
    let right = Session::test(&q, Some(&secret)).await;
    let wrong = Session::test(&q, Some("not-the-password")).await;
    a.query_drop(format!("DROP USER '{user}'@'%'")).await.unwrap();
    assert!(right.expect("sign in with ed25519").info.current_user.starts_with(&user));
    assert!(wrong.is_err(), "a wrong password got in");
}
