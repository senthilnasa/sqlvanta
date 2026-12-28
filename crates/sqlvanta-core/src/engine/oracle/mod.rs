//! Oracle Database driver (`oracle` crate: ODPI-C over Oracle Instant Client).
//!
//! Contract: see `engine/mod.rs`. "Database" in this API is an Oracle
//! *schema* (user). `use_database` sets `CURRENT_SCHEMA`.
//!
//! * The driver blocks, so every call runs on a blocking thread with its own
//!   connection. Cancelling breaks the call from another thread.
//! * Oracle has no autocommit of its own: it is done here, after each
//!   statement, unless the user opened a transaction (`SET TRANSACTION`,
//!   `SAVEPOINT`) or switched autocommit off.
//! * Sessions use fixed `NLS_*` formats, so dates and numbers read and
//!   written as text do not depend on the server's locale.

mod admin;
mod client;
mod data;
mod design;
mod editable;
mod exec;
mod meta;
pub mod script;
pub(crate) mod serialize;
mod split;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use ::oracle::sql_type::{OracleType, ToSql};
use ::oracle::{Connection as Client, Connector, Privilege};
use zeroize::Zeroizing;

pub(crate) use client::map_err;
pub use client::{set_client_dir, DOWNLOAD_PAGE, ENV_CLIENT_DIR};
pub(crate) use data::select_expr;
pub use data::ROWID;
pub(crate) use exec::for_each_row;
pub use meta::MAINTAINED;
pub(crate) use meta::{get_ddl, is_not_null_check, not_null_column, set_not_null};
pub use split::{split, statement_at};

/// Whether only a `/` line ends the statement that starts `sql`.
pub(crate) fn is_plsql(sql: &str) -> bool {
    split::is_plsql(sql, 0)
}

use crate::db::{Flavor, ServerInfo, TestReport};
use crate::profile::{ConnectionProfile, SslMode};
use crate::{Error, Result};

/// Connections that can be cancelled, by session id.
type Running = Arc<Mutex<HashMap<u64, Weak<Client>>>>;

fn join_err(e: tokio::task::JoinError) -> Error {
    Error::Driver(format!("Oracle worker failed: {e}"))
}

/// Run a blocking driver call off the async threads.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f).await.map_err(join_err)?
}

// ---------------------------------------------------------------------------
// Bound parameters
// ---------------------------------------------------------------------------

/// A value bound to a placeholder.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Bind {
    /// Text of a `VARCHAR2`, or of anything that converts from it.
    Text(String),
    /// Text for `NCHAR` / `NVARCHAR2` columns.
    National(String),
    Bytes(Vec<u8>),
    Null,
}

impl Bind {
    fn set(&self, stmt: &mut ::oracle::Statement, at: usize) -> ::oracle::Result<()> {
        // Above this, strings and raw values have to be bound as LOBs.
        const LIMIT: usize = 32_767;
        let none: Option<String> = None;
        match self {
            Bind::Text(s) if s.len() > LIMIT => stmt.bind(at, &(s, &OracleType::CLOB)),
            Bind::Text(s) => stmt.bind(at, &(s, &OracleType::Varchar2(s.len().max(1) as u32))),
            Bind::National(s) if s.len() > LIMIT => stmt.bind(at, &(s, &OracleType::NCLOB)),
            Bind::National(s) => stmt.bind(at, &(s, &OracleType::NVarchar2(s.len().max(1) as u32))),
            Bind::Bytes(b) if b.len() > LIMIT => stmt.bind(at, &(b, &OracleType::BLOB)),
            Bind::Bytes(b) => stmt.bind(at, &(b, &OracleType::Raw(b.len().max(1) as u32))),
            Bind::Null => stmt.bind(at, &(&none, &OracleType::Varchar2(1))),
        }
    }
}

