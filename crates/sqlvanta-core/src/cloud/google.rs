//! Google Cloud SQL IAM database authentication: a login token from `gcloud`,
//! or one obtained with a service-account key.

use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64URL;
use base64::Engine;
use ring::rand::SystemRandom;
use ring::signature::{RsaKeyPair, RSA_PKCS1_SHA256};
use serde_json::{json, Value};
use zeroize::Zeroizing;

use super::{failed, http, run, Token};
use crate::profile::ConnectionProfile;
use crate::Result;

/// A token that can only sign in to databases.
const SCOPE: &str = "https://www.googleapis.com/auth/sqlservice.login";

pub(super) async fn token(profile: &ConnectionProfile) -> Result<Token> {
    let file = profile.auth_options.google_key_file.trim();
    if file.is_empty() {
        // Not `print-access-token`: that token could do anything the account can.
        let out = run::output("gcloud", &["sql", "generate-login-token"]).await?;
        let value = Zeroizing::new(String::from_utf8_lossy(&out).trim().to_string());
        if value.is_empty() || value.contains(char::is_whitespace) {
            return Err(failed("`gcloud`", "it returned no token"));
        }
        // It does not say how long the token lives, so ask again soon.
        return Ok(Token { value, lifetime: Duration::from_secs(600) });
    }
    service_account(file).await
}

async fn service_account(file: &str) -> Result<Token> {
    let bad = |why: &str| failed("service-account key", why);
    let text = Zeroizing::new(std::fs::read_to_string(file).map_err(|e| failed("cannot read the service-account key", e))?);
    let key: Value = serde_json::from_str(&text).map_err(|_| bad("it is not a JSON key file"))?;
    let field = |k: &str| key.get(k).and_then(Value::as_str).ok_or_else(|| bad("it is not a service-account key file"));
    let (email, pem, url) = (field("client_email")?, field("private_key")?, field("token_uri")?);
    let der: String = pem.lines().filter(|l| !l.starts_with("-----")).collect();
    let der = Zeroizing::new(base64::engine::general_purpose::STANDARD.decode(der).map_err(|_| bad("the private key is damaged"))?);
    let pair = RsaKeyPair::from_pkcs8(&der).map_err(|_| bad("the private key is damaged"))?;
    let now = chrono::Utc::now().timestamp();
    let header = B64URL.encode(br#"{"alg":"RS256","typ":"JWT"}"#);
    let claims = json!({ "iss": email, "scope": SCOPE, "aud": url, "iat": now, "exp": now + 3600 });
    let signed = format!("{header}.{}", B64URL.encode(claims.to_string()));
    let mut signature = vec![0; pair.public().modulus_len()];
    pair.sign(&RSA_PKCS1_SHA256, &SystemRandom::new(), signed.as_bytes(), &mut signature).map_err(|_| bad("cannot sign with it"))?;
    let assertion = Zeroizing::new(format!("{signed}.{}", B64URL.encode(signature)));
    let body = http::form(&[("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"), ("assertion", &assertion)]);
    let (status, answer) = http::post(url, &body).await?;
    let v: Value = serde_json::from_slice(&answer).map_err(|_| failed("Google sign-in", "unreadable answer"))?;
    if status != 200 {
        let why = v.get("error_description").or_else(|| v.get("error")).and_then(Value::as_str).unwrap_or("refused");
        return Err(failed("Google sign-in", why));
    }
    let value = v.get("access_token").and_then(Value::as_str).ok_or_else(|| failed("Google sign-in", "no token was returned"))?;
    let lifetime = v.get("expires_in").and_then(Value::as_u64).unwrap_or(600);
    Ok(Token { value: Zeroizing::new(value.to_string()), lifetime: Duration::from_secs(lifetime) })
}
