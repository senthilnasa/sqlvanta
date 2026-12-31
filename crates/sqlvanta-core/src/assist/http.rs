//! The little of HTTP/1.1 the assistant needs: one `POST` whose answer is
//! read as it arrives, over rustls. Plain HTTP goes to this computer only, or
//! to the own network when the user allowed it.
//! Certificates are checked against the operating system's roots as well as
//! the bundled ones, and `HTTPS_PROXY`/`NO_PROXY` are followed.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use base64::Engine as _;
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
    /// An address for `https://`, or for plain HTTP to this computer.
    pub fn parse(text: &str) -> Result<Self, AssistError> {
        let url = Self::read(text)?;
        if url.tls || url.is_local() {
            return Ok(url);
        }
        Err(AssistError::Invalid(
            "The address is not usable: plain http:// is only allowed for this computer (localhost); use https://".into(),
        ))
    }

    /// Also plain HTTP to the own network. A name is looked up when
    /// connecting, and refused then if it leads elsewhere.
    pub fn parse_own_network(text: &str) -> Result<Self, AssistError> {
        let url = Self::read(text)?;
        let public = url.host.parse().is_ok_and(|a| !own_network(a));
        if !url.tls && public {
            return Err(AssistError::Invalid(
                "The address is not usable: plain http:// is only allowed for this computer and your own network; use https://".into(),
            ));
        }
        Ok(url)
    }

    fn read(text: &str) -> Result<Self, AssistError> {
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
        Ok(Url { tls, host: host.to_ascii_lowercase(), port, path: path.trim_end_matches('/').to_string() })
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

/// This computer, or an address that is not routed on the internet.
fn own_network(a: std::net::IpAddr) -> bool {
    match a.to_canonical() {
        std::net::IpAddr::V4(a) => a.is_loopback() || a.is_private() || a.is_link_local(),
        std::net::IpAddr::V6(a) => a.is_loopback() || a.is_unique_local() || a.is_unicast_link_local(),
    }
}

pub(crate) trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

/// An open connection to a server.
pub(crate) type Conn = Box<dyn Stream>;

enum Body {
    /// Bytes still to come.
    Length(u64),
    Chunked(Chunked),
    UntilClose,
}

pub struct Response {
    pub status: u16,
    pub retry_after: Option<u64>,
    /// `Content-Type` in lower case, and where a redirect points.
    pub content_type: String,
    pub location: Option<String>,
    /// The server's clock, as it sent it.
    pub date: Option<String>,
    /// The server leaves the connection open for another request.
    keep: bool,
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

/// The bundled roots and those of the operating system, so that a company's
/// own authority (an internal gateway, TLS inspection) is accepted.
fn roots() -> Arc<rustls::RootCertStore> {
    static ROOTS: OnceLock<Arc<rustls::RootCertStore>> = OnceLock::new();
    ROOTS
        .get_or_init(|| {
            let mut roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
            roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
            Arc::new(roots)
        })
        .clone()
}

#[derive(PartialEq, Eq)]
struct Proxy {
    host: String,
    port: u16,
    /// The `Proxy-Authorization` value.
    auth: Option<Zeroizing<String>>,
}

/// The proxy for `url` as the environment names it. This computer and plain
/// HTTP on the own network are never reached through one.
fn proxy_for(url: &Url, var: impl Fn(&str) -> Option<String>) -> Result<Option<Proxy>, AssistError> {
    let get = |names: [&str; 2]| names.iter().filter_map(|n| var(n)).map(|v| v.trim().to_string()).find(|v| !v.is_empty());
    if !url.tls || url.is_local() || get(["NO_PROXY", "no_proxy"]).is_some_and(|list| excepted(url, &list)) {
        return Ok(None);
    }
    let Some(text) = get(["HTTPS_PROXY", "https_proxy"]) else { return Ok(None) };
    // What is wrong with it is not quoted: it may hold a password.
    let bad = || AssistError::Invalid("HTTPS_PROXY is not usable: it must be like http://host:port".into());
    let rest = match text.split_once("://") {
        Some((scheme, rest)) if scheme.eq_ignore_ascii_case("http") => rest,
        Some(_) => return Err(bad()),
        None => &text,
    };
    let authority = rest.split('/').next().unwrap_or_default();
    let (user, address) = match authority.rsplit_once('@') {
        Some((user, address)) => (Some(user), address),
        None => (None, authority),
    };
    let parsed = Url::parse(&format!("https://{address}")).map_err(|_| bad())?;
    let port = if address.ends_with(']') || !address.contains(':') { 80 } else { parsed.port };
    let auth = user.map(|u| {
        let (name, password) = u.split_once(':').unwrap_or((u, ""));
        let mut pair = Zeroizing::new(unescape(name));
        pair.push(b':');
        pair.extend(unescape(password));
        Zeroizing::new(format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(&*pair)))
    });
    Ok(Some(Proxy { host: parsed.host, port, auth }))
}

/// Whether `NO_PROXY` covers the address: `*`, a host, or a domain and what
/// is under it, each with or without a port.
fn excepted(url: &Url, list: &str) -> bool {
    list.split(',').map(str::trim).filter(|e| !e.is_empty()).any(|entry| {
        let (name, port) = match entry.rsplit_once(':') {
            Some((name, port)) if !name.contains(':') || name.ends_with(']') => (name, port.parse::<u16>().ok()),
            _ => (entry, None),
        };
        let name = name.trim_matches(['[', ']']).trim_start_matches('*').trim_start_matches('.').to_ascii_lowercase();
        port.is_none_or(|p| p == url.port)
            && (entry == "*" || (!name.is_empty() && (url.host == name || url.host.ends_with(&format!(".{name}")))))
    })
}

/// `%xx` as the bytes they stand for.
fn unescape(text: &str) -> Vec<u8> {
    let mut out = Vec::new();
    let mut rest = text.as_bytes();
    while let Some((&b, after)) = rest.split_first() {
        let hex = after.get(..2).and_then(|h| std::str::from_utf8(h).ok()).and_then(|h| u8::from_str_radix(h, 16).ok());
        match hex.filter(|_| b == b'%') {
            Some(byte) => {
                out.push(byte);
                rest = &after[2..];
            }
            None => {
                out.push(b);
                rest = after;
            }
        }
    }
    out
}

/// Ask the proxy to connect through to `url`. TLS then runs inside, so the
/// proxy sees neither the request nor the key.
async fn tunnel<S: AsyncRead + AsyncWrite + Unpin>(io: &mut S, url: &Url, proxy: &Proxy) -> Result<(), AssistError> {
    let host = if url.host.contains(':') { format!("[{}]", url.host) } else { url.host.clone() };
    let target = format!("{host}:{}", url.port);
    let mut head = Zeroizing::new(format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\nUser-Agent: SQLvanta\r\n"));
    if let Some(auth) = &proxy.auth {
        head.push_str("Proxy-Authorization: ");
        head.push_str(auth);
        head.push_str("\r\n");
    }
    head.push_str("\r\n");
    let through = |why: String| offline(url, format!("through the proxy {}:{}: {why}", proxy.host, proxy.port));
    io.write_all(head.as_bytes()).await.map_err(|e| through(e.to_string()))?;
    io.flush().await.map_err(|e| through(e.to_string()))?;
    // Byte by byte: nothing after the answer may be taken.
    let mut got = Vec::new();
    while !got.ends_with(b"\r\n\r\n") {
        let byte = io.read_u8().await.map_err(|e| through(e.to_string()))?;
        got.push(byte);
        if got.len() > MAX_HEAD {
            return Err(through("its answer is too long".into()));
        }
    }
    let text = String::from_utf8_lossy(&got);
    let status = text.lines().next().unwrap_or_default();
    match status.split_whitespace().nth(1) {
        Some(code) if code.starts_with('2') => Ok(()),
        Some("407") => {
            let hint = if proxy.auth.is_some() { "did not accept its user name and password" } else { "wants a user name and password" };
            Err(AssistError::Invalid(format!(
                "The proxy {}:{} {hint}. Set HTTPS_PROXY to http://user:password@host:port.",
                proxy.host, proxy.port
            )))
        }
        _ => Err(through(format!("it answered \"{}\"", status.chars().take(100).collect::<String>()))),
    }
}

async fn connect(url: &Url) -> Result<Box<dyn Stream>, AssistError> {
    let proxy = proxy_for(url, |name| std::env::var(name).ok())?;
    let (host, port) = proxy.as_ref().map_or((url.host.as_str(), url.port), |p| (p.host.as_str(), p.port));
    let mut tcp = tokio::net::TcpStream::connect((host, port)).await.map_err(|e| match proxy {
        Some(_) => offline(url, format!("the proxy {host}:{port}: {e}")),
        None => offline(url, e),
    })?;
    if let Some(p) = &proxy {
        tunnel(&mut tcp, url, p).await?;
    }
    if !url.tls {
        // Before anything is sent: a name may lead out of the own network.
        if !tcp.peer_addr().is_ok_and(|a| own_network(a.ip())) {
            return Err(AssistError::Invalid(format!(
                "{} is not on your own network, so plain http:// is not used for it; use https://",
                url.host
            )));
        }
        return Ok(Box::new(tcp));
    }
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| offline(url, format!("TLS setup failed: {e}")))?
        .with_root_certificates(roots())
        .with_no_client_auth();
    let name = rustls_pki_types::ServerName::try_from(url.host.clone()).map_err(|e| offline(url, e))?;
    let tls = tokio_rustls::TlsConnector::from(Arc::new(config)).connect(name, tcp).await.map_err(|e| {
        // What a server that speaks plain HTTP looks like to TLS.
        if e.to_string().contains("InvalidContentType") {
            return AssistError::Invalid(format!(
                "{} does not use https://. If it is this computer or on your own network, start the address with http://",
                url.authority()
            ));
        }
        offline(url, e)
    })?;
    Ok(Box::new(tls))
}

/// Send `body` as JSON. `path` is appended to the address's own path.
pub async fn post(url: &Url, path: &str, headers: &[(&str, &str)], body: &[u8], idle: Duration) -> Result<Response, AssistError> {
    exchange("POST", url, path, "application/json", headers, body, idle).await
}

/// Send a form to the address itself.
pub(crate) async fn post_form(url: &Url, body: &[u8], idle: Duration) -> Result<Response, AssistError> {
    exchange("POST", url, "", "application/x-www-form-urlencoded", &[], body, idle).await
}

/// Ask for `path`, below the address's own path.
pub async fn get(url: &Url, path: &str, headers: &[(&str, &str)], idle: Duration) -> Result<Response, AssistError> {
    exchange("GET", url, path, "application/json", headers, &[], idle).await
}

async fn exchange(
    method: &str,
    url: &Url,
    path: &str,
    content_type: &str,
    headers: &[(&str, &str)],
    body: &[u8],
    idle: Duration,
) -> Result<Response, AssistError> {
    let host = url.authority();
    let mut head = Zeroizing::new(format!(
        "{method} {}{path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: SQLvanta\r\nContent-Type: {content_type}\r\n\
         Accept: text/event-stream, application/json\r\nAccept-Encoding: identity\r\nConnection: close\r\nContent-Length: {}\r\n",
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
    let io = open(url).await?;
    request(io, url, &head, body, idle).await
}

/// Connect to the server of `url`, through the proxy if one is named.
pub(crate) async fn open(url: &Url) -> Result<Conn, AssistError> {
    tokio::time::timeout(CONNECT, connect(url)).await.map_err(|_| AssistError::Timeout(url.authority()))?
}

/// Send one request on an open connection and read the head of the answer.
/// `head` ends with the empty line.
pub(crate) async fn request(mut io: Conn, url: &Url, head: &str, body: &[u8], idle: Duration) -> Result<Response, AssistError> {
    let host = url.authority();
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
    let (mut content_type, mut location, mut date, mut keep) = (String::new(), None, None, true);
    for line in lines {
        let Some((name, value)) = line.split_once(':') else { continue };
        let value = value.trim();
        match name.trim().to_ascii_lowercase().as_str() {
            "content-length" => length = value.parse().ok(),
            "transfer-encoding" => chunked = value.to_ascii_lowercase().contains("chunked"),
            "retry-after" => retry_after = value.parse().ok(),
            "content-type" => content_type = value.to_ascii_lowercase(),
            "date" => date = Some(value.to_string()),
            "connection" => keep = !value.eq_ignore_ascii_case("close"),
            // Without its query, which may hold a token.
            "location" => location = value.split('?').next().map(|v| v.chars().take(200).collect()),
            _ => {}
        }
    }
    let body = match (chunked, length) {
        (true, _) => Body::Chunked(Chunked::default()),
        (false, Some(n)) => Body::Length(n),
        (false, None) => Body::UntilClose,
    };
    let pending = got.split_off(end + 4);
    Ok(Response { status, retry_after, content_type, location, date, keep, io, pending, body, idle, host })
}

impl Response {
    /// The connection, for another request, once an answer of a stated length
    /// has been read to its end.
    pub(crate) fn into_conn(self) -> Option<Conn> {
        (self.keep && self.pending.is_empty() && matches!(self.body, Body::Length(0))).then_some(self.io)
    }

    /// The next piece of the body; `None` at its end.
    pub async fn chunk(&mut self) -> Result<Option<Vec<u8>>, AssistError> {
        loop {
            match &mut self.body {
                Body::Length(0) => return Ok(None),
                Body::Chunked(c) if c.done => return Ok(None),
                _ => {}
            }
            let raw = if self.pending.is_empty() {
                let mut buf = vec![0u8; 32 * 1024];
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
    fn plain_http_on_the_own_network() {
        for good in ["http://10.0.0.20:11434/v1", "http://192.168.1.2", "http://172.16.0.1", "http://[fd00::1]:1", "http://gpu-box:8080"] {
            assert!(Url::parse(good).is_err(), "{good} without asking");
            let u = Url::parse_own_network(good).unwrap();
            assert!(!u.is_local() && proxy_for(&u, env(&[("HTTPS_PROXY", "http://p:1")])).unwrap().is_none());
        }
        for bad in ["http://8.8.8.8/v1", "http://172.32.0.1", "http://[2001:4860:4860::8888]", "http://[::ffff:8.8.8.8]", "ftp://10.0.0.1"]
        {
            assert!(Url::parse_own_network(bad).is_err(), "{bad}");
        }
        assert!(Url::parse_own_network("https://api.example.com/v1").unwrap().tls);
    }

    #[tokio::test]
    async fn a_plain_server_asked_for_https_is_explained() {
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("https://{}/v1", server.local_addr().unwrap())).unwrap();
        tokio::spawn(async move {
            let (mut io, _) = server.accept().await.unwrap();
            let _ = io.read(&mut [0u8; 1024]).await;
            let _ = io.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n").await;
            let _ = io.read(&mut [0u8; 1024]).await;
        });
        let why = open(&url).await.err().unwrap().to_string();
        assert!(why.contains("start the address with http://"), "{why}");
    }

    fn env(pairs: &'static [(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        move |name| pairs.iter().find(|p| p.0 == name).map(|p| p.1.to_string())
    }

    #[test]
    fn proxy_from_the_environment() {
        let api = Url::parse("https://api.example.com/v1").unwrap();
        let p = proxy_for(&api, env(&[("HTTPS_PROXY", "http://me:p%40ss@proxy.corp:3128/")])).unwrap().unwrap();
        assert_eq!((p.host.as_str(), p.port), ("proxy.corp", 3128));
        assert_eq!(p.auth.as_deref().map(String::as_str), Some("Basic bWU6cEBzcw=="));
        let p = proxy_for(&api, env(&[("https_proxy", "proxy.corp")])).unwrap().unwrap();
        assert!((p.host.as_str(), p.port, p.auth.is_none()) == ("proxy.corp", 80, true));
        for none in ["*", "api.example.com", ".example.com", "other, example.com:443"] {
            let list: &'static [(&str, &str)] = Box::leak(Box::new([("HTTPS_PROXY", "http://p:1"), ("NO_PROXY", none)]));
            assert!(proxy_for(&api, env(list)).unwrap().is_none(), "{none}");
        }
        assert!(proxy_for(&api, env(&[("HTTPS_PROXY", "http://p:1"), ("NO_PROXY", "ample.com,example.com:8443")])).unwrap().is_some());
        let local = Url::parse("http://localhost:11434/v1").unwrap();
        assert!(proxy_for(&local, env(&[("HTTPS_PROXY", "http://p:1")])).unwrap().is_none());
        let why = proxy_for(&api, env(&[("HTTPS_PROXY", "socks5://me:hunter2@p:1")])).err().unwrap().to_string();
        assert!(why.contains("HTTPS_PROXY") && !why.contains("hunter2"), "{why}");
        assert!(proxy_for(&api, env(&[])).unwrap().is_none());
    }

    #[tokio::test]
    async fn the_proxy_is_asked_to_connect_through() {
        let api = Url::parse("https://api.example.com/v1").unwrap();
        let proxy = Proxy { host: "p".into(), port: 1, auth: Some(Zeroizing::new("Basic eA==".into())) };
        for (answer, ok) in [("HTTP/1.1 200 Connection established\r\n\r\nTLS", true), ("HTTP/1.1 407 Auth\r\n\r\n", false)] {
            let (mut ours, mut theirs) = tokio::io::duplex(1024);
            theirs.write_all(answer.as_bytes()).await.unwrap();
            let got = tunnel(&mut ours, &api, &proxy).await;
            assert_eq!(got.is_ok(), ok, "{got:?}");
            assert!(ok || got.unwrap_err().to_string().contains("did not accept its user name and password"));
            let mut asked = [0u8; 1024];
            let n = theirs.read(&mut asked).await.unwrap();
            let asked = String::from_utf8_lossy(&asked[..n]);
            assert!(asked.starts_with("CONNECT api.example.com:443 HTTP/1.1\r\n") && asked.contains("Proxy-Authorization: Basic eA==\r\n"));
            if ok {
                // What follows the answer is left for TLS.
                let mut rest = [0u8; 3];
                ours.read_exact(&mut rest).await.unwrap();
                assert_eq!(&rest, b"TLS");
            }
        }
    }

    #[test]
    fn the_systems_certificates_are_trusted_too() {
        let system = rustls_native_certs::load_native_certs().certs.len();
        assert!(
            roots().len() >= webpki_roots::TLS_SERVER_ROOTS.len() && (system == 0 || roots().len() > webpki_roots::TLS_SERVER_ROOTS.len())
        );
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
