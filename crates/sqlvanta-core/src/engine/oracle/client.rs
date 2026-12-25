//! Loading the Oracle Client, building connect strings and translating errors.
//!
//! The driver (ODPI-C) loads Oracle Instant Client while the program runs, so
//! SQLvanta builds and starts without it. Only Oracle connections need it.

use std::sync::RwLock;

use ::oracle::{ErrorKind, InitParams};

use crate::profile::{ConnectionProfile, SslMode};
use crate::{Error, Result};

pub const DOWNLOAD_PAGE: &str = "https://www.oracle.com/database/technologies/instant-client/downloads.html";
pub const ENV_CLIENT_DIR: &str = "SQLVANTA_ORACLE_CLIENT";

static CLIENT_DIR: RwLock<String> = RwLock::new(String::new());

/// The folder of Oracle Instant Client from the settings; empty = look where
/// the system looks. Takes effect until the library has been loaded once.
pub fn set_client_dir(dir: &str) {
    if let Ok(mut d) = CLIENT_DIR.write() {
        *d = dir.trim().to_string();
    }
}

fn client_dir() -> String {
    let set = CLIENT_DIR.read().map(|d| d.clone()).unwrap_or_default();
    if set.is_empty() {
        std::env::var(ENV_CLIENT_DIR).unwrap_or_default().trim().to_string()
    } else {
        set
    }
}

fn missing(detail: &str, dir: &str) -> Error {
    let place = if dir.is_empty() {
        "no client folder is set and none was found in the system's library path".to_string()
    } else {
        format!("it was looked for in {dir}")
    };
    let linux = if cfg!(target_os = "linux") {
        " On Linux the folder also has to be in LD_LIBRARY_PATH or ld.so.conf when SQLvanta starts."
    } else {
        ""
    };
    Error::Config(format!(
        "Oracle Instant Client is needed for Oracle connections and could not be loaded ({place}). \
         Download the 64-bit \"Basic\" or \"Basic Light\" package from {DOWNLOAD_PAGE}, unpack it and set its folder in \
         Tools > Preferences > Others > Oracle client folder (or the {ENV_CLIENT_DIR} environment variable).{linux}\nDetails: {detail}"
    ))
}

/// Load the client library. Cheap once it has succeeded.
pub(super) fn init() -> Result<()> {
    if InitParams::is_initialized() {
        return Ok(());
    }
    let dir = client_dir();
    let mut p = InitParams::new();
    let bad = |e: ::oracle::Error| Error::Config(format!("Oracle client settings: {e}"));
    p.default_driver_name(format!("SQLvanta : {}", env!("CARGO_PKG_VERSION"))).map_err(bad)?;
    if !dir.is_empty() {
        p.oracle_client_lib_dir(&dir).map_err(bad)?;
    }
    p.init().map(drop).map_err(|e| missing(&e.to_string(), &dir))
}

/// Lost-connection error numbers.
const LOST: &[i32] = &[28, 1012, 1033, 1089, 2396, 2399, 3113, 3114, 3135, 12170, 12537, 12547, 12570, 12571, 25408];

pub(super) fn is_cancel(e: &Error) -> bool {
    matches!(e, Error::Server { code, .. } if *code == 1013)
}

pub(crate) fn map_err(e: ::oracle::Error) -> Error {
    if let Some(db) = e.db_error() {
        let code = db.code();
        let mut message = db.message().trim().to_string();
        if LOST.contains(&code) {
            return Error::ConnectionLost(message);
        }
        if !message.starts_with("ORA-") && !message.starts_with("DPI-") && !message.starts_with("PLS-") {
            message = format!("ORA-{code:05}: {message}");
        }
        // DPI-1010 "not connected", DPI-1080 "connection was closed".
        if message.starts_with("DPI-1010") || message.starts_with("DPI-1080") {
            return Error::ConnectionLost(message);
        }
        // Call timeout of the statement.
        if message.starts_with("DPI-1067") {
            return Error::Server { code: 0, state: "DPI-1067".into(), message };
        }
        return Error::Server { code: code.clamp(0, u16::MAX as i32) as u16, state: format!("ORA-{code:05}"), message };
    }
    if e.kind() == ErrorKind::OutOfRange {
        return Error::invalid(format!("Value out of range: {e}"));
    }
    Error::Driver(e.to_string())
}

