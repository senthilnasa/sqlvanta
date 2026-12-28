//! The HTTP tunnel. The client is tested against a relay made here, which
//! speaks the script's protocol and echoes what it is sent.
//!
//! The script itself is tested when these are set:
//!   SQLVANTA_TEST_TUNNEL_DIR       a folder the web servers serve as their root
//!   SQLVANTA_TEST_TUNNEL_URLS      comma-separated addresses of that root
//!   SQLVANTA_TEST_TUNNEL_PLAIN     an http:// one on this computer, for hostile requests
//!   SQLVANTA_TEST_TUNNEL_MYSQL     mysql://user:password@host:port as the web server sees it
//!   SQLVANTA_TEST_TUNNEL_POSTGRES  postgres://user:password@host:port/db, the same
//! With an https:// address of a test authority, name its certificate in
//! SSL_CERT_FILE.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ring::hmac;
use sqlvanta_core::db::{CancelToken, Cell, ExecOptions, StatementOutcome};
use sqlvanta_core::engine::{Connection, Session};
use sqlvanta_core::http_tunnel;
use sqlvanta_core::profile::{ConnectionProfile, HttpConfig};
use sqlvanta_core::tunnel::{apply_tunnel, Tunnel};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

fn via(url: &str, host: &str, port: u16) -> ConnectionProfile {
    ConnectionProfile {
        host: host.into(),
        port,
        connect_timeout_secs: 20,
        http_tunnel: HttpConfig { enabled: true, url: url.into() },
        ..Default::default()
    }
}

// ---------------------------------------------------------------------------
// A relay in place of the script
// ---------------------------------------------------------------------------

const KEY: &str = "0123456789abcdef0123456789abcdef-test-key";

/// What an open session is to write next.
enum Out {
    Data(Vec<u8>),
    Closed,
    Cut,
}

type Sessions = Arc<Mutex<HashMap<String, (u64, mpsc::UnboundedSender<Out>)>>>;

/// `answer` replaces every answer, to stand for something that is not the
/// script.
async fn fake_relay(answer: Option<&'static str>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://127.0.0.1:{}/t.php", listener.local_addr().unwrap().port());
    let sessions = Sessions::default();
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            tokio::spawn(fake_serve(socket, sessions.clone(), answer));
        }
    });
    url
}

/// The body of the next request on `socket`.
async fn read_request(socket: &mut TcpStream, got: &mut Vec<u8>) -> Option<Vec<u8>> {
    loop {
        if let Some(end) = got.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&got[..end]).to_ascii_lowercase();
            let length: usize = head.lines().find_map(|l| l.strip_prefix("content-length: "))?.parse().ok()?;
            if got.len() >= end + 4 + length {
                let body = got[end + 4..end + 4 + length].to_vec();
                got.drain(..end + 4 + length);
                return Some(body);
            }
        }
        let mut buffer = [0u8; 65536];
        match socket.read(&mut buffer).await {
            Ok(0) | Err(_) => return None,
            Ok(n) => got.extend_from_slice(&buffer[..n]),
        }
    }
}

async fn reply(socket: &mut TcpStream, status: &str, body: &str) {
    let text = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\n\r\n{body}", body.len());
    let _ = socket.write_all(text.as_bytes()).await;
}

fn frame(kind: u8, data: &[u8]) -> Vec<u8> {
    let mut payload = vec![kind];
    payload.extend((data.len() as u32).to_be_bytes());
    payload.extend_from_slice(data);
    [format!("{:x}\r\n", payload.len()).as_bytes(), &payload, b"\r\n"].concat()
}

