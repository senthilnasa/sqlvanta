//! Asking GitHub whether a newer release exists. One plain `GET`; nothing
//! about the user or the computer is sent.

use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::{Error, Result};

const HOST: &str = "api.github.com";
const PATH: &str = "/repos/senthilnasa/sqlvanta/releases/latest";

/// A published release.
#[derive(Debug, Clone, PartialEq)]
pub struct Release {
    /// Version without the leading `v`.
    pub version: String,
    pub url: String,
}

/// The release newer than `current`, if the latest one is.
pub async fn newer_than(current: &str) -> Result<Option<Release>> {
    let response = tokio::time::timeout(Duration::from_secs(15), get()).await.map_err(|_| Error::Timeout(HOST.into()))??;
    Ok(parse(&response)?.filter(|r| numbers(&r.version) > numbers(current)))
}

async fn get() -> Result<Vec<u8>> {
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| Error::Config(format!("TLS setup failed: {e}")))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let tcp = tokio::net::TcpStream::connect((HOST, 443)).await?;
    let name = rustls_pki_types::ServerName::try_from(HOST).expect("a valid host name");
    let mut tls = tokio_rustls::TlsConnector::from(Arc::new(config)).connect(name, tcp).await?;
    // HTTP/1.0: the answer is not chunked and ends when the server closes.
    let request = format!("GET {PATH} HTTP/1.0\r\nHost: {HOST}\r\nUser-Agent: SQLvanta\r\nAccept: application/vnd.github+json\r\n\r\n");
    tls.write_all(request.as_bytes()).await?;
    let mut out = Vec::new();
    // A missing TLS goodbye after the body is not an error here.
    let read = (&mut tls).take(4 * 1024 * 1024).read_to_end(&mut out).await;
    match read {
        Err(e) if out.is_empty() => Err(e.into()),
        _ => Ok(out),
    }
}

/// `None` when the project has no release yet.
fn parse(response: &[u8]) -> Result<Option<Release>> {
    let text = String::from_utf8_lossy(response);
    let (head, body) = text.split_once("\r\n\r\n").ok_or_else(|| Error::Config("unreadable answer from GitHub".into()))?;
    match head.split_whitespace().nth(1) {
        Some("200") => {}
        Some("404") => return Ok(None),
        status => return Err(Error::Config(format!("GitHub answered {}", status.unwrap_or("nothing")))),
    }
    let v: serde_json::Value = serde_json::from_str(body)?;
    let tag = v["tag_name"].as_str().ok_or_else(|| Error::Config("the release has no tag".into()))?;
    let url = v["html_url"].as_str().filter(|u| u.starts_with("https://github.com/"));
    Ok(Some(Release {
        version: tag.trim_start_matches(['v', 'V']).to_string(),
        url: url.unwrap_or("https://github.com/senthilnasa/sqlvanta/releases").to_string(),
    }))
}

/// Major, minor and patch of a version such as `2.1.0+4`.
fn numbers(v: &str) -> [u64; 3] {
    let mut n = v.split(['.', '-', '+']).map(|p| p.parse().unwrap_or(0));
    std::array::from_fn(|_| n.next().unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_latest_release() {
        let ok = b"HTTP/1.1 200 OK\r\nX: y\r\n\r\n{\"tag_name\":\"v2.1.0\",\"html_url\":\"https://github.com/senthilnasa/sqlvanta/releases/tag/v2.1.0\"}";
        let r = parse(ok).unwrap().unwrap();
        assert_eq!(r.version, "2.1.0");
        assert!(numbers(&r.version) > numbers("2.0.9"));
        assert!(numbers("1.0.3+4") < numbers("2.0.0"));
        assert!(parse(b"HTTP/1.1 404 Not Found\r\n\r\n{}").unwrap().is_none());
        assert!(parse(b"HTTP/1.1 403 Forbidden\r\n\r\n{}").is_err());
    }

    #[tokio::test]
    #[ignore = "talks to github.com"]
    async fn live_release_check() {
        println!("{:?}", newer_than("0.0.0").await);
    }
}
