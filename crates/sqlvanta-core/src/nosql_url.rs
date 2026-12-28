//! Connection URLs of MongoDB and Redis.

use uuid::Uuid;

use crate::profile::{percent_decode, ConnectionProfile, EngineKind, HttpConfig, MongoMechanism, SslMode};
use crate::{Error, Result};

type Parsed = Result<(ConnectionProfile, Option<String>)>;

/// `None` when `url` is not one of these schemes.
pub(crate) fn parse(name: &str, url: &str) -> Option<Parsed> {
    let (scheme, rest) = url.split_once("://")?;
    let (engine, srv, tls) = match scheme {
        "mongodb" => (EngineKind::MongoDb, false, false),
        "mongodb+srv" => (EngineKind::MongoDb, true, true),
        "redis" | "valkey" => (EngineKind::Redis, false, false),
        "rediss" | "valkeys" => (EngineKind::Redis, false, true),
        _ => return None,
    };
    Some(build(name, rest, engine, srv, tls))
}

fn flag(v: &str) -> bool {
    matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes")
}

fn build(name: &str, rest: &str, engine: EngineKind, srv: bool, tls: bool) -> Parsed {
    let (main, query) = rest.split_once('?').unwrap_or((rest, ""));
    let (auth, hostpart) = match main.rsplit_once('@') {
        Some((a, h)) => (Some(a), h),
        None => (None, main),
    };
    let (hosts, db) = hostpart.split_once('/').unwrap_or((hostpart, ""));
    let (user, password) = match auth {
        Some(a) => match a.split_once(':') {
            Some((u, p)) => (percent_decode(u), Some(percent_decode(p)).filter(|p| !p.is_empty())),
            None => (percent_decode(a), None),
        },
        None => (String::new(), None),
    };
    let mut p = ConnectionProfile {
        name: name.to_string(),
        engine,
        username: user,
        database: percent_decode(db),
        ssl_mode: if tls { SslMode::VerifyIdentity } else { SslMode::Disabled },
        ephemeral: true,
        port: engine.default_port(),
        ..Default::default()
    };
    p.mongo.srv = srv;
    if hosts.contains(',') {
        if engine != EngineKind::MongoDb {
            return Err(Error::invalid("Only MongoDB takes a list of hosts"));
        }
        p.host = hosts.to_string();
    } else if let Some(v6) = hosts.strip_prefix('[') {
        let (h, port) = v6.split_once(']').ok_or_else(|| Error::invalid("Invalid IPv6 host"))?;
        p.host = h.to_string();
        if let Some(port) = port.strip_prefix(':') {
            p.port = parse_port(port)?;
        }
    } else {
        match hosts.rsplit_once(':') {
            Some((h, port)) => (p.host, p.port) = (h.to_string(), parse_port(port)?),
            None => p.host = hosts.to_string(),
        }
    }
    let (mut secure, mut insecure) = (None, false);
    for pair in query.split('&').filter(|x| !x.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let v = percent_decode(v);
        match k.to_ascii_lowercase().as_str() {
            "tls" | "ssl" if matches!(v.to_ascii_lowercase().as_str(), "disabled" | "false" | "0") => secure = Some(false),
            "tls" | "ssl" => {
                secure = Some(true);
                // The spellings of the SQL URLs.
                insecure |= matches!(v.as_str(), "preferred" | "required");
            }
            "tlsinsecure" | "tlsallowinvalidcertificates" | "insecure" => insecure |= flag(&v),
            "tlscafile" | "ssl-ca" | "ssl_ca" => p.ssl_ca_path = v,
            "tlscertificatekeyfile" | "ssl-cert" => p.ssl_cert_path = v,
            "ssl-key" => p.ssl_key_path = v,
            "read-only" | "read_only" => p.read_only = flag(&v),
            "http-tunnel" | "http_tunnel" => {
                crate::http_tunnel::address(&v)?;
                p.http_tunnel = HttpConfig { enabled: true, url: v };
            }
            "authsource" => p.mongo.auth_source = v,
            "authmechanism" => {
                p.mongo.mechanism = match v.to_ascii_uppercase().as_str() {
                    "SCRAM-SHA-1" => MongoMechanism::ScramSha1,
                    "SCRAM-SHA-256" => MongoMechanism::ScramSha256,
                    "MONGODB-X509" => MongoMechanism::X509,
                    other => return Err(Error::invalid(format!("Sign-in mechanism '{other}' is not supported"))),
                }
            }
            "replicaset" => p.mongo.replica_set = v,
            "directconnection" => p.mongo.direct = flag(&v),
            _ => {}
        }
    }
    match secure {
        Some(false) => p.ssl_mode = SslMode::Disabled,
        Some(true) => p.ssl_mode = if insecure { SslMode::Preferred } else { SslMode::VerifyIdentity },
        None if insecure && p.ssl_mode != SslMode::Disabled => p.ssl_mode = SslMode::Preferred,
        None => {}
    }
    p.id = Uuid::new_v5(&Uuid::NAMESPACE_URL, format!("env:{name}").as_bytes());
    p.validate()?;
    Ok((p, password))
}

