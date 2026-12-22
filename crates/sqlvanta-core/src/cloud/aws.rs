//! AWS RDS / Aurora IAM database authentication: the password is a presigned
//! `rds-db` request (Signature Version 4), made here.
//!
//! Credentials come from the standard places: the `AWS_*` environment
//! variables, then the shared credentials and config files. Profiles that need
//! more (SSO, assumed roles, a credential process) are resolved by the AWS CLI
//! with `aws configure export-credentials`.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use chrono::{DateTime, Utc};
use ring::{digest, hmac};
use zeroize::Zeroizing;

use super::{failed, http, run, Token};
use crate::profile::ConnectionProfile;
use crate::Result;

const LIFETIME: u64 = 900;

pub struct Credentials {
    pub key_id: String,
    pub secret: Zeroizing<String>,
    pub session: Option<Zeroizing<String>>,
}

type Ini = BTreeMap<String, BTreeMap<String, String>>;

/// `[section]` and `key = value`; `[profile x]` is the section `x`.
fn ini(text: &str) -> Ini {
    let mut out = Ini::new();
    let mut section = String::new();
    for line in text.lines() {
        // Indented lines are sub-settings (`s3 =` blocks): not needed here.
        if line.starts_with([' ', '\t']) {
            continue;
        }
        let line = line.trim();
        if line.is_empty() || line.starts_with(['#', ';']) {
            continue;
        }
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.split_once(']')).map(|l| l.0.trim()) {
            section = name.strip_prefix("profile ").unwrap_or(name).trim().to_string();
            out.entry(section.clone()).or_default();
        } else if let Some((k, v)) = line.split_once('=') {
            out.entry(section.clone()).or_default().insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    out
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

fn aws_file(variable: &str, name: &str) -> Option<PathBuf> {
    env(variable).map(PathBuf::from).or_else(|| directories::UserDirs::new().map(|d| d.home_dir().join(".aws").join(name)))
}

fn read_ini(variable: &str, name: &str) -> Ini {
    aws_file(variable, name).and_then(|p| std::fs::read_to_string(p).ok()).map(|t| ini(&Zeroizing::new(t))).unwrap_or_default()
}

fn static_keys(section: &BTreeMap<String, String>) -> Option<Credentials> {
    Some(Credentials {
        key_id: section.get("aws_access_key_id")?.clone(),
        secret: Zeroizing::new(section.get("aws_secret_access_key")?.clone()),
        session: section.get("aws_session_token").map(|s| Zeroizing::new(s.clone())),
    })
}

/// The credentials of `profile`; empty = the environment's, else `default`.
pub async fn credentials(profile: &str) -> Result<Credentials> {
    let chosen = profile.trim();
    if chosen.is_empty() && env("AWS_PROFILE").is_none() {
        if let (Some(key_id), Some(secret)) = (env("AWS_ACCESS_KEY_ID"), env("AWS_SECRET_ACCESS_KEY")) {
            return Ok(Credentials { key_id, secret: Zeroizing::new(secret), session: env("AWS_SESSION_TOKEN").map(Zeroizing::new) });
        }
    }
    let name = if chosen.is_empty() { env("AWS_PROFILE").unwrap_or_else(|| "default".into()) } else { chosen.to_string() };
    let shared = read_ini("AWS_SHARED_CREDENTIALS_FILE", "credentials");
    if let Some(c) = shared.get(&name).and_then(static_keys) {
        return Ok(c);
    }
    let config = read_ini("AWS_CONFIG_FILE", "config");
    if let Some(c) = config.get(&name).and_then(static_keys) {
        return Ok(c);
    }
    // SSO, assumed roles and credential processes are the CLI's business.
    run::safe_arg(&name, "AWS profile")?;
    if run::find("aws").is_none() {
        let why = if config.contains_key(&name) {
            "it has no keys of its own; install the AWS CLI for SSO and assumed roles"
        } else {
            "no credentials were found in the environment or the AWS files"
        };
        return Err(failed(&format!("AWS profile '{name}'"), why));
    }
    let out = run::output("aws", &["configure", "export-credentials", "--profile", &name, "--format", "process"]).await?;
    let v: serde_json::Value = serde_json::from_slice(&out).map_err(|_| failed("`aws`", "unexpected output"))?;
    let text = |k: &str| v.get(k).and_then(|x| x.as_str()).map(str::to_string);
    match (text("AccessKeyId"), text("SecretAccessKey")) {
        (Some(key_id), Some(secret)) => {
            Ok(Credentials { key_id, secret: Zeroizing::new(secret), session: text("SessionToken").map(Zeroizing::new) })
        }
        _ => Err(failed("`aws`", "it returned no credentials")),
    }
}

/// The region: chosen, in the host name, or from the AWS settings.
fn region(profile: &ConnectionProfile) -> Result<String> {
    let chosen = profile.auth_options.aws_region.trim();
    if !chosen.is_empty() {
        return Ok(chosen.to_string());
    }
    // name.xxxx.<region>.rds.amazonaws.com
    let host = profile.endpoint().0.to_ascii_lowercase();
    let labels: Vec<&str> = host.split('.').collect();
    if let Some(i) = labels.iter().position(|l| *l == "rds") {
        if i > 0 && labels.get(i + 1) == Some(&"amazonaws") {
            return Ok(labels[i - 1].to_string());
        }
    }
    let named = profile.auth_options.aws_profile.trim();
    let name = if named.is_empty() { env("AWS_PROFILE").unwrap_or_else(|| "default".into()) } else { named.to_string() };
    env("AWS_REGION")
        .or_else(|| env("AWS_DEFAULT_REGION"))
        .or_else(|| read_ini("AWS_CONFIG_FILE", "config").get(&name).and_then(|s| s.get("region").cloned()))
        .ok_or_else(|| failed("AWS sign-in", "choose the region of the database"))
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn sha256(data: &[u8]) -> String {
    hex(digest::digest(&digest::SHA256, data).as_ref())
}

fn mac(key: &[u8], data: &str) -> Zeroizing<Vec<u8>> {
    let key = hmac::Key::new(hmac::HMAC_SHA256, key);
    Zeroizing::new(hmac::sign(&key, data.as_bytes()).as_ref().to_vec())
}

fn signing_key(secret: &str, date: &str, region: &str, service: &str) -> Zeroizing<Vec<u8>> {
    let start = Zeroizing::new(format!("AWS4{secret}"));
    let k = mac(start.as_bytes(), date);
    let k = mac(&k, region);
    let k = mac(&k, service);
    mac(&k, "aws4_request")
}

/// The query string of a presigned `GET`, signature included.
struct Presign<'a> {
    host: &'a str,
    path: &'a str,
    query: &'a [(&'a str, &'a str)],
    region: &'a str,
    service: &'a str,
    expires: u64,
    /// SHA-256 of the body, or `UNSIGNED-PAYLOAD`.
    payload: &'a str,
    at: DateTime<Utc>,
}

fn presign(c: &Credentials, r: &Presign) -> String {
    let stamp = r.at.format("%Y%m%dT%H%M%SZ").to_string();
    let date = &stamp[..8];
    let scope = format!("{date}/{}/{}/aws4_request", r.region, r.service);
    let mut query: Vec<(String, String)> = r.query.iter().map(|(k, v)| (http::encode(k), http::encode(v))).collect();
    let mut add = |k: &str, v: &str| query.push((k.to_string(), http::encode(v)));
    add("X-Amz-Algorithm", "AWS4-HMAC-SHA256");
    add("X-Amz-Credential", &format!("{}/{scope}", c.key_id));
    add("X-Amz-Date", &stamp);
    add("X-Amz-Expires", &r.expires.to_string());
    if let Some(t) = &c.session {
        add("X-Amz-Security-Token", t);
    }
    add("X-Amz-SignedHeaders", "host");
    query.sort();
    let query: Vec<String> = query.into_iter().map(|(k, v)| format!("{k}={v}")).collect();
    let query = query.join("&");
    let canonical = format!("GET\n{}\n{query}\nhost:{}\n\nhost\n{}", r.path, r.host, r.payload);
    let to_sign = format!("AWS4-HMAC-SHA256\n{stamp}\n{scope}\n{}", sha256(canonical.as_bytes()));
    let signature = hex(&mac(&signing_key(&c.secret, date, r.region, r.service), &to_sign));
    format!("{query}&X-Amz-Signature={signature}")
}

/// The RDS token for `user` on `host:port`.
pub fn rds_token(c: &Credentials, host: &str, port: u16, region: &str, user: &str, at: DateTime<Utc>) -> Zeroizing<String> {
    let target = format!("{}:{port}", host.to_ascii_lowercase());
    let query = [("Action", "connect"), ("DBUser", user)];
    let empty = sha256(b"");
    let r = Presign { host: &target, path: "/", query: &query, region, service: "rds-db", expires: LIFETIME, payload: &empty, at };
    Zeroizing::new(format!("{target}/?{}", presign(c, &r)))
}

pub(super) async fn token(profile: &ConnectionProfile) -> Result<Token> {
    let region = region(profile)?;
    let credentials = credentials(&profile.auth_options.aws_profile).await?;
    let (host, port) = profile.endpoint();
    let value = rds_token(&credentials, host, port, &region, profile.username.trim(), Utc::now());
    Ok(Token { value, lifetime: Duration::from_secs(LIFETIME) })
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    fn example(secret: &str) -> Credentials {
        Credentials { key_id: "AKIAIOSFODNN7EXAMPLE".into(), secret: Zeroizing::new(secret.into()), session: None }
    }

    /// "Deriving the signing key" example of the AWS documentation.
    #[test]
    fn published_signing_key() {
        let k = signing_key("wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY", "20150830", "us-east-1", "iam");
        assert_eq!(hex(&k), "c4afb1cc5771d871763a393e44b703571b55cc28424d1a5e86da6ed3c154a4b9");
    }

    /// "Authenticating requests: using query parameters" example of the S3
    /// documentation.
    #[test]
    fn published_presigned_url() {
        let r = Presign {
            host: "examplebucket.s3.amazonaws.com",
            path: "/test.txt",
            query: &[],
            region: "us-east-1",
            service: "s3",
            expires: 86400,
            payload: "UNSIGNED-PAYLOAD",
            at: Utc.with_ymd_and_hms(2013, 5, 24, 0, 0, 0).unwrap(),
        };
        let q = presign(&example("wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY"), &r);
        assert!(q.ends_with("X-Amz-Signature=aeeed9bbccd4d02ee5c0109b86d86835f995330da4c265957d157751f604d404"), "{q}");
    }

    #[test]
    fn rds_token_shape() {
        let mut c = example("secret-key-value");
        c.session = Some(Zeroizing::new("a/session+token".into()));
        let t = rds_token(&c, "Db.abc.eu-west-1.rds.amazonaws.com", 3306, "eu-west-1", "app user", Utc::now());
        assert!(t.starts_with("db.abc.eu-west-1.rds.amazonaws.com:3306/?Action=connect&DBUser=app%20user&X-Amz-Algorithm="), "{}", *t);
        assert!(t.contains("%2Feu-west-1%2Frds-db%2Faws4_request") && t.contains("X-Amz-Security-Token=a%2Fsession%2Btoken"));
        assert!(!t.contains("secret-key-value"));
    }

    #[test]
    fn region_and_files() {
        let p = ConnectionProfile { host: "x.cluster-ab.ap-south-1.rds.amazonaws.com".into(), ..Default::default() };
        assert_eq!(region(&p).unwrap(), "ap-south-1");
        let text =
            "# c\n[default]\nregion = us-east-2\ns3 =\n  region = nope\n[profile dev]\naws_access_key_id=AK\naws_secret_access_key = S\n";
        let i = ini(text);
        assert_eq!(i["default"]["region"], "us-east-2");
        assert_eq!(static_keys(&i["dev"]).unwrap().key_id, "AK");
        assert!(static_keys(&i["default"]).is_none());
    }
}
