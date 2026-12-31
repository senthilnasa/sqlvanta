//! "Continue with ChatGPT": the user allows SQLvanta, in their own browser,
//! to use their ChatGPT plan. OAuth with PKCE as OpenAI describes it for
//! open-source apps (developers.openai.com/siwc/token-sharing-open-source).
//!
//! SQLvanta never sees the password. What it gets is kept in the vault.

use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64URL;
use base64::Engine as _;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use zeroize::{Zeroize, Zeroizing};

use super::{http, AssistError};
use crate::cloud::http as forms;

/// Where people see and limit what apps use of their plan.
pub const USAGE_URL: &str = "https://chatgpt.com/settings/usage";
pub const API_URL: &str = "https://api.openai.com/v1";
/// The name of the vault entry.
pub const VAULT_ENTRY: &str = "assistant:chatgpt";

const ISSUER: &str = "https://auth.openai.com";
/// First-time registration; the answer names the client to use from then on.
const NEW_CLIENT: &str = "dynamic_agent_client";
const PLAN_SCOPE: &str = "chatgpt.tokens.use.direct";
const SCOPES: &str = "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
const CALLBACK: &str = "/auth/callback";
/// Longest wait for the user to finish in the browser.
const SIGN_IN_TIME: Duration = Duration::from_secs(600);
const ASK: Duration = Duration::from_secs(30);
/// Renewed this long before it expires.
const EARLY: i64 = 300;
/// How far this computer's clock may be off.
const LEEWAY: i64 = 300;
const MAX_BODY: usize = 1024 * 1024;
const MAX_REQUEST: usize = 16 * 1024;

/// A signed-in (or signed-out, but remembered) ChatGPT account.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    #[serde(default)]
    pub email: String,
    #[serde(default)]
    subject: String,
    /// Issued to this user and workspace; not a secret.
    #[serde(default)]
    client_id: String,
    /// Names this computer to OpenAI; random, says nothing about it.
    #[serde(default)]
    host_id: String,
    #[serde(default)]
    id_token: String,
    #[serde(default)]
    access_token: String,
    #[serde(default)]
    refresh_token: String,
    /// Unix seconds.
    #[serde(default)]
    expires_at: i64,
    #[serde(default)]
    saved_at: i64,
}

impl Drop for Account {
    fn drop(&mut self) {
        self.id_token.zeroize();
        self.access_token.zeroize();
        self.refresh_token.zeroize();
    }
}

impl std::fmt::Debug for Account {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Account").field("signed_in", &self.signed_in()).finish_non_exhaustive()
    }
}

impl Account {
    /// What the vault holds.
    pub fn read(saved: &str) -> Option<Self> {
        serde_json::from_str(saved).ok()
    }

    pub fn saved(&self) -> Zeroizing<String> {
        Zeroizing::new(serde_json::to_string(self).unwrap_or_default())
    }

    pub fn signed_in(&self) -> bool {
        !self.refresh_token.is_empty() || !self.access_token.is_empty()
    }

    /// Whether `other` is the same registration.
    pub fn is_same(&self, other: &Self) -> bool {
        self.client_id == other.client_id && self.subject == other.subject
    }

    /// Without its tokens, so that signing in again needs no new registration.
    fn remembered(&self) -> Self {
        let mut out = Self::default();
        out.email.clone_from(&self.email);
        out.subject.clone_from(&self.subject);
        out.client_id.clone_from(&self.client_id);
        out.host_id.clone_from(&self.host_id);
        out
    }
}

/// The addresses, which only tests change.
#[derive(Clone)]
struct Service {
    issuer: String,
    authorize: String,
    token: String,
    revoke: String,
    keys: String,
}

impl Service {
    fn openai() -> Self {
        let at = |path: &str| format!("{ISSUER}{path}");
        Self {
            issuer: ISSUER.into(),
            authorize: at("/api/accounts/authorize"),
            token: at("/api/accounts/oauth/token"),
            revoke: at("/api/accounts/oauth/revoke"),
            keys: at("/.well-known/jwks.json"),
        }
    }
}

fn failed(why: impl std::fmt::Display) -> AssistError {
    AssistError::Invalid(format!("The ChatGPT sign-in did not work: {why}"))
}

