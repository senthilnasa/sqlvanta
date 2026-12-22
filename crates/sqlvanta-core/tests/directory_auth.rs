//! LDAP and Kerberos sign-in against a throwaway PostgreSQL. Skipped unless:
//!   SQLVANTA_TEST_LDAP_URL      postgres URL of a role with `ldap` in pg_hba,
//!                               with its directory password; the server
//!                               offers TLS
//!   SQLVANTA_TEST_KERBEROS_URL  postgres URL (with `auth=kerberos`) of a role
//!                               with `gss` in pg_hba, when a ticket is there

use sqlvanta_core::auth::AuthKind;
use sqlvanta_core::engine::Session;
use sqlvanta_core::profile::{ConnectionProfile, SslMode};

fn target(variable: &str) -> Option<(ConnectionProfile, Option<String>)> {
    let Ok(url) = std::env::var(variable) else {
        eprintln!("skipped: {variable} not set");
        return None;
    };
    Some(ConnectionProfile::from_url("t", &url).unwrap())
}

#[tokio::test]
async fn ldap_password_only_inside_tls() {
    let Some((mut p, password)) = target("SQLVANTA_TEST_LDAP_URL") else { return };
    p.set_auth(AuthKind::Ldap);
    let report = Session::test(&p, password.as_deref()).await.expect("LDAP sign-in");
    assert!(report.info.tls, "the password travelled inside TLS");
    let err = Session::test(&p, Some("wrong")).await.unwrap_err().to_string();
    assert!(err.to_ascii_lowercase().contains("ldap") && !err.contains("wrong\""), "{err}");
    p.ssl_mode = SslMode::Disabled;
    let err = Session::test(&p, password.as_deref()).await.unwrap_err().to_string();
    assert!(err.contains("needs encryption"), "{err}");
}

#[tokio::test]
async fn kerberos_ticket_signs_in() {
    let Some((p, _)) = target("SQLVANTA_TEST_KERBEROS_URL") else { return };
    assert_eq!(p.auth_kind(), AuthKind::Kerberos);
    let session = Session::connect(p.clone(), None).await.expect("Kerberos sign-in");
    assert_eq!(session.info().current_user, p.username);
    assert!(session.info().tls);
    let mut tab = session.dedicated(30).await.expect("another ticket use");
    assert!(!tab.list_databases().await.unwrap().is_empty());

    let mut plain = p.clone();
    plain.ssl_mode = SslMode::Disabled;
    assert!(!Session::test(&plain, None).await.expect("without TLS").info.tls);

    let mut other = p.clone();
    other.auth_options.krb_service = "nosuchservice".into();
    let err = Session::test(&other, None).await.unwrap_err().to_string();
    assert!(err.contains("Kerberos"), "{err}");
}