/// Run a statement with bound values; returns the number of rows it changed.
pub(crate) fn execute(c: &Client, sql: &str, binds: &[Bind]) -> Result<u64> {
    let mut stmt = c.statement(sql).build().map_err(map_err)?;
    for (i, b) in binds.iter().enumerate() {
        b.set(&mut stmt, i + 1).map_err(map_err)?;
    }
    let none: &[&dyn ToSql] = &[];
    stmt.execute(none).map_err(map_err)?;
    stmt.row_count().map_err(map_err)
}

/// Rows of a query as optional strings.
pub(crate) fn query(c: &Client, sql: &str, binds: &[Bind]) -> Result<Vec<Vec<Option<String>>>> {
    let mut stmt = c.statement(sql).fetch_array_size(500).build().map_err(map_err)?;
    for (i, b) in binds.iter().enumerate() {
        b.set(&mut stmt, i + 1).map_err(map_err)?;
    }
    let none: &[&dyn ToSql] = &[];
    let mut out = Vec::new();
    for row in stmt.query(none).map_err(map_err)? {
        let row = row.map_err(map_err)?;
        let mut v = Vec::with_capacity(row.sql_values().len());
        for x in row.sql_values() {
            v.push(if x.is_null().map_err(map_err)? { None } else { Some(x.get::<String>().map_err(map_err)?) });
        }
        out.push(v);
    }
    Ok(out)
}

pub(crate) fn text(v: &str) -> Bind {
    Bind::Text(v.to_string())
}

fn s(r: &[Option<String>], i: usize) -> String {
    r.get(i).cloned().flatten().unwrap_or_default()
}

