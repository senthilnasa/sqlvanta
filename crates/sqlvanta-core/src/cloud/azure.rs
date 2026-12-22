//! Microsoft Entra ID tokens for Azure SQL, Azure Database for PostgreSQL and
//! Azure Database for MySQL.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use serde_json::Value;
use zeroize::Zeroizing;

use super::{failed, http, run, Token};
use crate::profile::{ConnectionProfile, EngineKind};
use crate::Result;

/// The resource a database token is for.
fn resource(engine: EngineKind) -> &'static str {
    match engine {
        EngineKind::SqlServer => "https://database.windows.net/",
        _ => "https://ossrdbms-aad.database.windows.net",
    }
}

fn scope(engine: EngineKind) -> String {
    format!("{}/.default offline_access", resource(engine).trim_end_matches('/'))
}

fn parse_json(body: &[u8]) -> Result<Value> {
    serde_json::from_slice(body).map_err(|_| failed("Microsoft sign-in", "unreadable answer"))
}

fn text(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).map(str::to_string)
}

/// A number that may come as a string.
fn number(v: &Value, key: &str) -> Option<u64> {
    v.get(key).and_then(|x| x.as_u64().or_else(|| x.as_str().and_then(|s| s.parse().ok())))
}

/// From `az account get-access-token`.
pub(super) async fn cli_token(profile: &ConnectionProfile) -> Result<Token> {
    let tenant = profile.auth_options.entra_tenant.trim();
    let mut args = vec!["account", "get-access-token", "--resource", resource(profile.engine), "--output", "json"];
    if !tenant.is_empty() {
        run::safe_arg(tenant, "Entra tenant")?;
        args.extend(["--tenant", tenant]);
    }
    let out = run::output("az", &args).await?;
    let v = parse_json(&out)?;
    let value = text(&v, "accessToken").ok_or_else(|| failed("`az`", "it returned no token"))?;
    // `expires_on` is in seconds since 1970; older versions only give a local
    // time, so those tokens are kept briefly.
    let lifetime = number(&v, "expires_on")
        .map(|at| Duration::from_secs(at.saturating_sub(chrono::Utc::now().timestamp().max(0) as u64)))
        .unwrap_or(Duration::from_secs(600));
    Ok(Token { value: Zeroizing::new(value), lifetime })
}

/// What the user has to do to finish a device-code sign-in.
pub struct DeviceCode {
    pub user_code: String,
    pub verification_url: String,
    device_code: Zeroizing<String>,
    interval: Duration,
    expires: Duration,
    token_url: String,
    client: String,
    key: String,
}

/// Refresh tokens of this run of the program, never stored.
fn refresh_tokens() -> &'static Mutex<HashMap<String, Zeroizing<String>>> {
    static TOKENS: OnceLock<Mutex<HashMap<String, Zeroizing<String>>>> = OnceLock::new();
    TOKENS.get_or_init(Default::default)
}

pub(super) fn forget() {
    refresh_tokens().lock().unwrap().clear();
}

/// The sign-in host; `AZURE_AUTHORITY_HOST` is the Azure SDKs' variable for
/// other clouds.
fn authority(profile: &ConnectionProfile) -> Result<String> {
    let host = std::env::var("AZURE_AUTHORITY_HOST").ok().filter(|h| !h.is_empty());
    let host = host.unwrap_or_else(|| "https://login.microsoftonline.com".into());
    let tenant = profile.auth_options.entra_tenant.trim();
    let tenant = if tenant.is_empty() { "organizations" } else { tenant };
    if !tenant.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.') {
        return Err(failed("Entra tenant", "use the directory id or a domain name"));
    }
    Ok(format!("{}/{tenant}/oauth2/v2.0", host.trim_end_matches('/')))
}

fn session_key(profile: &ConnectionProfile) -> Result<String> {
    Ok(format!("{}|{}|{}", authority(profile)?, profile.auth_options.entra_client.trim(), resource(profile.engine)))
}