async fn fake_serve(mut socket: TcpStream, sessions: Sessions, answer: Option<&'static str>) {
    let mut got = Vec::new();
    while let Some(body) = read_request(&mut socket, &mut got).await {
        if let Some(text) = answer {
            let status = if text == "missing" { "404 Not Found" } else { "200 OK" };
            reply(&mut socket, status, text).await;
            continue;
        }
        let end = body.iter().position(|b| *b == b'\n').unwrap();
        let line = std::str::from_utf8(&body[..end]).unwrap();
        let data = &body[end + 1..];
        let (signed, mac) = line.rsplit_once(' ').unwrap();
        let key = hmac::Key::new(hmac::HMAC_SHA256, KEY.as_bytes());
        let mac: Vec<u8> = (0..mac.len()).step_by(2).map(|i| u8::from_str_radix(&mac[i..i + 2], 16).unwrap()).collect();
        if hmac::verify(&key, &[signed.as_bytes(), b"\n", data].concat(), &mac).is_err() {
            reply(&mut socket, "403 Forbidden", "refused\n").await;
            continue;
        }
        let parts: Vec<&str> = signed.split(' ').collect();
        let [_, op, session, number, _, target] = parts[..] else { panic!("{signed}") };
        let number: u64 = number.parse().unwrap();
        match op {
            "test" if target == "db:1" => reply(&mut socket, "200 OK", "SQLVANTA ok\n").await,
            "test" => reply(&mut socket, "200 OK", "SQLVANTA error target\n").await,
            "open" => {
                let (to, mut from) = mpsc::unbounded_channel();
                sessions.lock().unwrap().insert(session.to_string(), (1, to));
                let _ = socket.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n").await;
                let _ = socket.write_all(&frame(b'R', b"")).await;
                while let Some(out) = from.recv().await {
                    let sent = match out {
                        Out::Data(d) => {
                            let mut wire = frame(b'K', b"");
                            d.chunks(65536).for_each(|c| wire.extend(frame(b'D', c)));
                            socket.write_all(&wire).await.is_ok()
                        }
                        Out::Closed => {
                            let _ = socket.write_all(&[frame(b'C', b""), b"0\r\n\r\n".to_vec()].concat()).await;
                            false
                        }
                        Out::Cut => false,
                    };
                    if !sent {
                        break;
                    }
                }
                sessions.lock().unwrap().remove(session);
                return;
            }
            "up" | "close" => {
                let answer = match sessions.lock().unwrap().get_mut(session) {
                    Some((next, to)) => {
                        assert_eq!(number, *next, "requests are numbered in order");
                        *next += 1;
                        let _ = to.send(match (op, data) {
                            ("close", _) | (_, b"quit") => Out::Closed,
                            (_, b"cut") => Out::Cut,
                            _ => Out::Data(data.to_vec()),
                        });
                        "SQLVANTA ok\n"
                    }
                    None => "SQLVANTA error gone\n",
                };
                reply(&mut socket, "200 OK", answer).await;
            }
            _ => panic!("{op}"),
        }
    }
}

async fn tunnel_to(url: &str) -> (TcpStream, Tunnel) {
    let (effective, tunnel) = apply_tunnel(&via(url, "db", 1), Some(KEY)).await.expect("the tunnel opens");
    assert_eq!(effective.host, "127.0.0.1");
    let socket = TcpStream::connect(("127.0.0.1", effective.port)).await.unwrap();
    (socket, tunnel.expect("a tunnel"))
}

/// Send `size` bytes and read them back, both at once.
async fn echo(socket: &mut TcpStream, size: usize, seed: u8) {
    let sent: Vec<u8> = (0..size).map(|i| (i % 251) as u8 ^ seed).collect();
    let mut back = vec![0; size];
    let (mut read, mut write) = socket.split();
    let (w, r) = tokio::join!(write.write_all(&sent), read.read_exact(&mut back));
    w.unwrap();
    r.unwrap();
    assert!(back == sent, "the bytes come back as sent, in order");
}

#[tokio::test]
async fn bytes_cross_the_tunnel_in_order() {
    let url = fake_relay(None).await;
    let (mut one, tunnel) = tunnel_to(&url).await;
    let mut two = TcpStream::connect(tunnel.local_addr()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(echo(&mut one, 3_000_000, 1), echo(&mut two, 700_000, 2));
        echo(&mut one, 1, 3).await;
        // The database closing ends the local connection.
        one.write_all(b"quit").await.unwrap();
        assert_eq!(one.read(&mut [0; 8]).await.unwrap(), 0);
    })
    .await
    .expect("in time");
    assert_eq!(tunnel.problem(), None);
    drop(tunnel);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(two.read(&mut [0; 8]).await.unwrap_or(0), 0, "dropping the tunnel closes its connections");
}