fn num(r: &[Option<String>], i: usize) -> u64 {
    r.get(i).and_then(|v| v.as_deref()).and_then(|v| v.parse::<f64>().ok()).map(|v| v.max(0.0) as u64).unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Connecting
// ---------------------------------------------------------------------------

/// `scott`, or `sys as sysdba`.
fn split_role(user: &str) -> (&str, Option<Privilege>) {
    let user = user.trim();
    let lower = user.to_ascii_lowercase();
    for (suffix, role) in [(" as sysdba", Privilege::Sysdba), (" as sysoper", Privilege::Sysoper)] {
        if lower.ends_with(suffix) {
            return (user[..user.len() - suffix.len()].trim_end(), Some(role));
        }
    }
    (user, None)
}

/// Connect, set up the session and run the profile's init SQL. Blocking.
fn open_blocking(profile: &ConnectionProfile, password: &str) -> Result<Client> {
    client::init()?;
    let target = format!("{}:{}", profile.host.trim(), profile.port);
    let descriptor = client::connect_string(profile)?;
    let (user, role) = split_role(&profile.username);
    let mut connector = Connector::new(user, password, descriptor);
    if let Some(role) = role {
        connector.privilege(role);
    }
    let c = connector.connect().map_err(|e| match map_err(e) {
        Error::Server { message, .. } => Error::Connect { target: target.clone(), reason: message },
        Error::ConnectionLost(m) => Error::Connect { target: target.clone(), reason: m },
        other => Error::Connect { target: target.clone(), reason: other.to_string() },
    })?;
    c.set_module("SQLvanta").map_err(map_err)?;
    execute(
        &c,
        "ALTER SESSION SET NLS_DATE_FORMAT = 'YYYY-MM-DD HH24:MI:SS' NLS_TIMESTAMP_FORMAT = 'YYYY-MM-DD HH24:MI:SSXFF' \
         NLS_TIMESTAMP_TZ_FORMAT = 'YYYY-MM-DD HH24:MI:SSXFF TZR' NLS_NUMERIC_CHARACTERS = '.,'",
        &[],
    )?;
    for st in split(&profile.init_sql) {
        execute(&c, &st.sql, &[])?;
    }
    c.commit().map_err(map_err)?;
    Ok(c)
}

async fn open(profile: &ConnectionProfile, password: &str) -> Result<Client> {
    let wait = Duration::from_secs(profile.connect_timeout_secs.max(1) + 5);
    let target = format!("{}:{}", profile.host.trim(), profile.port);
    let (p, pw) = (profile.clone(), Zeroizing::new(password.to_string()));
    match tokio::time::timeout(wait, blocking(move || open_blocking(&p, &pw))).await {
        Ok(r) => r,
        Err(_) => Err(Error::Timeout(target)),
    }
}

/// `(major, minor)` of the server and the session's facts.
fn read_info(c: &Client, profile: &ConnectionProfile) -> Result<ServerInfo> {
    let (version, _) = c.server_version().map_err(map_err)?;
    let user = query(c, "SELECT SYS_CONTEXT('USERENV', 'SESSION_USER') FROM dual", &[])?;
    Ok(ServerInfo {
        version: format!("{}.{}.{}.{}.{}", version.major(), version.minor(), version.update(), version.patch(), version.port_update()),
        flavor: Flavor::Oracle,
        major: version.major() as u16,
        minor: version.minor() as u16,
        patch: version.patch() as u16,
        tls: matches!(profile.ssl_mode, SslMode::VerifyCa | SslMode::VerifyIdentity),
        current_user: user.first().map(|r| s(r, 0)).unwrap_or_default(),
    })
}

/// An Oracle server session: a connection factory.
pub struct OraSession {
    /// For display: the user's host and port.
    pub profile: ConnectionProfile,
    pub info: ServerInfo,
    /// Where new connections go (the tunnel's end, when there is one).
    link: Box<ConnectionProfile>,
    password: Zeroizing<String>,
    running: Running,
}

impl OraSession {
    pub async fn test(profile: &ConnectionProfile, password: Option<&str>) -> Result<TestReport> {
        profile.validate()?;
        let started = Instant::now();
        let c = open(profile, password.unwrap_or("")).await?;
        let connect_time = started.elapsed();
        let p = profile.clone();
        blocking(move || {
            let t = Instant::now();
            query(&c, "SELECT 1 FROM dual", &[])?;
            let ping_time = t.elapsed();
            Ok(TestReport { info: read_info(&c, &p)?, connect_time, ping_time })
        })
        .await
    }

    pub async fn connect(profile: ConnectionProfile, password: Option<&str>) -> Result<Self> {
        profile.validate()?;
        let password = Zeroizing::new(password.unwrap_or("").to_string());
        let c = open(&profile, &password).await?;
        let p = profile.clone();
        let info = blocking(move || read_info(&c, &p)).await?;
        tracing::info!("connected to {} (Oracle {})", profile.display_target(), info.version);
        Ok(OraSession { link: Box::new(profile.clone()), profile, info, password, running: Running::default() })
    }

    pub async fn conn(&self) -> Result<OraConn> {
        self.dedicated(0).await
    }

    /// A connection of its own. `timeout_secs` > 0 limits each round trip.
    pub async fn dedicated(&self, timeout_secs: u64) -> Result<OraConn> {
        let c = Arc::new(open(&self.link, &self.password).await?);
        let c2 = c.clone();
        let sid = blocking(move || {
            if timeout_secs > 0 {
                c2.set_call_timeout(Some(Duration::from_secs(timeout_secs))).map_err(map_err)?;
            }
            Ok(num(&query(&c2, "SELECT SYS_CONTEXT('USERENV', 'SID') FROM dual", &[])?[0], 0))
        })
        .await?;
        if let Ok(mut r) = self.running.lock() {
            r.retain(|_, w| w.strong_count() > 0);
            r.insert(sid, Arc::downgrade(&c));
        }
        Ok(OraConn { client: Some(c), sid, major: self.info.major, autocommit: true, explicit: false, output_on: false })
    }

    /// Break the call running on the connection with session id `id`.
    pub async fn cancel(&self, id: u64) -> Result<()> {
        let c = self.running.lock().ok().and_then(|r| r.get(&id).and_then(Weak::upgrade));
        match c {
            Some(c) => blocking(move || c.break_execution().map_err(map_err)).await,
            None => Ok(()),
        }
    }

    pub async fn disconnect(self) {}
}

/// One live connection.
pub struct OraConn {
    /// `None` only while dropping.
    client: Option<Arc<Client>>,
    sid: u64,
    major: u16,
    autocommit: bool,
    /// The user opened a transaction: nothing is committed until they say so.
    explicit: bool,
    /// `DBMS_OUTPUT` has been switched on.
    output_on: bool,
}

impl Drop for OraConn {
    fn drop(&mut self) {
        // Logging off talks to the server: keep it off the async threads.
        if let (Some(c), Ok(rt)) = (self.client.take(), tokio::runtime::Handle::try_current()) {
            rt.spawn_blocking(move || drop(c));
        }
    }
}

impl OraConn {
    pub fn id(&self) -> u64 {
        self.sid
    }

    fn handle(&self) -> Result<Arc<Client>> {
        self.client.clone().ok_or(Error::NotConnected)
    }

    /// Run a blocking call on this connection.
    pub(crate) async fn call<T: Send + 'static>(&self, f: impl FnOnce(&Client) -> Result<T> + Send + 'static) -> Result<T> {
        let c = self.handle()?;
        blocking(move || f(&c)).await
    }

    /// Run statements of the program's own, without committing.
    pub(crate) async fn run(&self, sql: impl Into<String>) -> Result<()> {
        let sql = sql.into();
        self.call(move |c| execute(c, &sql, &[]).map(drop)).await
    }

    pub(crate) async fn rows(&self, sql: impl Into<String>, binds: Vec<Bind>) -> Result<Vec<Vec<Option<String>>>> {
        let sql = sql.into();
        self.call(move |c| query(c, &sql, &binds)).await
    }

    pub async fn ping(&self) -> Result<()> {
        self.call(|c| c.ping().map_err(map_err)).await
    }

    pub async fn use_database(&mut self, db: &str) -> Result<()> {
        if db.is_empty() || db.contains(['"', '\0']) {
            return Err(Error::invalid("Invalid schema name"));
        }
        let sql = format!("ALTER SESSION SET CURRENT_SCHEMA = \"{db}\"");
        self.call(move |c| execute(c, &sql, &[]).map(drop)).await
    }

    pub async fn current_database(&mut self) -> Result<Option<String>> {
        let r = self.rows("SELECT SYS_CONTEXT('USERENV', 'CURRENT_SCHEMA') FROM dual", Vec::new()).await?;
        Ok(r.first().and_then(|r| r[0].clone()))
    }
}

