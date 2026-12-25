//! The little of HTTP/1.1 the assistant needs: one `POST` whose answer is
//! read as it arrives, over rustls. Plain HTTP goes to this computer only.

use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use zeroize::Zeroizing;

use super::AssistError;

const CONNECT: Duration = Duration::from_secs(20);
const MAX_HEAD: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Url {
    pub tls: bool,
    /// Without the brackets of an IPv6 address.
    pub host: String,
    pub port: u16,
    /// Starts with `/`, or is empty.
    pub path: String,
}

impl Url {
    pub fn parse(text: &str) -> Result<Self, AssistError> {
        let bad = |why: &str| AssistError::Invalid(format!("The address is not usable: {why}"));
        let (tls, rest) = match text.split_once("://") {
            Some((s, rest)) if s.eq_ignore_ascii_case("https") => (true, rest),
            Some((s, rest)) if s.eq_ignore_ascii_case("http") => (false, rest),
            _ => return Err(bad("it must start with https:// or http://")),
        };
        if text.chars().any(|c| c.is_whitespace() || c.is_control()) || text.contains(['?', '#']) {
            return Err(bad("it must not contain spaces, ? or #"));
        }
        let (authority, path) = match rest.find('/') {
            Some(i) => rest.split_at(i),
            None => (rest, ""),
        };
        if authority.contains('@') {
            return Err(bad("put the key in the key field, not in the address"));
        }
        let (host, port) = match authority.strip_prefix('[') {
            Some(v6) => {
                let (host, after) = v6.split_once(']').ok_or_else(|| bad("a ] is missing"))?;
                (host, after.strip_prefix(':'))
            }
            None => match authority.rsplit_once(':') {
                Some((h, p)) => (h, Some(p)),
                None => (authority, None),
            },
        };
        if host.is_empty() {
            return Err(bad("the host is missing"));
        }
        let port = match port {
            Some(p) => p.parse().map_err(|_| bad("the port is not a number"))?,
            None if tls => 443,
            None => 80,
        };
        let url = Url { tls, host: host.to_ascii_lowercase(), port, path: path.trim_end_matches('/').to_string() };
        if !tls && !url.is_local() {
            return Err(bad("plain http:// is only allowed for this computer (localhost); use https://"));
        }
        Ok(url)
    }

    pub fn is_local(&self) -> bool {
        let h = self.host.as_str();
        h == "localhost" || h.ends_with(".localhost") || h.parse::<std::net::IpAddr>().is_ok_and(|a| a.is_loopback())
    }

    /// `host[:port]`, without the default port.
    pub fn authority(&self) -> String {
        let host = if self.host.contains(':') { format!("[{}]", self.host) } else { self.host.clone() };
        if self.port == if self.tls { 443 } else { 80 } {
            host
        } else {
            format!("{host}:{}", self.port)
        }
    }
}

trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

enum Body {
    /// Bytes still to come.
    Length(u64),
    Chunked(Chunked),
    UntilClose,
}

pub struct Response {
    pub status: u16,
    pub retry_after: Option<u64>,
    io: Box<dyn Stream>,
    /// Read past the head, not yet handed out.
    pending: Vec<u8>,
    body: Body,
    idle: Duration,
    host: String,
}

fn offline(url: &Url, e: impl std::fmt::Display) -> AssistError {
    AssistError::Offline { host: url.authority(), reason: e.to_string() }
}

async fn connect(url: &Url) -> Result<Box<dyn Stream>, AssistError> {
    let tcp = tokio::net::TcpStream::connect((url.host.as_str(), url.port)).await.map_err(|e| offline(url, e))?;
    if !url.tls {
        return Ok(Box::new(tcp));
    }
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| offline(url, format!("TLS setup failed: {e}")))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let name = rustls_pki_types::ServerName::try_from(url.host.clone()).map_err(|e| offline(url, e))?;
    let tls = tokio_rustls::TlsConnector::from(Arc::new(config)).connect(name, tcp).await.map_err(|e| offline(url, e))?;
    Ok(Box::new(tls))
}

