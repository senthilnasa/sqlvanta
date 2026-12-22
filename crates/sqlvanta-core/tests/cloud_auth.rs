//! Cloud token sign-in against fixtures only: AWS files, command line tools
//! and token endpoints made here. No real credentials are read. One test,
//! because it works through environment variables.
//!
//! With `SQLVANTA_TEST_TLS_POSTGRES_URL` or `SQLVANTA_TEST_MYSQL_URL` a user
//! whose password is the mocked token signs in to a real server over TLS.

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use base64::Engine;
use sqlvanta_core::auth::{self, AuthKind};
use sqlvanta_core::cloud::{self, azure};
use sqlvanta_core::engine::Session;
use sqlvanta_core::profile::{ConnectionProfile, EngineKind, SslMode};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// A command line tool that prints a file and notes its arguments.
fn mock_tool(dir: &Path, name: &str, answer: &str) {
    std::fs::write(dir.join(format!("{name}.out")), answer).unwrap();
    if cfg!(windows) {
        let script = format!("@echo off\r\necho %*>>\"%~dp0{name}.log\"\r\ntype \"%~dp0{name}.out\"\r\n");
        std::fs::write(dir.join(format!("{name}.cmd")), script).unwrap();
    } else {
        let script = format!("#!/bin/sh\nd=$(dirname \"$0\")\necho \"$@\" >>\"$d/{name}.log\"\ncat \"$d/{name}.out\"\n");
        let path = dir.join(name);
        std::fs::write(&path, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }
}

fn calls(dir: &Path, name: &str) -> Vec<String> {
    std::fs::read_to_string(dir.join(format!("{name}.log"))).unwrap_or_default().lines().map(str::to_string).collect()
}

/// A token endpoint: `answer(path, body)` gives status and JSON.
async fn mock_endpoint(answer: impl Fn(&str, &str) -> (u16, String) + Send + Sync + 'static) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let answer = Arc::new(answer);
    tokio::spawn(async move {
        loop {
            let (mut s, _) = listener.accept().await.unwrap();
            let answer = answer.clone();
            tokio::spawn(async move {
                let mut all = Vec::new();
                let mut buf = [0u8; 4096];
                loop {
                    let n = s.read(&mut buf).await.unwrap();
                    all.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&all).into_owned();
                    if let Some((head, body)) = text.split_once("\r\n\r\n") {
                        let length: usize = head.lines().find_map(|l| l.strip_prefix("Content-Length: ")).unwrap().parse().unwrap();
                        if body.len() >= length {
                            let path = head.split_whitespace().nth(1).unwrap();
                            let (status, json) = answer(path, body);
                            let reply = format!("HTTP/1.0 {status} x\r\nContent-Type: application/json\r\n\r\n{json}");
                            s.write_all(reply.as_bytes()).await.unwrap();
                            return;
                        }
                    }
                    if n == 0 {
                        return;
                    }
                }
            });
        }
    });
    url
}

fn profile(auth: AuthKind, engine: EngineKind, host: &str) -> ConnectionProfile {
    ConnectionProfile { auth, engine, host: host.into(), port: engine.default_port(), username: "app".into(), ..Default::default() }
}

async fn aws(dir: &Path) {
    let p = |name: &str| {
        let mut p = profile(AuthKind::AwsIam, EngineKind::MySql, "127.0.0.1");
        // Through a tunnel the token still names the real server.
        p.via_tunnel = Some(("db.abc.eu-west-1.rds.amazonaws.com".into(), 3306));
        p.auth_options.aws_profile = name.into();
        p
    };
    let token = auth::secret(&p("keys"), "").await.unwrap();
    assert!(token.starts_with("db.abc.eu-west-1.rds.amazonaws.com:3306/?Action=connect&DBUser=app&"), "{}", *token);
    assert!(token.contains("AKIDFIXTURE%2F") && token.contains("%2Feu-west-1%2Frds-db%2F") && !token.contains("fixture-secret"));
    assert_eq!(*auth::secret(&p("keys"), "").await.unwrap(), *token, "cached");
    assert!(calls(dir, "aws").is_empty(), "plain keys need no CLI");

    let token = auth::secret(&p("sso"), "").await.unwrap();
    assert!(token.contains("AKIDSSO") && token.contains("X-Amz-Security-Token=session-token"), "{}", *token);
    assert_eq!(calls(dir, "aws"), ["configure export-credentials --profile sso --format process"]);
    assert!(auth::secret(&p("x&calc"), "").await.is_err(), "a hostile profile name is not run");
}