fn parse_port(s: &str) -> Result<u16> {
    s.parse().map_err(|_| Error::invalid(format!("Invalid port '{s}'")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mongodb_urls() {
        let url = "mongodb://app:p%40ss@a:27017,b:27018/shop?replicaSet=rs0&authSource=admin&tls=true";
        let (p, pw) = ConnectionProfile::from_url("m", url).unwrap();
        assert_eq!((p.engine, p.host.as_str(), pw.as_deref()), (EngineKind::MongoDb, "a:27017,b:27018", Some("p@ss")));
        assert_eq!((p.database.as_str(), p.mongo.replica_set.as_str(), p.mongo.auth_source.as_str()), ("shop", "rs0", "admin"));
        assert_eq!((p.ssl_mode, p.display_target().as_str()), (SslMode::VerifyIdentity, "app@a:27017,b:27018"));
        let (p, _) = ConnectionProfile::from_url("m", "mongodb+srv://u@cluster.example.net/").unwrap();
        assert!(p.mongo.srv && p.ssl_mode == SslMode::VerifyIdentity && !p.has_port());
        let (p, pw) = ConnectionProfile::from_url("m", "mongodb://localhost").unwrap();
        assert!(pw.is_none() && p.username.is_empty() && !p.needs_password());
        assert!(ConnectionProfile::from_url("m", "mongodb://h/?authMechanism=GSSAPI").is_err());
    }

    #[test]
    fn redis_urls() {
        let (p, pw) = ConnectionProfile::from_url("r", "redis://:secret@h:6380/3?read-only=1").unwrap();
        assert_eq!((p.engine, p.port, p.database.as_str(), pw.as_deref()), (EngineKind::Redis, 6380, "3", Some("secret")));
        assert!(p.read_only && p.username.is_empty() && p.ssl_mode == SslMode::Disabled);
        let (p, _) = ConnectionProfile::from_url("r", "rediss://u:x@h?insecure=true").unwrap();
        assert_eq!((p.ssl_mode, p.username.as_str()), (SslMode::Preferred, "u"));
        assert!(ConnectionProfile::from_url("r", "redis://h/x").is_err());
        assert!(ConnectionProfile::from_url("r", "redis://a,b").is_err());
    }

    #[test]
    fn an_http_tunnel_is_named_in_the_address() {
        for scheme in ["redis", "mongodb"] {
            let (p, _) = ConnectionProfile::from_url("t", &format!("{scheme}://h?http_tunnel=https%3A%2F%2Fw.example%2Ft.php")).unwrap();
            assert!(p.http_tunnel.enabled && p.http_tunnel.url == "https://w.example/t.php");
            assert!(ConnectionProfile::from_url("t", &format!("{scheme}://h?http_tunnel=http://w.example/t.php")).is_err());
        }
    }
}
