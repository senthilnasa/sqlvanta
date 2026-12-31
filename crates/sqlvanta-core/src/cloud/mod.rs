//! Short-lived sign-in tokens of cloud databases.
//!
//! A token is fetched for every new physical connection and kept in memory
//! until shortly before it expires. It is never written to disk or logged.

pub mod aws;
pub mod azure;
pub mod google;
pub(crate) mod http;
mod run;

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use zeroize::Zeroizing;

use crate::auth::AuthKind;
use crate::profile::ConnectionProfile;
use crate::{Error, Result};

/// A token is replaced this long before it expires.
const MARGIN: Duration = Duration::from_secs(5 * 60);

/// A token and how long it stays valid.
pub struct Token {
    pub value: Zeroizing<String>,
    pub lifetime: Duration,
}

type Cache = Mutex<HashMap<String, (Zeroizing<String>, Instant)>>;

fn cache() -> &'static Cache {
    static CACHE: OnceLock<Cache> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// Everything a token depends on.
fn key(profile: &ConnectionProfile) -> String {
    let (host, port) = profile.endpoint();
    let o = &profile.auth_options;
    format!(
        "{:?}|{:?}|{host}|{port}|{}|{}|{}|{}|{}|{}",
        profile.auth, profile.engine, profile.username, o.aws_profile, o.aws_region, o.entra_tenant, o.entra_client, o.google_key_file
    )
}

/// Forget every cached token and sign-in (the vault was locked).
pub fn forget() {
    cache().lock().unwrap().clear();
    azure::forget();
}

fn cached(key: &str) -> Option<Zeroizing<String>> {
    let map = cache().lock().unwrap();
    map.get(key).filter(|(_, until)| Instant::now() < *until).map(|(t, _)| t.clone())
}

/// The password of a new connection with a token sign-in method.
pub async fn token(profile: &ConnectionProfile) -> Result<Zeroizing<String>> {
    let key = key(profile);
    if let Some(t) = cached(&key) {
        return Ok(t);
    }
    let fetch = async {
        match profile.auth {
            AuthKind::AwsIam => aws::token(profile).await,
            AuthKind::EntraCli => azure::cli_token(profile).await,
            AuthKind::EntraDevice => azure::device_token(profile).await,
            AuthKind::GoogleIam => google::token(profile).await,
            _ => Err(Error::invalid("This sign-in method has no token")),
        }
    };
    let token = tokio::time::timeout(Duration::from_secs(60), fetch).await.map_err(|_| Error::Timeout("the token service".into()))??;
    // A token with less life than the margin is used once and not kept.
    if let Some(keep) = token.lifetime.checked_sub(MARGIN) {
        cache().lock().unwrap().insert(key, (token.value.clone(), Instant::now() + keep));
    }
    Ok(token.value)
}

/// The sign-in failed: the next connection asks for a new token.
pub fn discard(profile: &ConnectionProfile) {
    cache().lock().unwrap().remove(&key(profile));
}

fn failed(what: &str, why: impl std::fmt::Display) -> Error {
    Error::Config(format!("{what}: {why}"))
}