#[tokio::test]
async fn a_cut_answer_ends_the_connection_with_a_reason() {
    let url = fake_relay(None).await;
    let (mut socket, tunnel) = tunnel_to(&url).await;
    socket.write_all(b"cut").await.unwrap();
    let read = tokio::time::timeout(Duration::from_secs(10), socket.read(&mut [0; 8])).await.expect("closes");
    assert_eq!(read.unwrap_or(0), 0);
    let why = tunnel.problem().expect("a reason");
    assert!(why.contains("lost") || why.contains("midway"), "{why}");
}

#[tokio::test]
async fn refusals_say_why() {
    let fail = |url: String, host: &'static str, key: Option<&'static str>| async move {
        apply_tunnel(&via(&url, host, 1), key).await.expect_err("refused").to_string()
    };
    let url = fake_relay(None).await;
    let why = fail(url.clone(), "db", Some("another-key")).await;
    assert!(why.contains("refused") && why.contains("key") && !why.contains("another-key"), "{why}");
    let why = fail(url.clone(), "elsewhere", Some(KEY)).await;
    assert!(why.contains("another database address than elsewhere:1"), "{why}");
    let why = fail(url, "db", Some("")).await;
    assert!(why.contains("needs its key"), "{why}");

    for (answer, want) in [
        ("<?php echo 1;", "PHP is not enabled"),
        ("<html>Welcome</html>", "does not answer as the SQLvanta tunnel script"),
        ("missing", "HTTP 404"),
    ] {
        let why = fail(fake_relay(Some(answer)).await, "db", Some(KEY)).await;
        assert!(why.contains(want), "{answer}: {why}");
    }
    let why = fail("http://example.com/t.php".into(), "db", Some(KEY)).await;
    assert!(why.contains("https://"), "{why}");
}