/// Send `body` as JSON. `path` is appended to the address's own path.
pub async fn post(url: &Url, path: &str, headers: &[(&str, &str)], body: &[u8], idle: Duration) -> Result<Response, AssistError> {
    exchange("POST", url, path, headers, body, idle).await
}

/// Ask for `path`, below the address's own path.
pub async fn get(url: &Url, path: &str, headers: &[(&str, &str)], idle: Duration) -> Result<Response, AssistError> {
    exchange("GET", url, path, headers, &[], idle).await
}

async fn exchange(
    method: &str,
    url: &Url,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
    idle: Duration,
) -> Result<Response, AssistError> {
    let host = url.authority();
    let mut head = Zeroizing::new(format!(
        "{method} {}{path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: SQLvanta\r\nContent-Type: application/json\r\n\
         Accept: text/event-stream\r\nAccept-Encoding: identity\r\nConnection: close\r\nContent-Length: {}\r\n",
        url.path,
        body.len()
    ));
    for (name, value) in headers {
        if value.chars().any(|c| c.is_control()) {
            return Err(AssistError::Invalid("The API key contains characters that are not allowed".into()));
        }
        head.push_str(name);
        head.push_str(": ");
        head.push_str(value);
        head.push_str("\r\n");
    }
    head.push_str("\r\n");
    let mut io = tokio::time::timeout(CONNECT, connect(url)).await.map_err(|_| AssistError::Timeout(host.clone()))??;
    let send = async {
        io.write_all(head.as_bytes()).await?;
        io.write_all(body).await?;
        io.flush().await
    };
    tokio::time::timeout(idle, send).await.map_err(|_| AssistError::Timeout(host.clone()))?.map_err(|e| offline(url, e))?;

    let mut got = Vec::new();
    let end = loop {
        if let Some(i) = find(&got, b"\r\n\r\n") {
            // `100 Continue` and the like come before the real answer.
            if got.starts_with(b"HTTP/1.1 1") {
                got.drain(..i + 4);
                continue;
            }
            break i;
        }
        if got.len() > MAX_HEAD {
            return Err(AssistError::Protocol("the response headers are too long".into()));
        }
        let mut buf = [0u8; 4096];
        let n = tokio::time::timeout(idle, io.read(&mut buf))
            .await
            .map_err(|_| AssistError::Timeout(host.clone()))?
            .map_err(|e| offline(url, e))?;
        if n == 0 {
            return Err(AssistError::Cut);
        }
        got.extend_from_slice(&buf[..n]);
    };
    let text = String::from_utf8_lossy(&got[..end]).into_owned();
    let mut lines = text.split("\r\n");
    let status = lines
        .next()
        .filter(|l| l.starts_with("HTTP/"))
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| AssistError::Protocol("this is not an HTTP server".into()))?;
    let (mut length, mut chunked, mut retry_after) = (None, false, None);
    for line in lines {
        let Some((name, value)) = line.split_once(':') else { continue };
        let value = value.trim();
        match name.trim().to_ascii_lowercase().as_str() {
            "content-length" => length = value.parse().ok(),
            "transfer-encoding" => chunked = value.to_ascii_lowercase().contains("chunked"),
            "retry-after" => retry_after = value.parse().ok(),
            _ => {}
        }
    }
    let body = match (chunked, length) {
        (true, _) => Body::Chunked(Chunked::default()),
        (false, Some(n)) => Body::Length(n),
        (false, None) => Body::UntilClose,
    };
    let pending = got.split_off(end + 4);
    Ok(Response { status, retry_after, io, pending, body, idle, host })
}