/// Whether a device-code sign-in is still usable without asking again.
pub fn signed_in(profile: &ConnectionProfile) -> bool {
    session_key(profile).is_ok_and(|k| refresh_tokens().lock().unwrap().contains_key(&k))
}

fn refusal(v: &Value) -> String {
    let long = text(v, "error_description").or_else(|| text(v, "error")).unwrap_or_else(|| "refused".into());
    long.lines().next().unwrap_or_default().to_string()
}

/// Ask for a code to show to the user.
pub async fn start_device_code(profile: &ConnectionProfile) -> Result<DeviceCode> {
    let base = authority(profile)?;
    let client = profile.auth_options.entra_client.trim().to_string();
    let body = http::form(&[("client_id", &client), ("scope", &scope(profile.engine))]);
    let (status, answer) = http::post(&format!("{base}/devicecode"), &body).await?;
    let v = parse_json(&answer)?;
    if status != 200 {
        return Err(failed("Microsoft sign-in", refusal(&v)));
    }
    let need = |k: &str| text(&v, k).ok_or_else(|| failed("Microsoft sign-in", "unexpected answer"));
    Ok(DeviceCode {
        user_code: need("user_code")?,
        verification_url: need("verification_uri")?,
        device_code: Zeroizing::new(need("device_code")?),
        interval: Duration::from_secs(number(&v, "interval").unwrap_or(5).clamp(1, 60)),
        expires: Duration::from_secs(number(&v, "expires_in").unwrap_or(900).min(3600)),
        token_url: format!("{base}/token"),
        client,
        key: session_key(profile)?,
    })
}

/// Wait until the user has signed in.
pub async fn finish_device_code(code: DeviceCode) -> Result<()> {
    let started = std::time::Instant::now();
    let mut interval = code.interval;
    let body = http::form(&[
        ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
        ("client_id", &code.client),
        ("device_code", &code.device_code),
    ]);
    while started.elapsed() < code.expires {
        tokio::time::sleep(interval).await;
        let (status, answer) = http::post(&code.token_url, &body).await?;
        let v = parse_json(&answer)?;
        if status == 200 {
            let refresh = text(&v, "refresh_token").ok_or_else(|| failed("Microsoft sign-in", "no refresh token was returned"))?;
            refresh_tokens().lock().unwrap().insert(code.key, Zeroizing::new(refresh));
            return Ok(());
        }
        match text(&v, "error").as_deref() {
            Some("authorization_pending") => {}
            Some("slow_down") => interval += Duration::from_secs(5),
            _ => return Err(failed("Microsoft sign-in", refusal(&v))),
        }
    }
    Err(failed("Microsoft sign-in", "the code expired"))
}

pub(super) async fn device_token(profile: &ConnectionProfile) -> Result<Token> {
    let key = session_key(profile)?;
    let refresh = refresh_tokens().lock().unwrap().get(&key).cloned();
    let Some(refresh) = refresh else {
        return Err(failed("Microsoft sign-in", "sign in with the device code first (Server page of the connection)"));
    };
    let body = http::form(&[
        ("grant_type", "refresh_token"),
        ("client_id", profile.auth_options.entra_client.trim()),
        ("refresh_token", &refresh),
        ("scope", &scope(profile.engine)),
    ]);
    let (status, answer) = http::post(&format!("{}/token", authority(profile)?), &body).await?;
    let v = parse_json(&answer)?;
    if status != 200 {
        refresh_tokens().lock().unwrap().remove(&key);
        return Err(failed("Microsoft sign-in has expired, sign in again", refusal(&v)));
    }
    if let Some(next) = text(&v, "refresh_token") {
        refresh_tokens().lock().unwrap().insert(key, Zeroizing::new(next));
    }
    let value = text(&v, "access_token").ok_or_else(|| failed("Microsoft sign-in", "no token was returned"))?;
    Ok(Token { value: Zeroizing::new(value), lifetime: Duration::from_secs(number(&v, "expires_in").unwrap_or(600)) })
}