#[test]
fn profiles() {
    let mut p = via("https://example.com/t.php", "localhost", 3306);
    p.validate().unwrap();
    assert!(p.tunnelled() && !p.on_this_computer() && !p.exposed(false));
    p.ssh.enabled = true;
    (p.ssh.host, p.ssh.username) = ("h".into(), "u".into());
    assert!(p.validate().unwrap_err().to_string().contains("not both"));
    p.ssh.enabled = false;
    p.http_tunnel.url = "http://example.com/t.php".into();
    assert!(p.validate().is_err());

    // An older file has no tunnel; the profile holds the address, never a key.
    let old: ConnectionProfile = serde_json::from_str(r#"{"name":"old","host":"db"}"#).unwrap();
    assert!(!old.http_tunnel.enabled && !old.tunnelled());
    let (p, password) = ConnectionProfile::from_url("x", "mysql://u:pw@localhost/db?http_tunnel=https%3A%2F%2Fx.example%2Ft.php").unwrap();
    assert!(p.http_tunnel.enabled && p.http_tunnel.url == "https://x.example/t.php" && password.as_deref() == Some("pw"));
    assert!(ConnectionProfile::from_url("x", "mysql://u@localhost/db?http_tunnel=http://x.example/t.php").is_err());
    assert!(!p.secret_suffixes().contains(&":http".to_string()), "the key is never shared or exported");
    assert!(p.credential_store_keys().contains(&format!("http:{}", p.id)));
}

// ---------------------------------------------------------------------------
// The script on real web servers
// ---------------------------------------------------------------------------

struct Web {
    dir: std::path::PathBuf,
    urls: Vec<String>,
}

fn web() -> Option<Web> {
    let dir = std::env::var_os("SQLVANTA_TEST_TUNNEL_DIR")?.into();
    let urls = std::env::var("SQLVANTA_TEST_TUNNEL_URLS").ok()?;
    Some(Web { dir, urls: urls.split(',').map(|u| u.trim_end_matches('/').to_string()).collect() })
}

/// The database from `var`, and a script for it under `name`.
fn database(web: &Web, var: &str, name: &str) -> Option<(ConnectionProfile, String, String)> {
    let (p, password) = ConnectionProfile::from_url("t", &std::env::var(var).ok()?).expect(var);
    let key = http_tunnel::new_key().to_string();
    let script = http_tunnel::script(&key, &p.host, p.port).unwrap();
    for folder in ["", "fcgi"] {
        std::fs::create_dir_all(web.dir.join(folder)).unwrap();
        std::fs::write(web.dir.join(folder).join(name), script.as_bytes()).unwrap();
    }
    Some((p, password.unwrap_or_default(), key))
}

async fn run(c: &mut Connection, sql: &str) -> Vec<StatementOutcome> {
    let options = ExecOptions { row_limit: 0, ..Default::default() };
    let out = c.execute_script(sql, &options, &CancelToken::new(), |_, _| {}).await;
    for o in &out {
        assert!(o.ok(), "{}: {:?}", o.sql.chars().take(80).collect::<String>(), o.error);
    }
    out
}

fn text(cell: &Cell) -> String {
    match cell {
        Cell::Text(t) => t.clone(),
        Cell::Int(n) => n.to_string(),
        Cell::UInt(n) => n.to_string(),
        other => panic!("{other:?}"),
    }
}

async fn value(c: &mut Connection, sql: &str) -> String {
    let out = run(c, sql).await;
    text(&out[0].result_sets[0].rows[0][0])
}

/// Queries, big data both ways, a transaction, several at once and a cancel.
async fn work_through(url: &str, p: &ConnectionProfile, password: &str, key: &str) {
    let mysql = p.engine == sqlvanta_core::profile::EngineKind::MySql;
    let mut p = p.clone();
    p.http_tunnel = HttpConfig { enabled: true, url: url.to_string() };
    p.connect_timeout_secs = 30;
    let started = std::time::Instant::now();
    Session::test_with_ssh(&p, Some(password), Some(key)).await.unwrap_or_else(|e| panic!("{url}: {e}"));
    let session = Session::connect_with_ssh(p.clone(), Some(password), Some(key)).await.unwrap_or_else(|e| panic!("{url}: {e}"));
    let mut c = session.dedicated(0).await.unwrap();
    assert_eq!(value(&mut c, "SELECT 40 + 2").await, "42");
    let connected = started.elapsed();
    let started = std::time::Instant::now();
    for i in 0..20 {
        assert_eq!(value(&mut c, &format!("SELECT {i}")).await, i.to_string());
    }
    let round = started.elapsed() / 20;

    // About 40 MB down.
    let rows = if mysql {
        "WITH d AS (SELECT 1 AS n UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4 UNION ALL SELECT 5 UNION ALL SELECT 6 \
         UNION ALL SELECT 7 UNION ALL SELECT 8 UNION ALL SELECT 9 UNION ALL SELECT 10) \
         SELECT REPEAT('x', 4000) FROM d a, d b, d c, d e"
    } else {
        "SELECT repeat('x', 4000) FROM generate_series(1, 10000)"
    };
    let started = std::time::Instant::now();
    let out = run(&mut c, rows).await;
    let down = started.elapsed();
    let set = &out[0].result_sets[0];
    assert_eq!(set.rows.len(), 10_000);
    assert!(set.rows.iter().all(|r| text(&r[0]).len() == 4000));

    // About 12 MB up, in one statement.
    if mysql {
        run(&mut c, "CREATE DATABASE IF NOT EXISTS oi_tunnel_scratch; USE oi_tunnel_scratch").await;
    }
    run(&mut c, "CREATE TEMPORARY TABLE oi_big (id INT PRIMARY KEY, v TEXT)").await;
    let values: Vec<String> = (0..3000).map(|i| format!("({i}, '{}')", "y".repeat(4000))).collect();
    let insert = format!("INSERT INTO oi_big VALUES {}", values.join(","));
    let started = std::time::Instant::now();
    assert_eq!(run(&mut c, &insert).await[0].affected_rows, 3000);
    let up = started.elapsed();
    let length = if mysql { "SELECT SUM(LENGTH(v)) FROM oi_big" } else { "SELECT sum(length(v)) FROM oi_big" };
    assert_eq!(value(&mut c, length).await, "12000000");

    run(&mut c, "BEGIN").await;
    run(&mut c, "DELETE FROM oi_big").await;
    assert_eq!(value(&mut c, "SELECT COUNT(*) FROM oi_big").await, "0");
    run(&mut c, "ROLLBACK").await;
    assert_eq!(value(&mut c, "SELECT COUNT(*) FROM oi_big").await, "3000");

    let many = (0..5).map(|i| {
        let session = &session;
        async move {
            let mut c = session.dedicated(0).await.unwrap();
            let sleep = if mysql { "SELECT SLEEP(3)" } else { "SELECT pg_sleep(3)" };
            run(&mut c, sleep).await;
            assert_eq!(value(&mut c, &format!("SELECT {i} * 11")).await, (i * 11).to_string());
        }
    });
    let started = std::time::Instant::now();
    futures_util::future::join_all(many).await;
    // One after the other would take 15 s. Apache starts more PHP processes only
    // once a second or so.
    assert!(started.elapsed() < Duration::from_secs(12), "they ran side by side: {:?}", started.elapsed());

    let id = c.id();
    let sleep = if mysql { "SELECT SLEEP(30)" } else { "SELECT pg_sleep(30)" };
    let cancel = CancelToken::new();
    let options = ExecOptions::default();
    let started = std::time::Instant::now();
    let (out, cancelled) = tokio::join!(c.execute_script(sleep, &options, &cancel, |_, _| {}), async {
        tokio::time::sleep(Duration::from_millis(700)).await;
        session.cancel(id).await
    });
    cancelled.expect("cancel goes through the tunnel");
    assert!(started.elapsed() < Duration::from_secs(10), "{out:?}");
    assert_eq!(value(&mut c, "SELECT 7").await, "7");

    // Longer than the script's keep-alive, with nothing to send.
    let quiet = if mysql { "SELECT SLEEP(23)" } else { "SELECT pg_sleep(23)" };
    run(&mut c, quiet).await;
    if mysql {
        run(&mut c, "DROP DATABASE oi_tunnel_scratch").await;
    }
    drop(c);
    session.disconnect().await;
    eprintln!("{url} {:?}: connect {connected:?}, round trip {round:?}, 40 MB down {down:?}, 12 MB up {up:?}", p.engine);
}

#[tokio::test]
async fn the_script_relays_mysql() {
    let Some(web) = web() else {
        eprintln!("skipped: SQLVANTA_TEST_TUNNEL_DIR not set");
        return;
    };
    let Some((p, password, key)) = database(&web, "SQLVANTA_TEST_TUNNEL_MYSQL", "oi_mysql.php") else { return };
    for url in &web.urls {
        work_through(&format!("{url}/oi_mysql.php"), &p, &password, &key).await;
    }
}

#[tokio::test]
async fn the_script_relays_postgres() {
    let Some(web) = web() else { return };
    let Some((p, password, key)) = database(&web, "SQLVANTA_TEST_TUNNEL_POSTGRES", "oi_pg.php") else { return };
    for url in &web.urls {
        work_through(&format!("{url}/oi_pg.php"), &p, &password, &key).await;
    }
}

/// The answer to one hand-made request.
async fn post(url: &str, body: &[u8]) -> (u16, Vec<u8>) {
    let rest = url.strip_prefix("http://").expect("an http:// address");
    let (authority, path) = rest.split_once('/').unwrap();
    let mut socket = TcpStream::connect(authority).await.unwrap();
    let head = format!("POST /{path} HTTP/1.0\r\nHost: {authority}\r\nContent-Length: {}\r\n\r\n", body.len());
    socket.write_all(head.as_bytes()).await.unwrap();
    socket.write_all(body).await.unwrap();
    let mut answer = Vec::new();
    socket.read_to_end(&mut answer).await.unwrap();
    let end = answer.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let status = String::from_utf8_lossy(&answer[9..12]).parse().unwrap();
    (status, answer[end + 4..].to_vec())
}

fn signed(key: &str, op: &str, session: &str, number: u64, time: i64, target: &str, data: &[u8]) -> Vec<u8> {
    let line = format!("SQLVANTA1 {op} {session} {number} {time} {target}");
    let key = hmac::Key::new(hmac::HMAC_SHA256, key.as_bytes());
    let mac = hmac::sign(&key, &[line.as_bytes(), b"\n", data].concat());
    let mac: String = mac.as_ref().iter().map(|b| format!("{b:02x}")).collect();
    [format!("{line} {mac}\n").as_bytes(), data].concat()
}

#[tokio::test]
async fn the_script_refuses() {
    let Some(web) = web() else { return };
    let Ok(plain) = std::env::var("SQLVANTA_TEST_TUNNEL_PLAIN") else { return };
    let Some((p, _, key)) = database(&web, "SQLVANTA_TEST_TUNNEL_MYSQL", "oi_refuse.php") else { return };
    let url = format!("{}/oi_refuse.php", plain.trim_end_matches('/'));
    let target = format!("{}:{}", p.host, p.port);
    let now = chrono::Utc::now().timestamp();
    let id = |n: u8| {
        format!("{n:x}").repeat(32)[..24].to_string()
            + &http_tunnel::new_key().bytes().take(4).map(|b| format!("{b:02x}")).collect::<String>()
    };
    let refused = (403, b"refused\n".to_vec());

    // A good request, once.
    let good = signed(&key, "test", &id(1), 0, now, &target, b"");
    assert_eq!(post(&url, &good).await, (200, b"SQLVANTA ok\n".to_vec()));
    assert_eq!(post(&url, &good).await, refused, "replayed");

    let wrong = signed("not-the-key-not-the-key-not-the-key", "test", &id(2), 0, now, &target, b"");
    assert_eq!(post(&url, &wrong).await, refused, "wrong key");
    let mut altered = signed(&key, "test", &id(3), 0, now, &target, b"");
    let at = altered.iter().position(|b| *b == b':').unwrap() + 1;
    altered[at] ^= 1;
    assert_eq!(post(&url, &altered).await, refused, "altered");
    for stale in [now - 400, now + 400] {
        assert_eq!(post(&url, &signed(&key, "test", &id(4), 0, stale, &target, b"")).await, refused, "stale");
    }
    for junk in [&b""[..], b"hello", b"SQLVANTA1 test\n"] {
        assert_eq!(post(&url, junk).await, refused);
    }
    assert_eq!(post(&url, &vec![b'a'; 1_200_000]).await, refused, "too big");
    let elsewhere = signed(&key, "test", &id(5), 0, now, "127.0.0.1:22", b"");
    assert_eq!(post(&url, &elsewhere).await, (200, b"SQLVANTA error target\n".to_vec()), "another target");
    let gone = signed(&key, "up", &id(6), 1, now, &target, b"x");
    assert_eq!(post(&url, &gone).await, (200, b"SQLVANTA error gone\n".to_vec()));

    // In a session: each number once, and only as signed.
    let session = id(7);
    let (authority, path) = url.strip_prefix("http://").unwrap().split_once('/').unwrap();
    let mut open = TcpStream::connect(authority).await.unwrap();
    let body = signed(&key, "open", &session, 0, now, &target, b"");
    let head = format!("POST /{path} HTTP/1.1\r\nHost: {authority}\r\nContent-Length: {}\r\n\r\n", body.len());
    open.write_all(&[head.as_bytes(), &body].concat()).await.unwrap();
    let mut answer = Vec::new();
    while !answer.windows(5).any(|w| w == b"R\0\0\0\0") {
        let mut buffer = [0; 1024];
        let n = tokio::time::timeout(Duration::from_secs(10), open.read(&mut buffer)).await.expect("ready").unwrap();
        assert!(n > 0, "{}", String::from_utf8_lossy(&answer));
        answer.extend_from_slice(&buffer[..n]);
    }
    assert_eq!(post(&url, &body).await, refused, "the same session twice");
    let ok = (200, b"SQLVANTA ok\n".to_vec());
    // Too short to be a packet the server would answer.
    let first = signed(&key, "up", &session, 1, now, &target, &[1, 0]);
    assert_eq!(post(&url, &signed(&key, "up", &session, 2, now, &target, b"x")).await, refused, "out of order");
    assert_eq!(post(&url, &first).await, ok);
    assert_eq!(post(&url, &first).await, refused, "replayed upload");
    let mut changed = signed(&key, "up", &session, 2, now, &target, &[0, 0]);
    *changed.last_mut().unwrap() = 9;
    assert_eq!(post(&url, &changed).await, refused, "altered upload");
    assert_eq!(post(&url, &signed(&key, "close", &session, 2, now, &target, b"")).await, ok);
    assert_eq!(post(&url, &first).await, (200, b"SQLVANTA error gone\n".to_vec()), "after the end");

    // The script as shipped refuses everything.
    std::fs::write(web.dir.join("oi_placeholder.php"), http_tunnel::SCRIPT).unwrap();
    let url = format!("{}/oi_placeholder.php", plain.trim_end_matches('/'));
    assert_eq!(post(&url, &signed("PUT-THE-KEY-HERE", "test", &id(8), 0, now, "localhost:3306", b"")).await, refused);
}
