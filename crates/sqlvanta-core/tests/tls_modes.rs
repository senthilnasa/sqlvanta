//! "Required" never falls back to plain TCP, "Preferred" does when the server
//! cannot encrypt. Small fake servers stand in for one that refuses TLS, as an
//! attacker on the way would.

use std::sync::{Arc, Mutex};

use sqlvanta_core::engine::Session;
use sqlvanta_core::profile::{ConnectionProfile, EngineKind, SslMode};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// What clients sent after being told that there is no TLS.
type Sent = Arc<Mutex<Vec<Vec<u8>>>>;

async fn read_some(s: &mut TcpStream) -> Vec<u8> {
    let mut buf = vec![0; 4096];
    let n = tokio::time::timeout(std::time::Duration::from_secs(3), s.read(&mut buf)).await;
    buf.truncate(n.ok().and_then(|r| r.ok()).unwrap_or(0));
    buf
}

/// A server greeting a MySQL client without the TLS capability.
fn mysql_greeting() -> Vec<u8> {
    let mut p = vec![10];
    p.extend(b"8.0.0\0");
    p.extend(1u32.to_le_bytes());
    p.extend(b"abcdefgh\0");
    // Long password, protocol 4.1, secure connection; no CLIENT_SSL.
    p.extend(0x8201u16.to_le_bytes());
    p.push(45);
    p.extend(2u16.to_le_bytes());
    // Plugin authentication.
    p.extend(0x0008u16.to_le_bytes());
    p.push(21);
    p.extend([0; 10]);
    p.extend(b"ijklmnopqrst\0mysql_native_password\0");
    let mut packet = (p.len() as u32).to_le_bytes()[..3].to_vec();
    packet.push(0);
    packet.extend(p);
    packet
}

/// A SQL Server pre-login answer saying that encryption is not supported.
fn mssql_prelogin() -> Vec<u8> {
    let body = [0u8, 0, 11, 0, 6, 1, 0, 17, 0, 1, 0xff, 16, 0, 0, 0, 0, 0, 2];
    let mut packet = vec![4, 1, 0, 8 + body.len() as u8, 0, 0, 1, 0];
    packet.extend(body);
    packet
}

async fn server(engine: EngineKind) -> (u16, Sent) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let sent: Sent = Default::default();
    let seen = sent.clone();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = listener.accept().await {
            match engine {
                EngineKind::MySql => s.write_all(&mysql_greeting()).await.unwrap(),
                EngineKind::Postgres => {
                    let first = read_some(&mut s).await;
                    // SSLRequest: say no. Anything else already is plain text.
                    if first.get(4..8) == Some(&[0x04, 0xd2, 0x16, 0x2f]) {
                        s.write_all(b"N").await.unwrap();
                    } else {
                        seen.lock().unwrap().push(first);
                        continue;
                    }
                }
                _ => {
                    read_some(&mut s).await;
                    s.write_all(&mssql_prelogin()).await.unwrap();
                }
            }
            let next = read_some(&mut s).await;
            if !next.is_empty() {
                seen.lock().unwrap().push(next);
            }
        }
    });
    (port, sent)
}

/// Whether any of it is a login sent in the clear.
fn logged_in_plainly(engine: EngineKind, sent: &[Vec<u8>]) -> bool {
    match engine {
        // LOGIN7 packet.
        EngineKind::SqlServer => sent.iter().any(|m| m[0] == 0x10),
        _ => !sent.is_empty(),
    }
}

/// The error, and what was sent after the refusal.
async fn attempt(engine: EngineKind, mode: SslMode) -> (String, Vec<Vec<u8>>) {
    let (port, sent) = server(engine).await;
    let p = ConnectionProfile { engine, port, username: "app".into(), ssl_mode: mode, connect_timeout_secs: 3, ..Default::default() };
    let error = Session::test(&p, Some("not-a-real-password")).await.err().map(|e| e.to_string()).unwrap_or_default();
    // The server may note what it read a moment after the client gave up.
    for _ in 0..50 {
        if !sent.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let sent = sent.lock().unwrap();
    (error, sent.clone())
}

#[tokio::test(flavor = "multi_thread")]
async fn required_never_falls_back() {
    for engine in [EngineKind::MySql, EngineKind::Postgres, EngineKind::SqlServer] {
        for mode in [SslMode::Required, SslMode::VerifyIdentity] {
            let (error, sent) = attempt(engine, mode).await;
            assert!(!error.is_empty() && !logged_in_plainly(engine, &sent), "{engine:?} {mode:?}: {error}");
            // SQL Server's client goes on with a TLS hello inside a pre-login
            // packet: proof that it got as far as encrypting.
            if engine == EngineKind::SqlServer {
                assert!(sent.first().is_some_and(|m| m[0] == 0x12), "{mode:?}: {error}");
            }
        }
    }
    // The fake servers do reach the fallback: otherwise the above proves little.
    // (The SQL Server client only falls back on a TLS or protocol error, which
    // a closed connection is not.)
    for engine in [EngineKind::MySql, EngineKind::Postgres] {
        let (error, sent) = attempt(engine, SslMode::Preferred).await;
        assert!(logged_in_plainly(engine, &sent), "{engine:?}: {error}");
    }
}