fn random() -> String {
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    B64URL.encode(bytes)
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// Sign in, in the user's browser: `open` gets the address to open there.
/// `known` is the account to sign in to again; `None` registers a new one.
pub async fn sign_in(known: Option<Account>, open: impl FnOnce(String) + Send) -> Result<Account, AssistError> {
    sign_in_at(&Service::openai(), known, open).await
}

async fn sign_in_at(service: &Service, known: Option<Account>, open: impl FnOnce(String) + Send) -> Result<Account, AssistError> {
    let known = known.filter(|k| !k.client_id.is_empty());
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.map_err(|e| failed(format!("cannot open a local port: {e}")))?;
    let port = listener.local_addr().map_err(failed)?.port();
    let redirect = format!("http://127.0.0.1:{port}{CALLBACK}");
    let (state, nonce, verifier) = (random(), random(), Zeroizing::new(random()));
    let challenge = B64URL.encode(ring::digest::digest(&ring::digest::SHA256, verifier.as_bytes()));
    let host_id = match &known {
        Some(k) if !k.host_id.is_empty() => k.host_id.clone(),
        _ => format!("urn:uuid:{}", uuid::Uuid::new_v4()),
    };
    let client = known.as_ref().map_or(NEW_CLIENT, |k| k.client_id.as_str());
    let mut query = vec![
        ("client_id", client),
        ("ext_agent_host_id", &host_id),
        ("response_type", "code"),
        ("redirect_uri", &redirect),
        ("scope", SCOPES),
        ("resource", API_URL),
        ("state", &state),
        ("nonce", &nonce),
        ("code_challenge_method", "S256"),
        ("code_challenge", &challenge),
    ];
    match &known {
        None => query.push(("agent_name_hint", "SQLvanta")),
        Some(k) => {
            for (name, value) in [("login_hint", &k.email), ("id_token_hint", &k.id_token)] {
                if !value.is_empty() {
                    query.push((name, value));
                }
            }
        }
    }
    open(format!("{}?{}", service.authorize, *forms::form(&query)));

    let back = tokio::time::timeout(SIGN_IN_TIME, callback(&listener, &state))
        .await
        .map_err(|_| failed("nobody finished it in the browser within 10 minutes"))??;
    drop(listener);
    let issued = match (&known, back.client_id) {
        (Some(k), Some(other)) if other != k.client_id => return Err(failed("the answer is for another registration")),
        (Some(k), _) => k.client_id.clone(),
        (None, Some(id)) if !id.is_empty() && id != NEW_CLIENT => id,
        (None, _) => return Err(failed("no registration was returned")),
    };
    let form = forms::form(&[
        ("grant_type", "authorization_code"),
        ("client_id", &issued),
        ("code", &back.code),
        ("code_verifier", &verifier),
        ("redirect_uri", &redirect),
        ("resource", API_URL),
    ]);
    let answer = match ask_token(&service.token, &form).await? {
        Ok(a) => a,
        Err(why) => return Err(failed(why)),
    };
    let id_token = answer.id_token.as_deref().ok_or_else(|| failed("no identity was returned"))?;
    let keys = read_json(&service.keys).await?;
    let who = verify(id_token, &keys, &service.issuer, &issued, &nonce, now())?;
    if known.as_ref().is_some_and(|k| !k.subject.is_empty() && k.subject != who.subject) {
        return Err(failed("that is another ChatGPT account. Use “Use another account” for it"));
    }
    if !answer.scope.split_whitespace().any(|s| s == PLAN_SCOPE) {
        return Err(failed("SQLvanta was not allowed to use your ChatGPT plan. Try again and allow it, or use an API key"));
    }
    let mut account = Account::default();
    (account.email, account.subject, account.client_id, account.host_id) = (who.email, who.subject, issued, host_id);
    answer.put_into(&mut account);
    Ok(account)
}

struct Back {
    code: Zeroizing<String>,
    client_id: Option<String>,
}

/// Wait for the browser to come back. Anything that does not know `state`
/// did not come from this sign-in and does not end it.
async fn callback(listener: &TcpListener, state: &str) -> Result<Back, AssistError> {
    loop {
        let (mut stream, _) = listener.accept().await.map_err(failed)?;
        // A connection that says nothing must not hold up the real one.
        let Ok(Some(query)) = tokio::time::timeout(Duration::from_secs(5), read_callback(&mut stream)).await else {
            reply(&mut stream, "404 Not Found", "Nothing here", "").await;
            continue;
        };
        let get = |name: &str| query.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone());
        if get("state").as_deref() != Some(state) {
            reply(&mut stream, "400 Bad Request", "This sign-in is not known", "Start it again in SQLvanta.").await;
            continue;
        }
        if let Some(error) = get("error") {
            reply(&mut stream, "200 OK", "Not signed in", "You can close this page and go back to SQLvanta.").await;
            return Err(match error.as_str() {
                "access_denied" => failed("it was declined in the browser"),
                other => failed(other.chars().filter(|c| !c.is_control()).take(100).collect::<String>()),
            });
        }
        let Some(code) = get("code").filter(|c| !c.is_empty()) else {
            reply(&mut stream, "400 Bad Request", "Not signed in", "Start it again in SQLvanta.").await;
            return Err(failed("the browser brought no code"));
        };
        reply(&mut stream, "200 OK", "SQLvanta is connected to ChatGPT", "You can close this page and go back to SQLvanta.").await;
        return Ok(Back { code: Zeroizing::new(code), client_id: get("client_id") });
    }
}

