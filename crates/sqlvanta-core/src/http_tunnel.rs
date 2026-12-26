//! HTTP tunnelling for a database whose port is closed, as on shared web
//! hosting: a PHP script on the web server ([`SCRIPT`]) relays bytes to one
//! database, and a local port stands in for the server, as with SSH. The
//! engine drivers, transactions and database TLS work unchanged through it.
//!
//! # Protocol
//!
//! Every request is a `POST` whose body is one line and then the bytes to
//! send: `SQLVANTA1 <op> <session> <number> <time> <host:port> <mac>`. The mac
//! is HMAC-SHA256 of the rest of the line, a newline and the bytes, so the key
//! never travels. For each local connection one `open` request stays open and
//! streams the database's bytes back as frames (a type byte, a length of four
//! bytes, the data); uploads go in further `up` requests, numbered from 1 and
//! each answered when the database has taken it; `close` ends the session.
//! `test` checks the script, the key and the database without a session.
//!
//! The script accepts a session id once and each number once, and refuses a
//! time more than five minutes off.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use rand::RngCore;
use ring::hmac;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use zeroize::Zeroizing;

use crate::assist::http::{self, Conn, Response, Url};
use crate::tunnel::Tunnel;
use crate::{Error, Result};

/// The script to upload, with a placeholder for the key.
pub const SCRIPT: &str = include_str!("http_tunnel.php");
pub const FILE_NAME: &str = "sqlvanta_tunnel.php";
/// Environment variable with the key, for connections that have none saved.
pub const KEY_ENV: &str = "SQLVANTA_TUNNEL_KEY";

/// Uploaded in one request at most; web servers limit the size of one.
const UPLOAD: usize = 256 * 1024;
/// The script writes something at least every 15 seconds.
const SILENCE: Duration = Duration::from_secs(45);
/// How long an upload may wait for the database to take it.
const TAKEN: Duration = Duration::from_secs(100);
/// An upload not taken after this long is probably waiting for a PHP process.
const SLOW: Duration = Duration::from_secs(8);
/// Largest piece the script sends is 64 KiB.
const MAX_FRAME: usize = 1 << 20;

/// A new random key for a script.
pub fn new_key() -> Zeroizing<String> {
    let mut bytes = Zeroizing::new([0u8; 32]);
    rand::rngs::OsRng.fill_bytes(&mut *bytes);
    Zeroizing::new(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(*bytes))
}

/// The script with the key and the one database it may reach filled in.
pub fn script(key: &str, host: &str, port: u16) -> Result<Zeroizing<String>> {
    let host = host.trim();
    if key.len() < 32 || !key.chars().all(|c| c.is_ascii_alphanumeric() || "-_".contains(c)) {
        return Err(Error::invalid("The key must be at least 32 letters, digits, - or _"));
    }
    if host.is_empty() || port == 0 || !host.chars().all(|c| c.is_ascii_alphanumeric() || "-_.:".contains(c)) {
        return Err(Error::invalid("The script needs the database's host name or address and port (on the Server page)"));
    }
    let text = SCRIPT
        .replacen("'PUT-THE-KEY-HERE'", &format!("'{key}'"), 1)
        .replacen("const DB_HOST = 'localhost';", &format!("const DB_HOST = '{host}';"), 1)
        .replacen("const DB_PORT = 3306;", &format!("const DB_PORT = {port};"), 1);
    Ok(Zeroizing::new(text))
}

/// The script's address, checked: `https://`, or `http://` on this computer.
pub fn address(url: &str) -> Result<Url> {
    Url::parse(url.trim()).map_err(|e| Error::Invalid(format!("HTTP tunnel: {e}")))
}

/// What every request of one tunnel needs.
struct Script {
    url: Url,
    key: hmac::Key,
    /// The database as the script names it.
    target: String,
}

/// Why a request did not go through.
struct Failed(String);

impl Script {
    fn body(&self, op: &str, session: &str, number: u64, data: &[u8]) -> Vec<u8> {
        let line = format!("SQLVANTA1 {op} {session} {number} {} {}", chrono::Utc::now().timestamp(), self.target);
        let mut signed = hmac::Context::with_key(&self.key);
        signed.update(line.as_bytes());
        signed.update(b"\n");
        signed.update(data);
        let mac = hex(signed.sign().as_ref());
        let mut body = Vec::with_capacity(line.len() + mac.len() + data.len() + 2);
        body.extend_from_slice(line.as_bytes());
        body.push(b' ');
        body.extend_from_slice(mac.as_bytes());
        body.push(b'\n');
        body.extend_from_slice(data);
        body
    }