/// The message without the error number repeated in parentheses.
pub(super) fn message_of(e: &Error) -> String {
    match e {
        Error::Server { message, .. } => message.clone(),
        other => other.to_string(),
    }
}

// ---------------------------------------------------------------------------
// Connect strings
// ---------------------------------------------------------------------------

/// Host, service and SID names go into the descriptor, so they may not hold
/// anything that could add to it.
fn check_name(value: &str, extra: &str, what: &str) -> Result<()> {
    if value.is_empty() {
        return Err(Error::invalid(format!("{what} is required")));
    }
    if !value.chars().all(|c| c.is_alphanumeric() || extra.contains(c)) {
        return Err(Error::invalid(format!("{what} '{value}' has characters that are not allowed")));
    }
    Ok(())
}

/// An Oracle Net descriptor for the profile.
///
/// TLS: `Verify CA` and `Verify CA + host name` use TCPS; the CA field holds
/// the folder of an Oracle wallet. The other two modes use plain TCP, where
/// the server's native network encryption still applies when it asks for it.
pub(super) fn connect_string(p: &ConnectionProfile) -> Result<String> {
    let host = p.host.trim();
    let name = p.database.trim();
    check_name(host, ".-_:", "Host")?;
    check_name(name, "._-$#", if p.oracle_sid { "SID" } else { "Service name" })?;
    let tls = matches!(p.ssl_mode, SslMode::VerifyCa | SslMode::VerifyIdentity);
    let timeout = p.connect_timeout_secs.max(1);
    let key = if p.oracle_sid { "SID" } else { "SERVICE_NAME" };
    let protocol = if tls { "TCPS" } else { "TCP" };
    let mut security = String::new();
    if tls {
        // Without a wallet of its own, "Verify CA" checks the name as well.
        let matching = p.checks_host_name();
        if matching && p.via_tunnel.is_some() {
            return Err(Error::Config(
                "Oracle cannot check the server's host name through an SSH tunnel. Choose \"Verify CA\" and give the wallet folder \
                 with the server's CA."
                    .into(),
            ));
        }
        security = format!("(SSL_SERVER_DN_MATCH={})", if matching { "TRUE" } else { "FALSE" });
        let wallet = p.ssl_ca_path.trim();
        if !wallet.is_empty() {
            if wallet.contains(['"', '(', ')']) {
                return Err(Error::invalid("The wallet folder may not contain quotes or parentheses"));
            }
            security.push_str(&format!("(MY_WALLET_DIRECTORY=\"{wallet}\")"));
        }
        security = format!("(SECURITY={security})");
    }
    Ok(format!(
        "(DESCRIPTION=(CONNECT_TIMEOUT={timeout})(TRANSPORT_CONNECT_TIMEOUT={timeout})(RETRY_COUNT=0)\
         (ADDRESS=(PROTOCOL={protocol})(HOST={host})(PORT={port}))(CONNECT_DATA=({key}={name})){security})",
        port = p.port
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::EngineKind;

    fn profile() -> ConnectionProfile {
        ConnectionProfile { engine: EngineKind::Oracle, host: "db".into(), port: 1521, database: "FREEPDB1".into(), ..Default::default() }
    }

    #[test]
    fn descriptors() {
        let s = connect_string(&profile()).unwrap();
        assert!(s.contains("(PROTOCOL=TCP)(HOST=db)(PORT=1521)") && s.contains("(SERVICE_NAME=FREEPDB1)") && !s.contains("SECURITY"));
        let p = ConnectionProfile { oracle_sid: true, database: "ORCL".into(), ..profile() };
        assert!(connect_string(&p).unwrap().contains("(SID=ORCL)"));
        let p = ConnectionProfile { ssl_mode: SslMode::VerifyIdentity, ssl_ca_path: "/w".into(), ..profile() };
        let s = connect_string(&p).unwrap();
        assert!(s.contains("PROTOCOL=TCPS") && s.contains("(SSL_SERVER_DN_MATCH=TRUE)(MY_WALLET_DIRECTORY=\"/w\")"));
    }

    #[test]
    fn nothing_can_be_injected() {
        for bad in ["a)(HOST=evil", "a b", "x=y", ""] {
            assert!(connect_string(&ConnectionProfile { database: bad.into(), ..profile() }).is_err(), "{bad}");
            assert!(connect_string(&ConnectionProfile { host: bad.into(), ..profile() }).is_err(), "{bad}");
        }
    }
}