/// The query of a `GET` of the callback address.
async fn read_callback(stream: &mut TcpStream) -> Option<Vec<(String, String)>> {
    let mut got = Zeroizing::new(Vec::new());
    while !got.windows(4).any(|w| w == b"\r\n\r\n") {
        let mut buf = [0u8; 2048];
        let n = stream.read(&mut buf).await.ok()?;
        if n == 0 || got.len() + n > MAX_REQUEST {
            return None;
        }
        got.extend_from_slice(&buf[..n]);
    }
    let text = std::str::from_utf8(&got).ok()?;
    let target = text.lines().next()?.strip_prefix("GET ")?.split(' ').next()?;
    let query = target.strip_prefix(CALLBACK)?.strip_prefix('?')?;
    query.split('&').map(|pair| pair.split_once('=').unwrap_or((pair, ""))).map(|(k, v)| Some((decode(k)?, decode(v)?))).collect()
}

/// Undo the encoding of a form value.
fn decode(text: &str) -> Option<String> {
    let mut out = Vec::with_capacity(text.len());
    let mut bytes = text.bytes();
    while let Some(b) = bytes.next() {
        out.push(match b {
            b'+' => b' ',
            b'%' => {
                let digit = |b: Option<u8>| (b? as char).to_digit(16);
                (digit(bytes.next())? * 16 + digit(bytes.next())?) as u8
            }
            b => b,
        });
    }
    String::from_utf8(out).ok()
}

/// A page of fixed text: nothing from the request is repeated in it.
async fn reply(stream: &mut TcpStream, status: &str, title: &str, text: &str) {
    let page = format!(
        "<!doctype html><html lang=\"en\"><meta charset=\"utf-8\"><title>SQLvanta</title>\
         <body style=\"font:16px system-ui,sans-serif;text-align:center;margin-top:18vh\"><h1 style=\"font-size:22px\">{title}</h1><p>{text}</p>"
    );
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n\
         Referrer-Policy: no-referrer\r\nX-Content-Type-Options: nosniff\r\n\
         Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'\r\n\r\n",
        page.len()
    );
    let send = async {
        stream.write_all(head.as_bytes()).await?;
        stream.write_all(page.as_bytes()).await?;
        stream.shutdown().await
    };
    let _ = tokio::time::timeout(Duration::from_secs(5), send).await;
}

#[derive(Deserialize)]
struct Tokens {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    id_token: Option<String>,
    #[serde(default)]
    scope: String,
    #[serde(default)]
    expires_in: i64,
}

impl Drop for Tokens {
    fn drop(&mut self) {
        self.access_token.zeroize();
        self.refresh_token.zeroize();
        self.id_token.zeroize();
    }
}

