//! A small HTTPS client for the token endpoints. Plain HTTP is only accepted
//! for this computer (emulators and tests).

use std::sync::Arc;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use zeroize::Zeroizing;

use super::failed;
use crate::Result;

/// `name=value&...` with everything but the unreserved characters escaped.
pub fn form(pairs: &[(&str, &str)]) -> Zeroizing<String> {
    let parts: Vec<String> = pairs.iter().map(|(k, v)| format!("{}={}", encode(k), encode(v))).collect();
    Zeroizing::new(parts.join("&"))
}

/// Percent encoding of RFC 3986, as SigV4 and form bodies want it.
pub fn encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

struct Url<'a> {
    tls: bool,
    host: &'a str,
    port: u16,
    path: &'a str,
}

fn parse(url: &str) -> Option<Url<'_>> {
    let (tls, rest) = match url.split_once("://")? {
        ("https", r) => (true, r),
        ("http", r) => (false, r),
        _ => return None,
    };
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    if authority.contains('@') || url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return None;
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (h, p.parse().ok()?),
        None => (authority, if tls { 443 } else { 80 }),
    };
    Some(Url { tls, host, port, path })
}

/// POST a form and return the status and body.
pub async fn post(url: &str, body: &str) -> Result<(u16, Zeroizing<Vec<u8>>)> {
    let u = parse(url).ok_or_else(|| failed("invalid token endpoint", url))?;
    if !u.tls && !matches!(u.host, "127.0.0.1" | "localhost" | "[::1]") {
        return Err(failed("the token endpoint must use https", u.host));
    }
    let bad = |e: std::io::Error| failed(&format!("cannot reach {}", u.host), e);
    let tcp = tokio::net::TcpStream::connect((u.host.trim_matches(['[', ']']), u.port)).await.map_err(bad)?;
    // HTTP/1.0: the answer is not chunked and ends when the server closes.
    let request = Zeroizing::new(format!(
        "POST {} HTTP/1.0\r\nHost: {}\r\nUser-Agent: SQLvanta\r\nAccept: application/json\r\n\
         Content-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n{body}",
        u.path,
        u.host,
        body.len()
    ));
    if !u.tls {
        return exchange(tcp, &request).await.map_err(bad);
    }
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| failed("TLS setup failed", e))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let name = rustls_pki_types::ServerName::try_from(u.host.to_string()).map_err(|e| failed("invalid host name", e))?;
    let tls = tokio_rustls::TlsConnector::from(Arc::new(config)).connect(name, tcp).await.map_err(bad)?;
    exchange(tls, &request).await.map_err(bad)
}

async fn exchange<S: AsyncRead + AsyncWrite + Unpin>(mut stream: S, request: &str) -> std::io::Result<(u16, Zeroizing<Vec<u8>>)> {
    stream.write_all(request.as_bytes()).await?;
    stream.flush().await?;
    let mut all = Zeroizing::new(Vec::new());
    let read = (&mut stream).take(1024 * 1024).read_to_end(&mut all).await;
    if let Err(e) = read {
        // A missing TLS goodbye after the body is not an error here.
        if all.is_empty() {
            return Err(e);
        }
    }
    let end = all.windows(4).position(|w| w == b"\r\n\r\n").ok_or_else(|| std::io::Error::other("unreadable answer"))?;
    let status = std::str::from_utf8(&all[..end]).ok().and_then(|h| h.split_whitespace().nth(1)).and_then(|s| s.parse().ok());
    let status = status.ok_or_else(|| std::io::Error::other("unreadable answer"))?;
    Ok((status, Zeroizing::new(all[end + 4..].to_vec())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn plain_http_only_to_this_computer() {
        assert!(post("http://example.com/token", "a=1").await.unwrap_err().to_string().contains("https"));
        assert!(post("ftp://example.com/token", "").await.is_err());
        assert!(post("https://a@evil.example/token", "").await.is_err());
        assert_eq!(form(&[("a b", "c&d=/")]).as_str(), "a%20b=c%26d%3D%2F");
    }
}