impl Response {
    /// The next piece of the body; `None` at its end.
    pub async fn chunk(&mut self) -> Result<Option<Vec<u8>>, AssistError> {
        loop {
            match &mut self.body {
                Body::Length(0) => return Ok(None),
                Body::Chunked(c) if c.done => return Ok(None),
                _ => {}
            }
            let raw = if self.pending.is_empty() {
                let mut buf = vec![0u8; 8192];
                let read =
                    tokio::time::timeout(self.idle, self.io.read(&mut buf)).await.map_err(|_| AssistError::Timeout(self.host.clone()))?;
                // Closed without a TLS goodbye, or reset, reads as the end.
                let n = read.unwrap_or_default();
                if n == 0 {
                    return match self.body {
                        Body::UntilClose => Ok(None),
                        _ => Err(AssistError::Cut),
                    };
                }
                buf.truncate(n);
                buf
            } else {
                std::mem::take(&mut self.pending)
            };
            let out = match &mut self.body {
                Body::Length(left) => {
                    let mut raw = raw;
                    raw.truncate(usize::try_from(*left).unwrap_or(usize::MAX));
                    *left -= raw.len() as u64;
                    raw
                }
                Body::Chunked(c) => c.feed(&raw)?,
                Body::UntilClose => raw,
            };
            if !out.is_empty() {
                return Ok(Some(out));
            }
        }
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// Decoder of the chunked transfer coding, fed in pieces of any size.
#[derive(Default)]
struct Chunked {
    /// The size line or the line end after a chunk, so far.
    line: Vec<u8>,
    /// Data bytes left in the current chunk.
    left: u64,
    /// The CRLF after a chunk's data is expected.
    after_data: bool,
    done: bool,
}

impl Chunked {
    fn feed(&mut self, mut raw: &[u8]) -> Result<Vec<u8>, AssistError> {
        let bad = || AssistError::Protocol("broken chunked response".into());
        let mut out = Vec::new();
        while !raw.is_empty() && !self.done {
            if self.left > 0 {
                let n = usize::try_from(self.left).unwrap_or(usize::MAX).min(raw.len());
                out.extend_from_slice(&raw[..n]);
                raw = &raw[n..];
                self.left -= n as u64;
                self.after_data = self.left == 0;
                continue;
            }
            let byte = raw[0];
            raw = &raw[1..];
            if byte != b'\n' {
                self.line.push(byte);
                if self.line.len() > 1024 {
                    return Err(bad());
                }
                continue;
            }
            let line = String::from_utf8_lossy(&self.line).trim().to_string();
            self.line.clear();
            if std::mem::take(&mut self.after_data) {
                if !line.is_empty() {
                    return Err(bad());
                }
                continue;
            }
            let size = line.split(';').next().unwrap_or_default().trim();
            self.left = u64::from_str_radix(size, 16).map_err(|_| bad())?;
            // Trailers after the last chunk are of no interest.
            self.done = self.left == 0;
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses() {
        let u = Url::parse("https://api.example.com/v1/").unwrap();
        assert_eq!((u.port, u.path.as_str(), u.authority().as_str()), (443, "/v1", "api.example.com"));
        assert_eq!(Url::parse("http://LOCALHOST:11434/v1").unwrap().authority(), "localhost:11434");
        assert_eq!(Url::parse("http://[::1]:8080").unwrap().authority(), "[::1]:8080");
        assert!(Url::parse("http://127.0.0.1:1234").unwrap().is_local());
        for bad in [
            "http://api.example.com",
            "http://192.168.1.2/v1",
            "http://localhost.example.com",
            "ftp://localhost",
            "localhost:1",
            "https://u:p@x.com",
            "https://x.com/?a=1",
            "https://",
            "https://x.com:port",
        ] {
            assert!(Url::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn chunked_split_anywhere() {
        let wire = b"4\r\nWiki\r\n5;x=1\r\npedia\r\n0\r\n\r\n";
        for split in 0..wire.len() {
            let mut c = Chunked::default();
            let mut out = c.feed(&wire[..split]).unwrap();
            out.extend(c.feed(&wire[split..]).unwrap());
            assert_eq!(out, b"Wikipedia", "split {split}");
            assert!(c.done);
        }
        assert!(Chunked::default().feed(b"zz\r\n").is_err());
    }
}