impl Tokens {
    fn put_into(&self, account: &mut Account) {
        account.access_token.zeroize();
        account.access_token.clone_from(&self.access_token);
        if let Some(t) = &self.refresh_token {
            account.refresh_token.zeroize();
            account.refresh_token.clone_from(t);
        }
        if let Some(t) = &self.id_token {
            account.id_token.zeroize();
            account.id_token.clone_from(t);
        }
        account.saved_at = now();
        // An hour is what OpenAI gives; a missing or odd value is asked again.
        account.expires_at = account.saved_at + self.expires_in.clamp(0, 24 * 3600);
    }
}

/// Status and body of a form sent to one of OpenAI's sign-in addresses.
async fn send_form(address: &str, form: &str) -> Result<(u16, Zeroizing<Vec<u8>>), AssistError> {
    let url = http::Url::parse(address)?;
    let work = async { read_all(http::post_form(&url, form.as_bytes(), ASK).await?).await };
    tokio::time::timeout(ASK, work).await.map_err(|_| AssistError::Timeout(url.authority()))?
}

async fn read_all(mut response: http::Response) -> Result<(u16, Zeroizing<Vec<u8>>), AssistError> {
    let mut out = Zeroizing::new(Vec::new());
    while let Some(piece) = response.chunk().await? {
        out.extend_from_slice(&piece);
        if out.len() > MAX_BODY {
            return Err(AssistError::Protocol("the response is too long".into()));
        }
    }
    Ok((response.status, out))
}

async fn read_json(address: &str) -> Result<Value, AssistError> {
    let url = http::Url::parse(address)?;
    let work = async { read_all(http::get(&url, "", &[], ASK).await?).await };
    let (status, body) = tokio::time::timeout(ASK, work).await.map_err(|_| AssistError::Timeout(url.authority()))??;
    if status != 200 {
        return Err(AssistError::Server { status, message: "OpenAI's signing keys could not be read".into() });
    }
    serde_json::from_slice(&body).map_err(|e| AssistError::Protocol(e.to_string()))
}

/// Tokens, or the code with which they were refused. `Err` when the server
/// could not be asked: the tokens at hand may still be good.
async fn ask_token(address: &str, form: &Zeroizing<String>) -> Result<Result<Tokens, String>, AssistError> {
    let (status, body) = send_form(address, form).await?;
    if status == 200 {
        return serde_json::from_slice(&body).map(Ok).map_err(|_| failed("the answer could not be read"));
    }
    if status >= 500 || status == 429 {
        return Err(AssistError::Overloaded(format!("OpenAI sign-in, error {status}")));
    }
    let v: Value = serde_json::from_slice(&body).unwrap_or_default();
    let code = v["error"].as_str().or(v["error"]["code"].as_str()).unwrap_or("refused");
    Ok(Err(code.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '_').take(60).collect()))
}

struct Identity {
    subject: String,
    email: String,
}

/// Check the identity token: OpenAI's signature, that it is for this client
/// and this very sign-in, and still valid.
fn verify(token: &str, keys: &Value, issuer: &str, client: &str, nonce: &str, now: i64) -> Result<Identity, AssistError> {
    let bad = |why: &str| failed(format!("the identity could not be checked ({why})"));
    let part = |s: &str| B64URL.decode(s).map_err(|_| bad("unreadable"));
    let json = |s: &str| serde_json::from_slice::<Value>(&part(s)?).map_err(|_| bad("unreadable"));
    let (signed, signature) = token.rsplit_once('.').ok_or_else(|| bad("unreadable"))?;
    let (head, claims) = signed.split_once('.').ok_or_else(|| bad("unreadable"))?;
    let head = json(head)?;
    if head["alg"] != "RS256" {
        return Err(bad("unexpected signature type"));
    }
    let kid = head["kid"].as_str().ok_or_else(|| bad("no key named"))?;
    let key = keys["keys"].as_array().into_iter().flatten().find(|k| k["kid"] == kid && k["kty"] == "RSA");
    let key = key.ok_or_else(|| bad("unknown key"))?;
    let number = |name: &str| part(key[name].as_str().unwrap_or_default());
    let public = ring::signature::RsaPublicKeyComponents { n: number("n")?, e: number("e")? };
    public
        .verify(&ring::signature::RSA_PKCS1_2048_8192_SHA256, signed.as_bytes(), &part(signature)?)
        .map_err(|_| bad("wrong signature"))?;
    let claims = json(claims)?;
    let for_us = match &claims["aud"] {
        Value::String(a) => a == client,
        Value::Array(all) => all.iter().any(|a| a == client) && (all.len() == 1 || claims["azp"] == client),
        _ => false,
    };
    if claims["iss"] != issuer || !for_us {
        return Err(bad("it is not for SQLvanta"));
    }
    if claims["nonce"] != nonce {
        return Err(bad("it is not from this sign-in"));
    }
    if claims["exp"].as_i64().is_none_or(|t| t + LEEWAY < now) {
        return Err(bad("it has expired; check this computer's clock"));
    }
    let subject = claims["sub"].as_str().filter(|s| !s.is_empty()).ok_or_else(|| bad("no account"))?;
    let email: String = claims["email"].as_str().unwrap_or_default().chars().filter(|c| !c.is_control()).take(200).collect();
    Ok(Identity { subject: subject.into(), email })
}