    fn head(&self, length: usize, keep: bool) -> String {
        let path = if self.url.path.is_empty() { "/" } else { &self.url.path };
        format!(
            "POST {path} HTTP/1.1\r\nHost: {}\r\nUser-Agent: SQLvanta\r\nContent-Type: application/octet-stream\r\n\
             Accept-Encoding: identity\r\nConnection: {}\r\nContent-Length: {length}\r\n\r\n",
            self.url.authority(),
            if keep { "keep-alive" } else { "close" }
        )
    }

    /// Send one request, on `conn` if it is still usable. Sending it twice is
    /// harmless: the script takes each number once.
    async fn post(&self, conn: Option<Conn>, body: &[u8], keep: bool, idle: Duration) -> std::result::Result<Response, Failed> {
        let head = self.head(body.len(), keep);
        if let Some(conn) = conn {
            if let Ok(r) = http::request(conn, &self.url, &head, body, idle).await {
                return Ok(r);
            }
        }
        let fail = |e: crate::assist::AssistError| {
            let mut why = e.to_string();
            if why.contains("certificate") {
                why.push_str(". The web server's certificate is not trusted by this computer");
            }
            Failed(why)
        };
        let conn = http::open(&self.url).await.map_err(fail)?;
        http::request(conn, &self.url, &head, body, idle).await.map_err(fail)
    }

    /// Why the answer is not one from the script, if it is not.
    fn check_status(&self, r: &Response) -> std::result::Result<(), Failed> {
        Err(Failed(match r.status {
            200 => return Ok(()),
            403 => {
                let off = r.date.as_deref().and_then(|d| chrono::DateTime::parse_from_rfc2822(d).ok());
                let off = off.map_or(0, |d| (chrono::Utc::now().timestamp() - d.timestamp()).abs());
                if off > 240 {
                    format!("the clocks of this computer and the web server differ by {} minutes; set them right", off / 60)
                } else {
                    "the script refused the request. Is the key the one in the script on the server? Save the script again and \
                     upload it (a script with its placeholder key refuses everything)"
                        .into()
                }
            }
            404 => "there is no script at this address (HTTP 404)".into(),
            301 | 302 | 307 | 308 => {
                format!("the web server redirects to {}; use that address", r.location.as_deref().unwrap_or("another address"))
            }
            status => format!("the web server answered HTTP {status}"),
        }))
    }

    /// Send a short request and read its `SQLVANTA ...` answer.
    async fn ask(&self, conn: Option<Conn>, body: &[u8], idle: Duration) -> std::result::Result<(String, Option<Conn>), Failed> {
        let mut r = self.post(conn, body, true, idle).await?;
        self.check_status(&r)?;
        let mut text = Vec::new();
        while let Some(more) = r.chunk().await.map_err(|e| Failed(e.to_string()))? {
            text.extend(more);
            if text.len() > 4096 {
                break;
            }
        }
        let answer = std::str::from_utf8(&text).ok().and_then(|t| t.strip_prefix("SQLVANTA ")).map(|t| t.trim().to_string());
        match answer {
            Some(a) => Ok((a, r.into_conn())),
            None => Err(Failed(not_the_script(&text).into())),
        }
    }

    fn explain(&self, code: &str) -> String {
        match code {
            "target" => format!(
                "the script on the server allows another database address than {}. Correct host and port, or save the script again",
                self.target
            ),
            "busy" => "too many tunnel connections are open (MAX_SESSIONS in the script)".into(),
            "unreachable" => format!("the web server cannot reach the database at {}", self.target),
            "setup" => "the script cannot keep its session files or open a local port: set STATE_DIR in it to a folder PHP may \
                        write to, and ask the host to allow local sockets"
                .into(),
            "gone" => "the script's session has ended".into(),
            _ => "the script gave an answer this version does not know; save and upload the script again".into(),
        }
    }
}