async fn azure_cli(dir: &Path) {
    let pg = profile(AuthKind::EntraCli, EngineKind::Postgres, "x.postgres.database.azure.com");
    assert_eq!(auth::secret(&pg, "").await.unwrap().as_str(), "token-from-az");
    assert_eq!(auth::secret(&pg, "").await.unwrap().as_str(), "token-from-az");
    assert_eq!(calls(dir, "az").len(), 1, "cached until shortly before it expires");
    assert!(calls(dir, "az")[0].contains("--resource https://ossrdbms-aad.database.windows.net"));
    let mut ms = profile(AuthKind::EntraCli, EngineKind::SqlServer, "x.database.windows.net");
    ms.auth_options.entra_tenant = "contoso.onmicrosoft.com".into();
    auth::secret(&ms, "").await.unwrap();
    let last = calls(dir, "az").pop().unwrap();
    assert!(last.contains("https://database.windows.net/") && last.contains("--tenant contoso.onmicrosoft.com"), "{last}");
}

async fn google(dir: &Path) {
    let gcloud = profile(AuthKind::GoogleIam, EngineKind::MySql, "10.0.0.1");
    assert_eq!(auth::secret(&gcloud, "").await.unwrap().as_str(), "token-from-gcloud");
    assert_eq!(calls(dir, "gcloud"), ["sql generate-login-token"]);

    let pem = dir.join("key.pem");
    let made = std::process::Command::new("openssl")
        .args(["genpkey", "-algorithm", "RSA", "-pkeyopt", "rsa_keygen_bits:2048", "-out"])
        .arg(&pem)
        .output();
    if !made.is_ok_and(|o| o.status.success()) {
        eprintln!("skipped the service-account part: openssl is not available");
        return;
    }
    let pem = std::fs::read_to_string(pem).unwrap();
    let body: String = pem.lines().filter(|l| !l.starts_with("-----")).collect();
    let der = base64::engine::general_purpose::STANDARD.decode(body).unwrap();
    let public = ring::signature::RsaKeyPair::from_pkcs8(&der).unwrap().public().as_ref().to_vec();
    let url = mock_endpoint(move |_, body| {
        let jwt = body.rsplit_once("assertion=").unwrap().1;
        let (signed, signature) = jwt.rsplit_once('.').unwrap();
        let b64 = &base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let key = ring::signature::UnparsedPublicKey::new(&ring::signature::RSA_PKCS1_2048_8192_SHA256, &public);
        key.verify(signed.as_bytes(), &b64.decode(signature).unwrap()).expect("signed with the key");
        let claims = String::from_utf8(b64.decode(signed.split_once('.').unwrap().1).unwrap()).unwrap();
        assert!(claims.contains("sqlservice.login") && claims.contains("robot@example.iam"), "{claims}");
        (200, r#"{"access_token":"token-from-key","expires_in":3600}"#.into())
    })
    .await;
    let key_file = dir.join("key.json");
    let key = serde_json::json!({ "client_email": "robot@example.iam", "private_key": pem, "token_uri": format!("{url}/token") });
    std::fs::write(&key_file, key.to_string()).unwrap();
    let mut p = profile(AuthKind::GoogleIam, EngineKind::Postgres, "10.0.0.1");
    p.auth_options.google_key_file = key_file.display().to_string();
    assert_eq!(auth::secret(&p, "").await.unwrap().as_str(), "token-from-key");
}

async fn device_code() {
    let asked = Arc::new(AtomicUsize::new(0));
    let url = mock_endpoint(move |path, body| {
        if path.ends_with("/devicecode") {
            assert!(path.starts_with("/contoso/") && body.contains("client_id=my-app") && body.contains("offline_access"));
            let code = r#"{"user_code":"ABCD-1234","verification_uri":"https://example.invalid/device","device_code":"d1","interval":1,"expires_in":60}"#;
            (200, code.into())
        } else if body.contains("device_code=d1") {
            match asked.fetch_add(1, Ordering::SeqCst) {
                0 => (400, r#"{"error":"authorization_pending"}"#.into()),
                _ => (200, r#"{"access_token":"a0","refresh_token":"r1","expires_in":3600}"#.into()),
            }
        } else {
            assert!(body.contains("grant_type=refresh_token") && body.contains("refresh_token=r1"), "{body}");
            (200, r#"{"access_token":"token-by-code","expires_in":3600}"#.into())
        }
    })
    .await;
    std::env::set_var("AZURE_AUTHORITY_HOST", &url);
    let mut p = profile(AuthKind::EntraDevice, EngineKind::SqlServer, "x.database.windows.net");
    p.auth_options.entra_tenant = "contoso".into();
    p.auth_options.entra_client = "my-app".into();
    let err = auth::secret(&p, "").await.unwrap_err().to_string();
    assert!(err.contains("sign in with the device code"), "{err}");
    let code = azure::start_device_code(&p).await.unwrap();
    assert_eq!(code.user_code, "ABCD-1234");
    azure::finish_device_code(code).await.unwrap();
    assert!(azure::signed_in(&p));
    assert_eq!(auth::secret(&p, "").await.unwrap().as_str(), "token-by-code");
    cloud::forget();
    assert!(!azure::signed_in(&p), "locking forgets the sign-in");
}

async fn run(session: &Session, sql: &str) {
    let mut c = session.conn().await.unwrap();
    let out = c.execute_script(sql, &Default::default(), &Default::default(), |_, _| {}).await;
    for o in out {
        assert!(!format!("{o:?}").contains("Failed"), "{o:?}");
    }
}

/// A real server, a user whose password is what the mocked `az` prints.
async fn live(dir: &Path, variable: &str, create: &[&str], drop: &str) {
    let Ok(url) = std::env::var(variable) else {
        eprintln!("skipped: {variable} not set");
        return;
    };
    let (admin, password) = ConnectionProfile::from_url("admin", &url).unwrap();
    let admin = Session::connect(admin, password.as_deref()).await.expect(variable);
    let answer = |t: &str| format!(r#"{{"accessToken":"{t}","expires_on":9999999999}}"#);
    let token = format!("Sv1-{}-{}", uuid::Uuid::new_v4().simple(), "x".repeat(if variable.contains("MYSQL") { 60 } else { 900 }));
    mock_tool(dir, "az", &answer(&token));
    cloud::forget();
    run(&admin, drop).await;
    for sql in create {
        run(&admin, &sql.replace("{token}", &token)).await;
    }
    let mut p = admin.profile().clone();
    (p.username, p.auth, p.database) = ("sv_conn_token".into(), AuthKind::EntraCli, String::new());
    let session = Session::connect(p.clone(), None).await.expect("sign in with the token");
    assert!(session.info().tls && session.info().current_user.starts_with("sv_conn_token"), "{:?}", session.info());
    let mut tab = session.dedicated(0).await.unwrap();
    assert!(!tab.list_databases().await.unwrap().is_empty());
    session.conn().await.unwrap();
    drop_conn(tab);

    // The next token is used by new connections, also from the pool.
    let second = format!("Sv2-{}", uuid::Uuid::new_v4().simple());
    mock_tool(dir, "az", &answer(&second));
    for sql in create.iter().skip(1) {
        run(&admin, &sql.replace("{token}", &second)).await;
    }
    cloud::forget();
    session.dedicated(0).await.expect("the new token");
    let mut c = session.conn().await.expect("the pool follows the new token");
    assert!(!c.list_databases().await.unwrap().is_empty());
    drop_conn(c);
    session.disconnect().await;

    let mut plain = p.clone();
    plain.ssl_mode = SslMode::Disabled;
    assert!(Session::connect(plain, None).await.is_err(), "never without TLS");
    run(&admin, drop).await;
}

fn drop_conn<T>(c: T) {
    std::mem::drop(c);
}

#[tokio::test]
async fn tokens_from_fixtures_and_mocks() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    for v in ["AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY", "AWS_SESSION_TOKEN", "AWS_PROFILE", "AWS_REGION", "AWS_DEFAULT_REGION"] {
        std::env::remove_var(v);
    }
    std::fs::write(d.join("credentials"), "[keys]\naws_access_key_id = AKIDFIXTURE\naws_secret_access_key = fixture-secret\n").unwrap();
    std::fs::write(d.join("config"), "[profile sso]\nsso_session = x\n").unwrap();
    std::env::set_var("AWS_SHARED_CREDENTIALS_FILE", d.join("credentials"));
    std::env::set_var("AWS_CONFIG_FILE", d.join("config"));
    std::env::set_var("SQLVANTA_CLI_PATH", d);
    std::env::set_var("SQLVANTA_DATA_DIR", d);
    let sso = r#"{"Version":1,"AccessKeyId":"AKIDSSO","SecretAccessKey":"sso-secret","SessionToken":"session-token"}"#;
    mock_tool(d, "aws", sso);
    mock_tool(d, "az", r#"{"accessToken":"token-from-az","expires_on":9999999999}"#);
    mock_tool(d, "gcloud", "token-from-gcloud\n");

    aws(d).await;
    azure_cli(d).await;
    google(d).await;
    device_code().await;

    live(
        d,
        "SQLVANTA_TEST_TLS_POSTGRES_URL",
        &["CREATE ROLE sv_conn_token LOGIN", "ALTER ROLE sv_conn_token PASSWORD '{token}'"],
        "DROP ROLE IF EXISTS sv_conn_token",
    )
    .await;
    live(
        d,
        "SQLVANTA_TEST_MYSQL_URL",
        &["CREATE USER sv_conn_token IDENTIFIED BY 'unused-first-Pw1'", "ALTER USER sv_conn_token IDENTIFIED BY '{token}'"],
        "DROP USER IF EXISTS sv_conn_token",
    )
    .await;
}