/// The newest tokens this program has. A refresh token works once, so only
/// one request at a time may renew them, and the others use the outcome.
static LATEST: tokio::sync::Mutex<Option<Account>> = tokio::sync::Mutex::const_new(None);

/// The access token for a request, renewed when it is about to expire.
/// `renewed` gets the account to save when it was.
pub async fn token(saved: &str, renewed: impl FnOnce(Account)) -> Result<Zeroizing<String>, AssistError> {
    token_at(&Service::openai(), &LATEST, saved, renewed).await
}

async fn token_at(
    service: &Service,
    latest: &tokio::sync::Mutex<Option<Account>>,
    saved: &str,
    renewed: impl FnOnce(Account),
) -> Result<Zeroizing<String>, AssistError> {
    let mut account = Account::read(saved).filter(Account::signed_in).ok_or(AssistError::NoSignIn)?;
    let mut latest = latest.lock().await;
    if let Some(l) = latest.as_ref().filter(|l| l.is_same(&account) && l.saved_at > account.saved_at) {
        account = l.clone();
    }
    if account.expires_at - EARLY <= now() {
        let form = forms::form(&[
            ("grant_type", "refresh_token"),
            ("client_id", &account.client_id),
            ("refresh_token", &account.refresh_token),
            ("resource", API_URL),
        ]);
        match ask_token(&service.token, &form).await? {
            Ok(t) => t.put_into(&mut account),
            Err(why) => return Err(AssistError::SignInEnded(why)),
        }
        // Clocks that differ must not make "newer" look older.
        account.saved_at = account.saved_at.max(latest.as_ref().map_or(0, |l| l.saved_at + 1));
        *latest = Some(account.clone());
        renewed(account.clone());
    }
    Ok(Zeroizing::new(account.access_token.clone()))
}

/// Sign out. Returns what to remember, and whether OpenAI confirmed that the
/// tokens are worthless now.
pub async fn sign_out(account: Account) -> (Account, bool) {
    sign_out_at(&Service::openai(), &LATEST, account).await
}