fn not_the_script(text: &[u8]) -> &'static str {
    if text.windows(5).any(|w| w == b"<?php") {
        "the web server shows the script instead of running it: PHP is not enabled there"
    } else {
        "the address does not answer as the SQLvanta tunnel script"
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn session_id() -> String {
    let mut bytes = [0u8; 16];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    hex(&bytes)
}

/// Open the tunnel: check script, key and database, then listen on a local
/// port. Each connection to it is one session of the script.
pub async fn open(url: &str, key: Option<&str>, host: &str, port: u16, timeout: Duration) -> Result<Tunnel> {
    let url = address(url)?;
    let from_env = || std::env::var(KEY_ENV).ok().map(Zeroizing::new);
    let key = key.filter(|k| !k.is_empty()).map(|k| Zeroizing::new(k.to_string())).or_else(from_env).unwrap_or_default();
    if key.trim().is_empty() {
        return Err(Error::invalid(format!(
            "The HTTP tunnel needs its key: enter it on the HTTP page, or set the environment variable {KEY_ENV}"
        )));
    }
    let script =
        Arc::new(Script { key: hmac::Key::new(hmac::HMAC_SHA256, key.trim().as_bytes()), target: format!("{}:{port}", host.trim()), url });
    let at = format!("the HTTP tunnel at {}", script.url.authority());

    let body = script.body("test", &session_id(), 0, &[]);
    let answer = tokio::time::timeout(timeout, script.ask(None, &body, timeout)).await.map_err(|_| Error::Timeout(at.clone()))?;
    let why = match answer {
        Ok((a, _)) if a == "ok" => None,
        Ok((a, _)) => Some(script.explain(a.strip_prefix("error ").unwrap_or_default())),
        Err(Failed(why)) => Some(why),
    };
    if let Some(reason) = why {
        return Err(Error::Connect { target: at, reason });
    }

    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .map_err(|e| Error::Connect { target: at.clone(), reason: format!("cannot open a local port: {e}") })?;
    let local_addr: SocketAddr = listener.local_addr()?;
    let (shutdown, mut stop) = watch::channel(false);
    let problem = Arc::new(Mutex::new(None));
    let seen = problem.clone();
    let task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = stop.changed() => break,
                accepted = listener.accept() => {
                    let Ok((socket, _)) = accepted else { continue };
                    let (script, seen, at) = (script.clone(), seen.clone(), at.clone());
                    let mut stop = stop.clone();
                    tokio::spawn(async move {
                        tokio::select! {
                            _ = stop.changed() => {}
                            r = serve(&script, socket, timeout, &seen) => if let Err(Failed(why)) = r {
                                tracing::warn!("{at}: {why}");
                                *seen.lock().unwrap_or_else(|e| e.into_inner()) = Some(format!("Cannot connect to {at}: {why}"));
                            },
                        }
                    });
                }
            }
        }
    });
    Ok(Tunnel::from_parts(local_addr, shutdown, task, problem))
}

/// The pieces of the long answer.
struct Frames {
    response: Response,
    got: Vec<u8>,
}

impl Frames {
    /// The next piece; `None` when the answer ends between two pieces.
    async fn next(&mut self) -> std::result::Result<Option<(u8, Vec<u8>)>, Failed> {
        loop {
            if let [kind, a, b, c, d, rest @ ..] = self.got.as_slice() {
                let length = u32::from_be_bytes([*a, *b, *c, *d]) as usize;
                if !matches!(kind, b'R' | b'D' | b'K' | b'C' | b'E') || length > MAX_FRAME {
                    return Err(Failed(not_the_script(&self.got).into()));
                }
                if rest.len() >= length {
                    let (kind, data) = (*kind, rest[..length].to_vec());
                    self.got.drain(..5 + length);
                    return Ok(Some((kind, data)));
                }
            }
            match self.response.chunk().await.map_err(|e| Failed(format!("the connection to the web server was lost ({e})")))? {
                Some(more) => self.got.extend(more),
                None if self.got.is_empty() => return Ok(None),
                None => return Err(Failed(not_the_script(&self.got).into())),
            }
        }
    }
}

