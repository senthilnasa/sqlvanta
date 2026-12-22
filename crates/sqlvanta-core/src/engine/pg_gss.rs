//! Kerberos sign-in for PostgreSQL. The driver has no GSSAPI, so the start of
//! the connection (TLS and authentication) is done here; the driver then
//! talks through a pipe to a server that has already accepted it.

use std::sync::Arc;

use rustls::pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream};
use tokio::net::TcpStream;
use tokio::sync::oneshot;
use tokio_postgres::config::SslMode as PgSslMode;
use tokio_postgres::{Client, Config, NoTls};

use crate::krb::Context;
use crate::profile::{ConnectionProfile, SslMode};
use crate::{Error, Result};

trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

const SSL_REQUEST: [u8; 8] = [0, 0, 0, 8, 0x04, 0xd2, 0x16, 0x2f];
const MAX_MESSAGE: usize = 1 << 20;

fn io(e: std::io::Error) -> String {
    e.to_string()
}

async fn open_stream(profile: &ConnectionProfile, tls: Option<rustls::ClientConfig>) -> std::result::Result<Box<dyn Stream>, String> {
    let mut tcp = TcpStream::connect((profile.host.trim(), profile.port)).await.map_err(io)?;
    let _ = tcp.set_nodelay(true);
    let Some(tls) = tls else { return Ok(Box::new(tcp)) };
    tcp.write_all(&SSL_REQUEST).await.map_err(io)?;
    let answer = tcp.read_u8().await.map_err(io)?;
    if answer != b'S' {
        return match profile.ssl_mode {
            SslMode::Preferred => Ok(Box::new(tcp)),
            _ => Err("the server does not offer TLS".into()),
        };
    }
    // The real server's name, also through a tunnel.
    let name = ServerName::try_from(profile.endpoint().0.to_string()).map_err(|e| e.to_string())?;
    let stream = tokio_rustls::TlsConnector::from(Arc::new(tls)).connect(name, tcp).await.map_err(io)?;
    Ok(Box::new(stream))
}

/// One backend message: its type and the whole message.
async fn read_message<S: AsyncRead + Unpin>(s: &mut S) -> std::result::Result<(u8, Vec<u8>), String> {
    let tag = s.read_u8().await.map_err(io)?;
    let length = s.read_u32().await.map_err(io)?;
    if !(4..=MAX_MESSAGE as u32).contains(&length) {
        return Err("the server sent an unreadable message".into());
    }
    let mut all = vec![0; length as usize + 1];
    all[0] = tag;
    all[1..5].copy_from_slice(&length.to_be_bytes());
    s.read_exact(&mut all[5..]).await.map_err(io)?;
    Ok((tag, all))
}

async fn send_token(server: &mut Box<dyn Stream>, token: &[u8]) -> std::result::Result<(), String> {
    let mut m = Vec::with_capacity(token.len() + 5);
    m.push(b'p');
    m.extend((token.len() as u32 + 4).to_be_bytes());
    m.extend(token);
    server.write_all(&m).await.map_err(io)?;
    server.flush().await.map_err(io)
}

/// Pass the driver's startup on, sign in, and answer it with the result.
async fn authenticate(
    driver: &mut DuplexStream,
    server: &mut Box<dyn Stream>,
    service: &str,
    host: &str,
) -> std::result::Result<(), String> {
    let length = driver.read_u32().await.map_err(io)?;
    if !(8..=MAX_MESSAGE as u32).contains(&length) {
        return Err("unreadable startup message".into());
    }
    let mut startup = vec![0; length as usize];
    startup[..4].copy_from_slice(&length.to_be_bytes());
    driver.read_exact(&mut startup[4..]).await.map_err(io)?;
    server.write_all(&startup).await.map_err(io)?;
    server.flush().await.map_err(io)?;

    let mut context: Option<(Context, bool)> = None;
    loop {
        let (tag, message) = read_message(server).await?;
        if tag != b'R' || message.len() < 9 {
            // An error, or a protocol notice: the driver reads it.
            driver.write_all(&message).await.map_err(io)?;
            if tag == b'E' {
                return Ok(());
            }
            continue;
        }
        match u32::from_be_bytes([message[5], message[6], message[7], message[8]]) {
            // GSS (7) or SSPI (9): start. GSS continue (8).
            code @ (7..=9) => {
                if context.is_none() {
                    context = Some((Context::new(service, host).map_err(|e| e.to_string())?, false));
                }
                let (c, complete) = context.as_mut().expect("just made");
                let step = c.step((code == 8).then(|| &message[9..])).map_err(|e| e.to_string())?;
                *complete = step.complete;
                if !step.token.is_empty() {
                    send_token(server, &step.token).await?;
                }
            }
            0 => {
                // With mutual authentication the server has to prove itself.
                if context.as_ref().is_some_and(|(_, complete)| !complete) {
                    return Err("the server accepted the sign-in without proving who it is".into());
                }
                return driver.write_all(&message).await.map_err(io);
            }
            _ => return Err("the server asks for another sign-in method than Kerberos for this user (see pg_hba.conf)".into()),
        }
    }
}

pub(super) async fn connect(profile: &ConnectionProfile, cfg: &Config, tls: Option<rustls::ClientConfig>) -> Result<Client> {
    let target = format!("{}:{}", profile.endpoint().0, profile.endpoint().1);
    let failed = |reason: String| Error::Connect { target: target.clone(), reason };
    let mut server = open_stream(profile, tls).await.map_err(failed)?;
    let (ours, mut theirs) = tokio::io::duplex(64 * 1024);
    let service = match profile.auth_options.krb_service.trim() {
        "" => "postgres".to_string(),
        s => s.to_string(),
    };
    let host = profile.endpoint().0.to_string();
    let (report, problem) = oneshot::channel();
    tokio::spawn(async move {
        match authenticate(&mut theirs, &mut server, &service, &host).await {
            Ok(()) => {
                drop(report);
                let _ = tokio::io::copy_bidirectional(&mut theirs, &mut server).await;
            }
            Err(e) => {
                let _ = report.send(e);
            }
        }
    });
    let mut cfg = cfg.clone();
    cfg.ssl_mode(PgSslMode::Disable);
    match cfg.connect_raw(ours, NoTls).await {
        Ok((client, connection)) => {
            tokio::spawn(async move {
                if let Err(e) = connection.await {
                    tracing::debug!("postgres connection ended: {e}");
                }
            });
            Ok(client)
        }
        Err(e) => {
            let reason = match problem.await {
                Ok(why) => why,
                Err(_) => match e.as_db_error() {
                    Some(db) => format!("{} (SQLSTATE {})", db.message(), db.code().code()),
                    None => e.to_string(),
                },
            };
            Err(failed(reason))
        }
    }
}