async fn sign_out_at(service: &Service, latest: &tokio::sync::Mutex<Option<Account>>, account: Account) -> (Account, bool) {
    let mut latest = latest.lock().await;
    let newest = latest.take().filter(|l| l.is_same(&account) && l.saved_at > account.saved_at).unwrap_or(account);
    let form = forms::form(&[("token", &newest.refresh_token), ("token_type_hint", "refresh_token"), ("client_id", &newest.client_id)]);
    let mut revoked = false;
    for wait in [0, 1, 3] {
        tokio::time::sleep(Duration::from_secs(wait)).await;
        match send_form(&service.revoke, &form).await {
            Ok((200, _)) => {
                revoked = true;
                break;
            }
            // Refused: asking again changes nothing.
            Ok((status, _)) if status < 500 => break,
            _ => {}
        }
    }
    (newest.remembered(), revoked)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::{KeyPair, RsaKeyPair};
    use serde_json::json;
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    /// A throwaway key; `None` where OpenSSL is not installed.
    fn key() -> Option<RsaKeyPair> {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("key.pem");
        let made = std::process::Command::new("openssl")
            .args(["genpkey", "-algorithm", "RSA", "-pkeyopt", "rsa_keygen_bits:2048", "-out"])
            .arg(&file)
            .output();
        if !made.is_ok_and(|o| o.status.success()) {
            eprintln!("skipped: openssl is not available");
            return None;
        }
        let pem = std::fs::read_to_string(file).unwrap();
        let der: String = pem.lines().filter(|l| !l.starts_with("-----")).collect();
        let der = base64::engine::general_purpose::STANDARD.decode(der).unwrap();
        Some(RsaKeyPair::from_pkcs8(&der).unwrap())
    }

    fn keys(pair: &RsaKeyPair) -> Value {
        let public = ring::signature::RsaPublicKeyComponents::<Vec<u8>>::from(pair.public_key());
        json!({"keys": [{"kty": "RSA", "kid": "k1", "n": B64URL.encode(public.n), "e": B64URL.encode(public.e)}]})
    }

    fn sign(pair: &RsaKeyPair, head: Value, claims: Value) -> String {
        let signed = format!("{}.{}", B64URL.encode(head.to_string()), B64URL.encode(claims.to_string()));
        let mut signature = vec![0; pair.public().modulus_len()];
        let random = ring::rand::SystemRandom::new();
        pair.sign(&ring::signature::RSA_PKCS1_SHA256, &random, signed.as_bytes(), &mut signature).unwrap();
        format!("{signed}.{}", B64URL.encode(signature))
    }

    #[test]
    fn only_a_genuine_identity_is_accepted() {
        let (Some(pair), Some(other)) = (key(), key()) else { return };
        let head = json!({"alg": "RS256", "kid": "k1"});
        let good = json!({"iss": ISSUER, "aud": "app1", "nonce": "n", "exp": 2000, "sub": "s", "email": "a@example.com"});
        let check = |token: &str, now: i64| verify(token, &keys(&pair), ISSUER, "app1", "n", now);
        let token = sign(&pair, head.clone(), good.clone());
        let who = check(&token, 1000).unwrap();
        assert_eq!((who.subject.as_str(), who.email.as_str()), ("s", "a@example.com"));
        assert!(check(&token, 3000).is_err(), "expired");
        assert!(check(&sign(&other, head.clone(), good.clone()), 1000).is_err(), "signed by somebody else");
        for (field, value) in [
            ("iss", json!("https://evil.example")),
            ("aud", json!("app2")),
            ("aud", json!(["app1", "app2"])),
            ("aud", json!([])),
            ("nonce", json!("other")),
            ("nonce", Value::Null),
            ("exp", Value::Null),
            ("sub", json!("")),
        ] {
            let mut claims = good.clone();
            claims[field] = value.clone();
            assert!(check(&sign(&pair, head.clone(), claims), 1000).is_err(), "{field} = {value}");
        }
        for bad in [json!({"alg": "none", "kid": "k1"}), json!({"alg": "HS256", "kid": "k1"}), json!({"alg": "RS256", "kid": "k2"})] {
            assert!(check(&sign(&pair, bad.clone(), good.clone()), 1000).is_err(), "{bad}");
        }
        let (signed, _) = token.rsplit_once('.').unwrap();
        for broken in [format!("{signed}."), signed.to_string(), String::new(), "a.b.c".into()] {
            assert!(check(&broken, 1000).is_err(), "{broken}");
        }
        // Other claims under the same signature.
        let forged = token.split('.').collect::<Vec<_>>();
        let claims = B64URL.encode(good.to_string().replace("a@example.com", "b@example.com"));
        assert!(check(&format!("{}.{claims}.{}", forged[0], forged[2]), 1000).is_err());
    }

    type Answers = Arc<Mutex<VecDeque<(u16, Value)>>>;

    /// A sign-in service whose answers can be set, and the forms it got.
    async fn mock(answers: Answers) -> (Service, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut got = Vec::new();
                loop {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    got.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&got);
                    let done = text.split_once("\r\n\r\n").is_some_and(|(head, body)| {
                        let length = head.lines().find_map(|l| l.strip_prefix("Content-Length: ")).and_then(|v| v.parse().ok());
                        body.len() >= length.unwrap_or(0)
                    });
                    if done || n == 0 {
                        break;
                    }
                }
                log.lock().unwrap().push(String::from_utf8_lossy(&got).into_owned());
                let (status, body) = answers.lock().unwrap().pop_front().unwrap_or((500, json!({})));
                let body = body.to_string();
                let head = format!("HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n", body.len());
                let _ = sock.write_all(format!("{head}{body}").as_bytes()).await;
            }
        });
        let service = Service {
            issuer: ISSUER.into(),
            authorize: format!("{at}/authorize"),
            token: format!("{at}/token"),
            revoke: format!("{at}/revoke"),
            keys: format!("{at}/keys"),
        };
        (service, seen)
    }

    fn parameters(url: &str) -> std::collections::HashMap<String, String> {
        let query = url.split_once('?').unwrap().1;
        query.split('&').map(|p| p.split_once('=').unwrap()).map(|(k, v)| (k.into(), decode(v).unwrap())).collect()
    }

    /// What the browser does: open an address and return the page.
    async fn browse(redirect: &str, query: &str) -> String {
        let (host, path) = redirect.strip_prefix("http://").unwrap().split_once('/').unwrap();
        let mut sock = TcpStream::connect(host).await.unwrap();
        sock.write_all(format!("GET /{path}?{query} HTTP/1.1\r\nHost: {host}\r\n\r\n").as_bytes()).await.unwrap();
        let mut page = String::new();
        let _ = sock.read_to_string(&mut page).await;
        page
    }

    async fn whole_sign_in(scope: &str, known: Option<Account>) -> Option<(Result<Account, AssistError>, Vec<String>, String)> {
        let pair = key()?;
        let answers = Answers::default();
        let (service, seen) = mock(answers.clone()).await;
        let (tell, told) = tokio::sync::oneshot::channel();
        let again = known.is_some();
        let task = tokio::spawn({
            let service = service.clone();
            async move { sign_in_at(&service, known, move |url| tell.send(url).unwrap()).await }
        });
        let url = told.await.unwrap();
        let p = parameters(&url);
        let claims =
            json!({"iss": ISSUER, "aud": "oaiapp_1", "nonce": p["nonce"], "exp": now() + 600, "sub": "s1", "email": "a@example.com"});
        let id_token = sign(&pair, json!({"alg": "RS256", "kid": "k1"}), claims);
        let tokens = json!({"access_token": "at1", "refresh_token": "rt1", "id_token": id_token, "scope": scope, "expires_in": 3600});
        answers.lock().unwrap().extend([(200, tokens), (200, keys(&pair))]);
        // Others on this computer cannot end or take over the sign-in.
        let redirect = &p["redirect_uri"];
        assert!(browse(redirect, "code=evil&state=wrong&client_id=x").await.contains("400 Bad Request"));
        assert!(browse(redirect, "error=access_denied").await.contains("400 Bad Request"));
        assert!(browse(&redirect.replace(CALLBACK, "/other"), "code=evil").await.contains("404"));
        let client = if again { "" } else { "&client_id=oaiapp_1" };
        let page = browse(redirect, &format!("code=c%2B1&state={}{client}", p["state"])).await;
        assert!(page.contains("is connected") && !page.contains("c+1"));
        let result = task.await.unwrap();
        let seen = seen.lock().unwrap().clone();
        Some((result, seen, url))
    }

    #[tokio::test]
    async fn signing_in_from_the_browser() {
        let Some((account, seen, url)) = whole_sign_in(SCOPES, None).await else { return };
        let account = account.unwrap();
        let p = parameters(&url);
        assert_eq!((p["client_id"].as_str(), p["agent_name_hint"].as_str()), (NEW_CLIENT, "SQLvanta"));
        assert!(p["redirect_uri"].starts_with("http://127.0.0.1:") && p["ext_agent_host_id"].starts_with("urn:uuid:"));
        let form = parameters(&format!("?{}", seen[0].split_once("\r\n\r\n").unwrap().1));
        assert_eq!((form["code"].as_str(), form["client_id"].as_str()), ("c+1", "oaiapp_1"));
        let challenge = B64URL.encode(ring::digest::digest(&ring::digest::SHA256, form["code_verifier"].as_bytes()));
        assert_eq!(p["code_challenge"], challenge);
        assert!(!url.contains(&form["code_verifier"]));
        assert_eq!((account.email.as_str(), account.access_token.as_str()), ("a@example.com", "at1"));
        assert_eq!(Account::read(&account.saved()).unwrap(), account);
        assert!(!format!("{account:?}").contains("at1") && !format!("{account:?}").contains("example"));

        // Again, as the same registration and computer.
        let host = account.host_id.clone();
        let (back, _, url) = whole_sign_in(SCOPES, Some(account.clone())).await.unwrap();
        let p = parameters(&url);
        assert_eq!((p["client_id"].as_str(), p.get("agent_name_hint")), ("oaiapp_1", None));
        assert_eq!((&p["ext_agent_host_id"], &back.unwrap().host_id), (&host, &host));

        // Somebody else signed in instead.
        let mut other = account;
        other.subject = "s2".into();
        assert!(whole_sign_in(SCOPES, Some(other)).await.unwrap().0.is_err());
    }

    #[tokio::test]
    async fn the_plan_has_to_be_allowed() {
        let Some((result, ..)) = whole_sign_in("openid profile email", None).await else { return };
        assert!(result.unwrap_err().to_string().contains("not allowed to use your ChatGPT plan"));
    }

    fn account(expires_at: i64) -> Account {
        let mut a = Account::default();
        a.client_id = "oaiapp_1".into();
        a.subject = "s1".into();
        a.access_token = "old".into();
        a.refresh_token = "rt1".into();
        a.expires_at = expires_at;
        a
    }

    #[tokio::test]
    async fn tokens_are_renewed_once_and_saved() {
        let fresh = |n: u32| (200, json!({"access_token": format!("at{n}"), "refresh_token": format!("rt{n}"), "expires_in": 3600}));
        let answers = Answers::new(Mutex::new([fresh(2)].into()));
        let (service, seen) = mock(answers.clone()).await;
        let latest = tokio::sync::Mutex::new(None);
        let valid = account(now() + 3000).saved();
        let token = token_at(&service, &latest, &valid, |_| panic!("not renewed")).await.unwrap();
        assert_eq!((token.as_str(), seen.lock().unwrap().len()), ("old", 0));

        // Two requests at once: the refresh token must not be used twice.
        let saved = account(now()).saved();
        let kept = Mutex::new(Vec::new());
        let get = || token_at(&service, &latest, &saved, |a| kept.lock().unwrap().push(a));
        let (a, b) = tokio::join!(get(), get());
        assert_eq!((a.unwrap().as_str(), b.unwrap().as_str()), ("at2", "at2"));
        assert_eq!((seen.lock().unwrap().len(), kept.lock().unwrap().len()), (1, 1));
        assert_eq!(kept.lock().unwrap()[0].refresh_token, "rt2");

        // No answer keeps the sign-in; a refusal ends it. Neither shows a token.
        let latest = tokio::sync::Mutex::new(None);
        answers.lock().unwrap().extend([(503, json!({})), (400, json!({"error": "invalid_grant", "error_description": "rt1"}))]);
        let error = token_at(&service, &latest, &saved, |_| panic!()).await.unwrap_err();
        assert!(matches!(error, AssistError::Overloaded(_)), "{error}");
        let error = token_at(&service, &latest, &saved, |_| panic!()).await.unwrap_err();
        assert_eq!(error, AssistError::SignInEnded("invalid_grant".into()));
        let nobody = Account::default().saved();
        assert_eq!(token_at(&service, &latest, &nobody, |_| panic!()).await.unwrap_err(), AssistError::NoSignIn);
    }

    #[tokio::test]
    async fn signing_out_forgets_the_tokens() {
        let (service, seen) = mock(Answers::new(Mutex::new([(200, json!({}))].into()))).await;
        let latest = tokio::sync::Mutex::new(None);
        let (left, revoked) = sign_out_at(&service, &latest, account(0)).await;
        assert!(revoked && !left.signed_in() && left.client_id == "oaiapp_1");
        assert!(seen.lock().unwrap()[0].contains("token=rt1") && !left.saved().contains("rt1"));
        let (service, _) = mock(Answers::new(Mutex::new([(400, json!({}))].into()))).await;
        assert!(!sign_out_at(&service, &latest, account(0)).await.1);
    }
}