/// One local connection: one session of the script.
async fn serve(
    script: &Script,
    mut socket: TcpStream,
    timeout: Duration,
    problem: &Mutex<Option<String>>,
) -> std::result::Result<(), Failed> {
    let session = session_id();
    let _ = socket.set_nodelay(true);
    let start = async {
        let body = script.body("open", &session, 0, &[]);
        let response = script.post(None, &body, false, SILENCE).await?;
        script.check_status(&response)?;
        let mut frames = Frames { response, got: Vec::new() };
        match frames.next().await? {
            Some((b'R', _)) => Ok(frames),
            Some((b'E', code)) => Err(Failed(script.explain(&String::from_utf8_lossy(&code)))),
            _ => Err(Failed(not_the_script(&frames.got).into())),
        }
    };
    let mut frames = tokio::time::timeout(timeout, start).await.map_err(|_| {
        Failed(
            "no answer in time. The web server may have no free PHP process (each connection holds one), or something on the \
             way holds the answer back"
                .into(),
        )
    })??;
    // An earlier failure says nothing about what goes wrong from here on.
    *problem.lock().unwrap_or_else(|e| e.into_inner()) = None;

    let (mut from_client, mut to_client) = socket.split();
    let down = async {
        loop {
            match frames.next().await? {
                Some((b'D', data)) => {
                    if to_client.write_all(&data).await.is_err() {
                        return Ok(());
                    }
                }
                Some((b'K', _)) => {}
                Some((b'C', _)) => break,
                _ => return Err(Failed("the web server ended the connection midway".into())),
            }
        }
        let _ = to_client.shutdown().await;
        Ok(())
    };
    let up = async {
        let mut buffer = vec![0u8; UPLOAD];
        let mut conn = None;
        for number in 1.. {
            let read = from_client.read(&mut buffer).await.unwrap_or(0);
            let op = if read == 0 { "close" } else { "up" };
            let body = script.body(op, &session, number, &buffer[..read]);
            let mut asked = std::pin::pin!(script.ask(conn.take(), &body, TAKEN));
            let (answer, kept) = match tokio::time::timeout(SLOW, asked.as_mut()).await {
                Ok(done) => done?,
                Err(_) => {
                    // Told now: the database may give up on the connection first.
                    *problem.lock().unwrap_or_else(|e| e.into_inner()) = Some(
                        "The HTTP tunnel is slow to take what is sent. The web server may have no free PHP process: each open \
                         connection holds one, and sending needs one more. Close some tabs or connections"
                            .into(),
                    );
                    asked.await?
                }
            };
            conn = kept;
            if read == 0 {
                break;
            }
            if answer == "error gone" {
                // The database closed: the other direction says so.
                tokio::time::sleep(SILENCE).await;
            }
            if answer != "ok" {
                return Err(Failed(script.explain(answer.strip_prefix("error ").unwrap_or_default())));
            }
        }
        Ok(())
    };
    tokio::select! {
        r = down => r,
        r = up => r,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_script_is_filled_in_safely() {
        assert!(SCRIPT.contains("'PUT-THE-KEY-HERE'") && SCRIPT.contains("strlen(SQLVANTA_KEY) < 32"));
        let key = new_key();
        assert_eq!(key.len(), 43);
        assert_ne!(*key, *new_key());
        let text = script(&key, " db.internal ", 5432).unwrap();
        assert!(text.contains(&format!("const SQLVANTA_KEY = '{}';", *key)));
        assert!(text.contains("const DB_HOST = 'db.internal';") && text.contains("const DB_PORT = 5432;"));
        assert!(!text.contains("PUT-THE-KEY-HERE"));
        for (key, host, port) in [
            ("short", "db", 1),
            (&format!("{}'", *key), "db", 1),
            (key.as_str(), "db'; system('id'); //", 1),
            (key.as_str(), "", 1),
            (key.as_str(), "db", 0),
        ] {
            assert!(script(key, host, port).is_err(), "{host} {port}");
        }
    }

    #[test]
    fn plain_http_is_for_this_computer_only() {
        assert!(address("https://example.com/t.php").is_ok());
        assert!(address("http://localhost:8080/t.php").is_ok());
        for bad in ["http://example.com/t.php", "example.com/t.php", "https://key@example.com/t.php", "https://x.com/t.php?key=a"] {
            let why = address(bad).unwrap_err().to_string();
            assert!(why.starts_with("HTTP tunnel: "), "{bad}: {why}");
        }
    }

    /// RFC 4231, test case 2, so that the mac is what PHP's `hash_hmac` makes.
    #[test]
    fn requests_are_signed() {
        let key = hmac::Key::new(hmac::HMAC_SHA256, b"Jefe");
        let tag = hmac::sign(&key, b"what do ya want for nothing?");
        assert_eq!(hex(tag.as_ref()), "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843");
        let s = Script { url: address("https://x.example/t.php").unwrap(), key, target: "db:1".into() };
        let body = s.body("up", &"a".repeat(32), 7, b"data\nmore");
        let end = body.iter().position(|b| *b == b'\n').unwrap();
        let line = std::str::from_utf8(&body[..end]).unwrap();
        let (line, mac) = line.rsplit_once(' ').unwrap();
        assert!(line.starts_with(&format!("SQLVANTA1 up {} 7 ", "a".repeat(32))) && line.ends_with(" db:1"), "{line}");
        let signed = [line.as_bytes(), b"\n", b"data\nmore"].concat();
        assert_eq!(mac, hex(hmac::sign(&s.key, &signed).as_ref()));
        assert_eq!(&body[end + 1..], b"data\nmore");
    }
}