/// Compile what is invalid in the current schema; returns what stays so.
pub(crate) async fn compile_invalid(c: &OraConn) -> Result<Vec<String>> {
    let invalid = "SELECT object_type, object_name FROM all_objects WHERE status = 'INVALID' \
                   AND owner = SYS_CONTEXT('USERENV', 'CURRENT_SCHEMA') ORDER BY 1, 2";
    for r in c.rows(invalid, Vec::new()).await? {
        let (kind, name) = (r[0].clone().unwrap_or_default(), r[1].clone().unwrap_or_default());
        let (word, part) = match kind.as_str() {
            "PACKAGE BODY" => ("PACKAGE", " BODY"),
            "TYPE BODY" => ("TYPE", " BODY"),
            "PACKAGE" | "TYPE" | "VIEW" | "MATERIALIZED VIEW" | "PROCEDURE" | "FUNCTION" | "TRIGGER" | "SYNONYM" => (kind.as_str(), ""),
            _ => continue,
        };
        // Failing to compile is what the second look reports.
        let _ = c.run(format!("ALTER {word} {} COMPILE{part}", crate::engine::Dialect::Oracle.quote_ident(&name))).await;
    }
    let left = c.rows(invalid, Vec::new()).await?;
    Ok(left.iter().map(|r| format!("{} {}", r[0].clone().unwrap_or_default(), r[1].clone().unwrap_or_default())).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roles() {
        assert_eq!(split_role("scott"), ("scott", None));
        assert_eq!(split_role("sys as SYSDBA"), ("sys", Some(Privilege::Sysdba)));
    }
}
