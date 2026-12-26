//! PostgreSQL driver (`tokio-postgres`).
//!
//! Contract: see `engine/mod.rs`. "Database" in this API is a PostgreSQL
//! *schema* of the connected database (`profile.database`, default
//! `postgres`). `use_database` sets the `search_path`.
//!
//! * User SQL runs through the simple query protocol, so every statement
//!   works and multiple result sets are possible. Values arrive as text.
//! * Metadata comes from `pg_catalog` with bound parameters.
//! * Row editing sends edited values as text parameters with an explicit
//!   cast to the column type (`$1::text::integer`), so inserts and updates
//!   work for every column type.
//! * Column positions cannot be changed in PostgreSQL: the table designer's
//!   column order is ignored when generating `ALTER TABLE`.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::WebPkiServerVerifier;
use rustls::crypto::{verify_tls12_signature, verify_tls13_signature, CryptoProvider};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{CertificateError, DigitallySignedStruct, RootCertStore, SignatureScheme};
use rustls_pki_types::pem::PemObject;
use tokio_postgres::types::{ToSql, Type};
use tokio_postgres::{Client, Config, NoTls, SimpleQueryMessage};
use zeroize::Zeroizing;

use super::Dialect;
use crate::db::data::{ApplyReport, BrowseRequest, Filter, FilterOp, Page, RowChange};
use crate::db::ddl::{CheckDef, ColumnDef, DefaultValue, ForeignKeyDef, IndexDef, IndexKind, IndexPart, TableDesign};
use crate::db::meta::{
    CheckInfo, ColumnInfo, DatabaseInfo, DbObjects, ForeignKeyInfo, IndexColumn, IndexInfo, ObjectKind, RoutineInfo, TableInfo, TriggerInfo,
};
use crate::db::value::looks_numeric;
use crate::db::{CancelToken, Cell, ColumnMeta, ExecOptions, Flavor, ResultSet, ServerInfo, StatementOutcome, TestReport};
use crate::profile::{ConnectionProfile, EngineKind, SslMode};
use crate::sql::classify::{is_allowed_read_only, leading_keywords};
use crate::{Error, Result};

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

fn target_of(profile: &ConnectionProfile) -> String {
    format!("{}:{}", profile.host, profile.port)
}

fn err_chain(e: &(dyn std::error::Error + 'static)) -> String {
    let mut s = e.to_string();
    let mut cur = e.source();
    while let Some(c) = cur {
        let t = c.to_string();
        if !s.contains(&t) {
            s.push_str(": ");
            s.push_str(&t);
        }
        cur = c.source();
    }
    s
}

/// Message of a server error: `message (SQLSTATE xxxxx)` plus detail / hint.
fn db_message(e: &tokio_postgres::error::DbError) -> String {
    let mut s = e.message().to_string();
    if let Some(d) = e.detail() {
        s.push_str(&format!("\nDETAIL: {d}"));
    }
    if let Some(h) = e.hint() {
        s.push_str(&format!("\nHINT: {h}"));
    }
    s
}

pub(crate) fn map_err(e: tokio_postgres::Error) -> Error {
    if let Some(db) = e.as_db_error() {
        return Error::Server { code: 0, state: db.code().code().to_string(), message: db_message(db) };
    }
    if e.is_closed() {
        return Error::ConnectionLost(err_chain(&e));
    }
    Error::Driver(err_chain(&e))
}

// ---------------------------------------------------------------------------
// TLS
// ---------------------------------------------------------------------------

/// Accepts any certificate (SSL mode "Required (no verification)").
#[derive(Debug)]
struct NoVerify(Arc<CryptoProvider>);

impl ServerCertVerifier for NoVerify {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

/// Verifies the certificate chain but not the host name ("Verify CA").
#[derive(Debug)]
struct ChainOnly(Arc<WebPkiServerVerifier>);

impl ServerCertVerifier for ChainOnly {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp: &[u8],
        now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        match self.0.verify_server_cert(end_entity, intermediates, server_name, ocsp, now) {
            Err(rustls::Error::InvalidCertificate(CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. })) => {
                Ok(ServerCertVerified::assertion())
            }
            other => other,
        }
    }
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        self.0.verify_tls12_signature(message, cert, dss)
    }
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        self.0.verify_tls13_signature(message, cert, dss)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.supported_verify_schemes()
    }
}

fn root_store(profile: &ConnectionProfile) -> Result<RootCertStore> {
    let mut roots = RootCertStore::empty();
    let ca = profile.ssl_ca_path.trim();
    if ca.is_empty() {
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    } else {
        let mut n = 0;
        for cert in CertificateDer::pem_file_iter(ca).map_err(|e| Error::Config(format!("Cannot read CA file {ca}: {e}")))? {
            let cert = cert.map_err(|e| Error::Config(format!("Invalid CA file {ca}: {e}")))?;
            roots.add(cert).map_err(|e| Error::Config(format!("Invalid CA certificate in {ca}: {e}")))?;
            n += 1;
        }
        if n == 0 {
            return Err(Error::Config(format!("No certificates found in {ca}")));
        }
    }
    Ok(roots)
}

fn tls_config(profile: &ConnectionProfile) -> Result<rustls::ClientConfig> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let builder = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|e| Error::Config(format!("TLS setup failed: {e}")))?;
    let builder = match profile.ssl_mode {
        _ if profile.checks_host_name() => builder.with_root_certificates(root_store(profile)?),
        SslMode::VerifyCa => {
            let verifier = WebPkiServerVerifier::builder_with_provider(Arc::new(root_store(profile)?), provider)
                .build()
                .map_err(|e| Error::Config(format!("TLS setup failed: {e}")))?;
            builder.dangerous().with_custom_certificate_verifier(Arc::new(ChainOnly(verifier)))
        }
        _ => builder.dangerous().with_custom_certificate_verifier(Arc::new(NoVerify(provider))),
    };
    let (cert, key) = (profile.ssl_cert_path.trim(), profile.ssl_key_path.trim());
    let cfg = if cert.is_empty() || key.is_empty() {
        builder.with_no_client_auth()
    } else {
        let bad = |e: &dyn std::fmt::Display| Error::Config(format!("Cannot use the client certificate: {e}"));
        let chain = CertificateDer::pem_file_iter(cert).map_err(|e| bad(&e))?.collect::<std::result::Result<Vec<_>, _>>();
        let key = rustls_pki_types::PrivateKeyDer::from_pem_file(key).map_err(|e| bad(&e))?;
        builder.with_client_auth_cert(chain.map_err(|e| bad(&e))?, key).map_err(|e| bad(&e))?
    };
    Ok(cfg)
}

// ---------------------------------------------------------------------------
// Connecting
// ---------------------------------------------------------------------------

fn database_of(profile: &ConnectionProfile) -> String {
    let d = profile.database.trim();
    if d.is_empty() {
        "postgres".into()
    } else {
        d.to_string()
    }
}

async fn connect_client(profile: &ConnectionProfile, password: &str) -> Result<Client> {
    let target = target_of(profile);
    let timeout = Duration::from_secs(profile.connect_timeout_secs.max(1));
    let mut cfg = Config::new();
    // Through a tunnel: connect to its local end, but check the certificate
    // against the real server's name.
    match (&profile.via_tunnel, profile.host.trim().parse::<std::net::IpAddr>()) {
        (Some((name, _)), Ok(local)) => cfg.host(name).hostaddr(local),
        _ => cfg.host(profile.host.trim()),
    };
    cfg.port(profile.port).user(profile.username.trim()).dbname(database_of(profile)).application_name("SQLvanta").connect_timeout(timeout);
    // Tokens and Kerberos: what is sent is made for this connection.
    let secret = crate::auth::secret(profile, password).await?;
    if !secret.is_empty() {
        cfg.password(secret.as_str());
    }
    let fail = |e: tokio_postgres::Error| match e.as_db_error() {
        Some(db) => Error::Connect { target: target.clone(), reason: format!("{} (SQLSTATE {})", db.message(), db.code().code()) },
        None => Error::Connect { target: target.clone(), reason: err_chain(&e) },
    };
    let must_encrypt = crate::auth::tls_required(profile);
    if profile.auth == crate::auth::AuthKind::Kerberos {
        let tls = if profile.ssl_mode == SslMode::Disabled { None } else { Some(tls_config(profile)?) };
        let connect = crate::engine::pg_gss::connect(profile, &cfg, tls);
        return tokio::time::timeout(timeout + Duration::from_secs(10), connect).await.map_err(|_| Error::Timeout(target))?;
    }
    let fut = async {
        if profile.ssl_mode == SslMode::Disabled {
            cfg.ssl_mode(tokio_postgres::config::SslMode::Disable);
            let (client, conn) = cfg.connect(NoTls).await.map_err(fail)?;
            tokio::spawn(async move {
                if let Err(e) = conn.await {
                    tracing::debug!("postgres connection ended: {e}");
                }
            });
            Ok(client)
        } else {
            cfg.ssl_mode(if profile.ssl_mode == SslMode::Preferred && !must_encrypt {
                tokio_postgres::config::SslMode::Prefer
            } else {
                tokio_postgres::config::SslMode::Require
            });
            let tls = tokio_postgres_rustls::MakeRustlsConnect::new(tls_config(profile)?);
            let (client, conn) = cfg.connect(tls).await.map_err(fail)?;
            tokio::spawn(async move {
                if let Err(e) = conn.await {
                    tracing::debug!("postgres connection ended: {e}");
                }
            });
            Ok(client)
        }
    };
    match tokio::time::timeout(timeout + Duration::from_secs(2), fut).await {
        Ok(r) => r,
        Err(_) => Err(Error::Timeout(target)),
    }
}

/// Connect and run the profile's init SQL.
async fn open(profile: &ConnectionProfile, password: &str) -> Result<Client> {
    let client = connect_client(profile, password).await?;
    // A database or role may default to reading backslashes as escapes, which
    // changes the meaning of the SQL the program writes.
    client.batch_execute("SET standard_conforming_strings = on").await.map_err(map_err)?;
    if profile.read_only {
        client.batch_execute("SET default_transaction_read_only = on").await.map_err(map_err)?;
    }
    let init = profile.init_sql.trim();
    if !init.is_empty() {
        client.batch_execute(init).await.map_err(map_err)?;
    }
    Ok(client)
}

pub(crate) fn parse_pg_version(v: &str) -> (u16, u16, u16) {
    let token = v.split_whitespace().next().unwrap_or("");
    let mut nums = token.split('.').map(|p| {
        let digits: String = p.chars().take_while(|c| c.is_ascii_digit()).collect();
        digits.parse::<u16>().unwrap_or(0)
    });
    let major = nums.next().unwrap_or(0);
    let minor = nums.next().unwrap_or(0);
    let patch = if major >= 10 { 0 } else { nums.next().unwrap_or(0) };
    (major, minor, patch)
}

/// The server, and the schema that unqualified names go to.
async fn read_info(client: &Client) -> Result<(ServerInfo, String)> {
    let rows = client
        .query(
            "SELECT current_setting('server_version'), current_user::text, \
             COALESCE((SELECT ssl::text FROM pg_stat_ssl WHERE pid = pg_backend_pid()), 'false'), \
             COALESCE(current_schema()::text, '')",
            &[],
        )
        .await
        .map_err(map_err)?;
    let r = rows.first().ok_or_else(|| Error::Driver("empty server info".into()))?;
    let full: String = r.try_get(0).map_err(map_err)?;
    let user: String = r.try_get(1).map_err(map_err)?;
    let tls: String = r.try_get(2).map_err(map_err)?;
    let schema: String = r.try_get(3).map_err(map_err)?;
    let (major, minor, patch) = parse_pg_version(&full);
    let info = ServerInfo {
        version: full.split_whitespace().next().unwrap_or("").to_string(),
        flavor: Flavor::Postgres,
        major,
        minor,
        patch,
        tls: tls == "true",
        current_user: user,
    };
    Ok((info, schema))
}

/// A PostgreSQL server session: a connection factory (no pool; connections
/// are opened on demand and closed when dropped).
pub struct PgSession {
    /// For display: the user's host and port.
    pub profile: ConnectionProfile,
    /// Where to connect: the local end of the SSH tunnel when one is used.
    link: Box<ConnectionProfile>,
    pub info: ServerInfo,
    /// `current_schema()` after connecting: where the browser and new tabs start.
    pub schema: String,
    password: Zeroizing<String>,
}

impl PgSession {
    pub async fn test(profile: &ConnectionProfile, password: Option<&str>) -> Result<TestReport> {
        profile.validate()?;
        let started = Instant::now();
        let client = open(profile, password.unwrap_or("")).await?;
        let connect_time = started.elapsed();
        let p = Instant::now();
        client.simple_query("SELECT 1").await.map_err(map_err)?;
        let ping_time = p.elapsed();
        let (info, _) = read_info(&client).await?;
        Ok(TestReport { info, connect_time, ping_time })
    }

    pub async fn connect(profile: ConnectionProfile, password: Option<&str>) -> Result<Self> {
        profile.validate()?;
        let password = Zeroizing::new(password.unwrap_or("").to_string());
        let client = open(&profile, &password).await?;
        let (info, schema) = read_info(&client).await?;
        drop(client);
        tracing::info!("connected to {} (PostgreSQL {})", profile.display_target(), info.version);
        Ok(PgSession { link: Box::new(profile.clone()), profile, info, schema, password })
    }

    /// A connection for metadata and background work.
    pub async fn conn(&self) -> Result<PgConn> {
        self.dedicated(0).await
    }

    /// A connection for a query tab. `timeout_secs` > 0 sets
    /// `statement_timeout`.
    pub async fn dedicated(&self, timeout_secs: u64) -> Result<PgConn> {
        let client = open(&self.link, &self.password).await?;
        if timeout_secs > 0 {
            client.batch_execute(&format!("SET statement_timeout = {}", timeout_secs * 1000)).await.map_err(map_err)?;
        }
        let pid: i32 = client.query_one("SELECT pg_backend_pid()", &[]).await.map_err(map_err)?.try_get(0).map_err(map_err)?;
        Ok(PgConn { client, pid: pid as u64, major: self.info.major })
    }

    /// A connection to another database of the same server.
    pub async fn conn_to(&self, database: &str) -> Result<PgConn> {
        let mut profile = (*self.link).clone();
        profile.database = database.to_string();
        // The init SQL is written for the profile's own database.
        profile.init_sql = String::new();
        let client = open(&profile, &self.password).await?;
        let pid: i32 = client.query_one("SELECT pg_backend_pid()", &[]).await.map_err(map_err)?.try_get(0).map_err(map_err)?;
        Ok(PgConn { client, pid: pid as u64, major: self.info.major })
    }

    /// Cancel the statement running on backend `id`.
    pub async fn cancel(&self, id: u64) -> Result<()> {
        let client = open(&self.link, &self.password).await?;
        client.query("SELECT pg_cancel_backend($1::int)", &[&(id as i32)]).await.map_err(map_err)?;
        Ok(())
    }

    pub async fn disconnect(self) {}
}

/// One live connection (a backend process).
pub struct PgConn {
    client: Client,
    pid: u64,
    major: u16,
}

// ---------------------------------------------------------------------------
// Quoting and validation
// ---------------------------------------------------------------------------

/// `"name"` with embedded quotes doubled.
pub fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// `"schema"."name"`
pub fn qualified(schema: &str, name: &str) -> String {
    format!("{}.{}", quote_ident(schema), quote_ident(name))
}

/// String literal that reads the same whether `standard_conforming_strings`
/// is on or off: text with a backslash takes the `E''` form.
pub fn quote_literal(v: &str) -> String {
    let quoted = v.replace('\'', "''");
    match quoted.contains('\\') {
        true => format!("E'{}'", quoted.replace('\\', "\\\\")),
        false => format!("'{quoted}'"),
    }
}

fn check_ident(name: &str, what: &str) -> Result<()> {
    if name.is_empty() {
        return Err(Error::invalid(format!("{what} cannot be empty")));
    }
    if name.len() > 63 {
        return Err(Error::invalid(format!("{what} '{name}' is longer than 63 bytes")));
    }
    if name.contains('\0') {
        return Err(Error::invalid(format!("{what} cannot contain NUL characters")));
    }
    Ok(())
}

/// Data types typed in the designer: letters, digits, spaces, `_ ( ) , [ ] .`.
fn check_type(ty: &str, column: &str) -> Result<()> {
    let t = ty.trim();
    if t.is_empty() {
        return Err(Error::invalid(format!("Column '{column}': data type cannot be empty")));
    }
    if let Some(c) = t.chars().find(|c| !(c.is_ascii_alphanumeric() || matches!(c, ' ' | '_' | '(' | ')' | ',' | '[' | ']' | '.'))) {
        return Err(Error::invalid(format!("Column '{column}': invalid character '{c}' in data type")));
    }
    Ok(())
}

/// Expressions (defaults, CHECK, generated columns) must be a single
/// expression, not a statement list.
fn check_expr(e: &str, what: &str) -> Result<()> {
    let t = e.trim();
    if t.is_empty() {
        return Err(Error::invalid(format!("{what} is empty")));
    }
    if split_pg(t).len() > 1 || t.ends_with(';') {
        return Err(Error::invalid(format!("{what} must be a single expression")));
    }
    Ok(())
}

fn check_fk_action(a: &str) -> Result<&'static str> {
    match a.trim().to_ascii_uppercase().as_str() {
        "" => Ok(""),
        "RESTRICT" => Ok("RESTRICT"),
        "CASCADE" => Ok("CASCADE"),
        "SET NULL" => Ok("SET NULL"),
        "NO ACTION" => Ok("NO ACTION"),
        "SET DEFAULT" => Ok("SET DEFAULT"),
        other => Err(Error::invalid(format!("Invalid foreign key action '{other}'"))),
    }
}

// ---------------------------------------------------------------------------
// Statement splitter
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PgStatement {
    pub sql: String,
    pub start: usize,
    pub end: usize,
    pub line: usize,
}

fn is_ident_start(c: u8) -> bool {
    c.is_ascii_alphabetic() || c == b'_' || c >= 0x80
}
fn is_ident_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c == b'$' || c >= 0x80
}

/// Split a PostgreSQL script. Understands `--` and nested `/* */` comments,
/// `'...'` strings, `E'...'` strings with backslash escapes, `"..."`
/// identifiers, dollar-quoted bodies (`$$...$$`, `$tag$...$tag$`) and
/// `BEGIN ATOMIC ... END` function bodies. Comment-only statements are
/// dropped.
pub(crate) fn split_pg(script: &str) -> Vec<PgStatement> {
    let b = script.as_bytes();
    let n = b.len();
    let mut out = Vec::new();
    let mut i = 0;
    let mut stmt_start: Option<usize> = None; // first significant byte
    let mut atomic = false;
    let mut case_depth = 0usize;
    let mut prev_word = String::new();
    let mut line_counted = 0usize; // bytes already scanned for newlines
    let mut line_no = 1usize;

    let push = |out: &mut Vec<PgStatement>, start: usize, end: usize, line: &mut usize, counted: &mut usize| {
        // line number of `start`
        *line += script[*counted..start].matches('\n').count();
        *counted = start;
        let sql = script[start..end].trim_end().to_string();
        if !sql.is_empty() {
            out.push(PgStatement { end: start + sql.len(), sql, start, line: *line });
        }
    };

    while i < n {
        let c = b[i];
        match c {
            b'-' if i + 1 < n && b[i + 1] == b'-' => {
                while i < n && b[i] != b'\n' && b[i] != b'\r' {
                    i += 1;
                }
                continue;
            }
            b'/' if i + 1 < n && b[i + 1] == b'*' => {
                let mut depth = 1;
                i += 2;
                while i < n && depth > 0 {
                    if b[i] == b'/' && i + 1 < n && b[i + 1] == b'*' {
                        depth += 1;
                        i += 2;
                    } else if b[i] == b'*' && i + 1 < n && b[i + 1] == b'/' {
                        depth -= 1;
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                continue;
            }
            _ if c.is_ascii_whitespace() => {
                i += 1;
                continue;
            }
            _ => {}
        }
        // Significant character.
        if stmt_start.is_none() {
            stmt_start = Some(i);
        }
        match c {
            b'\'' => {
                let escape = i > 0 && matches!(b[i - 1], b'e' | b'E') && (i < 2 || !is_ident_char(b[i - 2]));
                i += 1;
                while i < n {
                    if escape && b[i] == b'\\' {
                        i += 2;
                        continue;
                    }
                    if b[i] == b'\'' {
                        if i + 1 < n && b[i + 1] == b'\'' {
                            i += 2;
                            continue;
                        }
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                prev_word.clear();
            }
            b'"' => {
                i += 1;
                while i < n {
                    if b[i] == b'"' {
                        if i + 1 < n && b[i + 1] == b'"' {
                            i += 2;
                            continue;
                        }
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                prev_word.clear();
            }
            b'$' => {
                // Dollar quote: $tag$ where tag is empty or an identifier not
                // starting with a digit; not part of a preceding identifier.
                let preceded = i > 0 && is_ident_char(b[i - 1]);
                let mut j = i + 1;
                if !preceded && j < n && (b[j] == b'$' || is_ident_start(b[j])) {
                    while j < n && b[j] != b'$' && is_ident_char(b[j]) && b[j] != b'$' {
                        j += 1;
                    }
                    if j < n && b[j] == b'$' {
                        let tag = &script[i..=j];
                        let body = j + 1;
                        match script[body..].find(tag) {
                            Some(p) => i = body + p + tag.len(),
                            None => i = n,
                        }
                        prev_word.clear();
                        continue;
                    }
                }
                i += 1;
            }
            b';' => {
                if atomic {
                    i += 1;
                    continue;
                }
                let start = stmt_start.take().unwrap();
                push(&mut out, start, i, &mut line_no, &mut line_counted);
                i += 1;
                prev_word.clear();
                case_depth = 0;
            }
            _ if is_ident_start(c) => {
                let s = i;
                while i < n && is_ident_char(b[i]) && b[i] != b'$' {
                    i += 1;
                }
                let word = script[s..i].to_ascii_lowercase();
                match word.as_str() {
                    "atomic" if prev_word == "begin" => atomic = true,
                    "case" if atomic => case_depth += 1,
                    "end" if atomic => {
                        if case_depth > 0 {
                            case_depth -= 1;
                        } else {
                            atomic = false;
                        }
                    }
                    _ => {}
                }
                prev_word = word;
            }
            _ => {
                i += 1;
                prev_word.clear();
            }
        }
    }
    if let Some(start) = stmt_start {
        push(&mut out, start, n, &mut line_no, &mut line_counted);
    }
    out
}

// ---------------------------------------------------------------------------
// Query execution
// ---------------------------------------------------------------------------

fn meta_named(name: &str) -> ColumnMeta {
    ColumnMeta {
        name: name.to_string(),
        org_name: String::new(),
        table: String::new(),
        org_table: String::new(),
        schema: String::new(),
        type_name: "text".into(),
        numeric: false,
        binary: false,
        primary_key: false,
        not_null: false,
        auto_increment: false,
        unsigned: false,
    }
}

fn is_numeric_type(t: &Type) -> bool {
    matches!(*t, Type::INT2 | Type::INT4 | Type::INT8 | Type::FLOAT4 | Type::FLOAT8 | Type::NUMERIC | Type::OID)
}

fn numeric_type_name(t: &str) -> bool {
    matches!(t, "smallint" | "integer" | "bigint" | "numeric" | "real" | "double precision" | "oid") || t.starts_with("numeric(")
}

struct RunResult {
    sets: Vec<ResultSet>,
    affected: u64,
}

impl PgConn {
    pub fn id(&self) -> u64 {
        self.pid
    }

    /// The driver connection, for backups.
    pub(crate) fn client(&self) -> &Client {
        &self.client
    }

    /// Run statements and discard what they return.
    pub(crate) async fn batch(&self, sql: &str) -> Result<()> {
        self.client.batch_execute(sql).await.map_err(map_err)
    }

    /// Run text-protocol SQL and collect every result set.
    async fn run(&self, sql: &str, row_limit: usize) -> Result<RunResult> {
        let msgs = self.client.simple_query(sql).await.map_err(map_err)?;
        let mut sets: Vec<ResultSet> = Vec::new();
        let mut open = false;
        let mut affected = 0;
        for m in msgs {
            match m {
                SimpleQueryMessage::RowDescription(cols) => {
                    sets.push(ResultSet { columns: cols.iter().map(|c| meta_named(c.name())).collect(), ..Default::default() });
                    open = true;
                }
                SimpleQueryMessage::Row(row) => {
                    if !open {
                        sets.push(ResultSet {
                            columns: row.columns().iter().map(|c| meta_named(c.name())).collect(),
                            ..Default::default()
                        });
                        open = true;
                    }
                    let set = sets.last_mut().unwrap();
                    set.total_rows += 1;
                    if row_limit > 0 && set.rows.len() >= row_limit {
                        set.truncated = true;
                        continue;
                    }
                    set.rows.push(
                        (0..row.len())
                            .map(|i| match row.get(i) {
                                Some(t) => Cell::Text(t.to_string()),
                                None => Cell::Null,
                            })
                            .collect(),
                    );
                }
                SimpleQueryMessage::CommandComplete(n) => {
                    if !open {
                        affected = n;
                    }
                    open = false;
                }
                _ => {}
            }
        }
        Ok(RunResult { sets, affected })
    }

    /// Have the server itself keep `sql` from writing: it has to parse as one
    /// statement, and runs in a read-only transaction that is rolled back.
    async fn run_read_only(&self, sql: &str, row_limit: usize) -> Result<RunResult> {
        // Parsing refuses a string that holds several statements.
        self.client.prepare(sql).await.map_err(map_err)?;
        let first = leading_keywords(sql, 1).into_iter().next().unwrap_or_default();
        // Rolling these back would undo them; the classifier has checked them.
        if matches!(first.as_str(), "SET" | "BEGIN" | "START" | "COMMIT" | "ROLLBACK" | "SAVEPOINT" | "RELEASE") {
            let done = self.run(sql, row_limit).await?;
            if matches!(first.as_str(), "BEGIN" | "START") {
                self.batch("SET TRANSACTION READ ONLY").await?;
            }
            return Ok(done);
        }
        // Inside the user's own transaction only this statement is undone.
        // The two times are equal only outside one, over the simple protocol.
        let nested = self.run("SELECT transaction_timestamp() <> statement_timestamp()", 0).await?;
        let nested = nested.sets.first().and_then(|r| r.rows.first()).and_then(|r| r[0].as_text());
        let (begin, end) = if nested.as_deref() == Some("t") {
            ("SAVEPOINT sqlvanta_ro; SET TRANSACTION READ ONLY", "ROLLBACK TO SAVEPOINT sqlvanta_ro; RELEASE SAVEPOINT sqlvanta_ro")
        } else {
            ("BEGIN READ ONLY", "ROLLBACK")
        };
        self.batch(begin).await?;
        let done = self.run(sql, row_limit).await;
        let ended = self.batch(end).await;
        let done = done?;
        ended.map(|()| done)
    }

    /// Fill type, numeric flag and source table of result columns using a
    /// prepared description of `sql` (best effort).
    async fn describe(&self, sql: &str, set: &mut ResultSet) {
        let Ok(stmt) = self.client.prepare(sql).await else { return };
        let cols = stmt.columns();
        if cols.len() != set.columns.len() {
            return;
        }
        for (m, c) in set.columns.iter_mut().zip(cols) {
            m.type_name = c.type_().name().to_string();
            m.numeric = is_numeric_type(c.type_());
        }
        let oids: Vec<u32> = {
            let mut v: Vec<u32> = cols.iter().filter_map(|c| c.table_oid()).filter(|o| *o != 0).collect();
            v.sort_unstable();
            v.dedup();
            v
        };
        if oids.is_empty() {
            return;
        }
        let list = oids.iter().map(|o| o.to_string()).collect::<Vec<_>>().join(",");
        let Ok(rows) = self
            .rows(
                "SELECT a.attrelid::text, a.attnum::text, n.nspname, c.relname, a.attname, a.attnotnull::text, \
                 EXISTS (SELECT 1 FROM pg_index i WHERE i.indrelid = a.attrelid AND i.indisprimary \
                         AND a.attnum = ANY (i.indkey))::text, \
                 (a.attidentity <> '' OR COALESCE(pg_get_expr(d.adbin, d.adrelid), '') LIKE 'nextval(%')::text \
                 FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid \
                 JOIN pg_namespace n ON n.oid = c.relnamespace \
                 LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum \
                 WHERE a.attrelid = ANY (string_to_array($1, ',')::oid[]) AND a.attnum > 0 AND NOT a.attisdropped",
                &[&list],
            )
            .await
        else {
            return;
        };
        for (m, c) in set.columns.iter_mut().zip(cols) {
            let (Some(oid), Some(num)) = (c.table_oid(), c.column_id()) else { continue };
            let key = (oid.to_string(), num.to_string());
            if let Some(r) = rows.iter().find(|r| r[0].as_deref() == Some(&key.0) && r[1].as_deref() == Some(&key.1)) {
                m.schema = s(r, 2);
                m.org_table = s(r, 3);
                m.table = s(r, 3);
                m.org_name = s(r, 4);
                m.not_null = s(r, 5) == "true";
                m.primary_key = s(r, 6) == "true";
                m.auto_increment = s(r, 7) == "true";
            }
        }
    }

    pub async fn execute_script(
        &mut self,
        script: &str,
        opts: &ExecOptions,
        cancel: &CancelToken,
        mut on_progress: impl FnMut(usize, usize) + Send,
    ) -> Vec<StatementOutcome> {
        let statements = split_pg(script);
        let total = statements.len();
        let texts: Vec<String> = statements.iter().map(|s| s.sql.clone()).collect();
        let texts: Vec<&str> = texts.iter().map(String::as_str).collect();
        let mut out = Vec::with_capacity(total);
        for (idx, st) in statements.into_iter().enumerate() {
            if cancel.is_cancelled() {
                break;
            }
            let started = Instant::now();
            let mut outcome = StatementOutcome {
                sql: st.sql.clone(),
                line: st.line,
                start: st.start,
                end: st.end,
                duration: Duration::ZERO,
                result_sets: Vec::new(),
                affected_rows: 0,
                last_insert_id: None,
                warnings: 0,
                info: String::new(),
                error: None,
                error_code: None,
                warning_list: Vec::new(),
                transfer: Duration::ZERO,
            };
            let res = if !opts.read_only {
                self.run(&st.sql, opts.row_limit).await
            } else if is_allowed_read_only(&st.sql, Dialect::Postgres) {
                self.run_read_only(&st.sql, opts.row_limit).await
            } else {
                Err(Error::invalid("This connection is read-only: only SELECT, SHOW, EXPLAIN and similar statements are allowed"))
            };
            match res {
                Ok(mut r) => {
                    if r.sets.len() == 1 && !r.sets[0].columns.is_empty() {
                        let mut set = std::mem::take(&mut r.sets[0]);
                        self.describe(&st.sql, &mut set).await;
                        r.sets[0] = set;
                    }
                    outcome.duration = started.elapsed();
                    outcome.result_sets = r.sets;
                    outcome.affected_rows = r.affected;
                }
                Err(e) => {
                    outcome.duration = started.elapsed();
                    let cancelled = matches!(&e, Error::Server { state, .. } if state == "57014") && cancel.is_cancelled();
                    outcome.error = Some(if cancelled {
                        "Query cancelled by user".to_string()
                    } else {
                        match &e {
                            Error::Server { state, message, .. } => format!("{message} (SQLSTATE {state})"),
                            other => other.to_string(),
                        }
                    });
                    let lost = e.is_connection_lost();
                    out.push(outcome);
                    on_progress(idx + 1, total);
                    if let Some(rollback) = crate::db::scripts::replace_failed(&texts, idx) {
                        if rollback && !lost {
                            let error = self.run("ROLLBACK", 0).await.err().map(|e| e.to_string());
                            out.push(crate::db::StatementOutcome::rollback(&out[out.len() - 1], error));
                        }
                        break;
                    }
                    if opts.stop_on_error || lost || cancelled {
                        break;
                    }
                    continue;
                }
            }
            out.push(outcome);
            on_progress(idx + 1, total);
        }
        out
    }

    /// Run a query returning text-castable columns as optional strings.
    /// Non-text columns must be cast to `text` in the SQL.
    pub(crate) async fn rows(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) -> Result<Vec<Vec<Option<String>>>> {
        let rows = self.client.query(sql, params).await.map_err(map_err)?;
        let mut out = Vec::with_capacity(rows.len());
        for r in &rows {
            let mut v = Vec::with_capacity(r.len());
            for i in 0..r.len() {
                v.push(r.try_get::<_, Option<String>>(i).map_err(map_err)?);
            }
            out.push(v);
        }
        Ok(out)
    }

    // ---- metadata --------------------------------------------------------

    pub async fn list_databases(&mut self) -> Result<Vec<DatabaseInfo>> {
        let rows = self
            .rows(
                "SELECT n.nspname, \
                 (SELECT pg_encoding_to_char(encoding) FROM pg_database WHERE datname = current_database()), \
                 (SELECT datcollate FROM pg_database WHERE datname = current_database()) \
                 FROM pg_namespace n WHERE n.nspname NOT LIKE 'pg\\_toast%' AND n.nspname NOT LIKE 'pg\\_temp%' \
                 ORDER BY n.nspname",
                &[],
            )
            .await?;
        Ok(rows.iter().map(|r| DatabaseInfo { name: s(r, 0), charset: s(r, 1), collation: s(r, 2) }).collect())
    }

    pub async fn list_objects(&mut self, db: &str) -> Result<DbObjects> {
        let t = self
            .rows(
                "SELECT c.relname, COALESCE(am.amname, CASE c.relkind WHEN 'p' THEN 'partitioned' WHEN 'f' THEN 'foreign' ELSE '' END), \
                 GREATEST(c.reltuples, 0)::bigint::text, \
                 CASE WHEN c.relkind = 'f' THEN '0' ELSE pg_table_size(c.oid)::text END, \
                 CASE WHEN c.relkind IN ('r','p','m') THEN pg_indexes_size(c.oid)::text ELSE '0' END, \
                 COALESCE(obj_description(c.oid, 'pg_class'), '') \
                 FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace LEFT JOIN pg_am am ON am.oid = c.relam \
                 WHERE n.nspname = $1 AND c.relkind IN ('r','p','f') ORDER BY c.relname",
                &[&db],
            )
            .await?;
        let tables = t
            .iter()
            .map(|r| TableInfo {
                name: s(r, 0),
                engine: s(r, 1),
                rows: num(r, 2),
                data_length: num(r, 3),
                index_length: num(r, 4),
                comment: s(r, 5),
                ..Default::default()
            })
            .collect();
        let views = self
            .rows(
                "SELECT c.relname FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
                 WHERE n.nspname = $1 AND c.relkind IN ('v','m') ORDER BY c.relname",
                &[&db],
            )
            .await?
            .iter()
            .map(|r| s(r, 0))
            .collect();
        let routines = self
            .rows(
                "SELECT p.proname, p.prokind::text, COALESCE(pg_get_function_result(p.oid), ''), \
                 pg_get_userbyid(p.proowner), COALESCE(obj_description(p.oid, 'pg_proc'), '') \
                 FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace \
                 WHERE n.nspname = $1 AND p.prokind IN ('f','p','w') \
                 AND NOT EXISTS (SELECT 1 FROM pg_depend d WHERE d.objid = p.oid AND d.deptype = 'e') \
                 ORDER BY p.proname, p.oid",
                &[&db],
            )
            .await?;
        let mut procedures = Vec::new();
        let mut functions = Vec::new();
        for r in &routines {
            let info = RoutineInfo { name: s(r, 0), returns: s(r, 2), definer: s(r, 3), comment: s(r, 4) };
            if s(r, 1) == "p" {
                procedures.push(info);
            } else {
                functions.push(info);
            }
        }
        let triggers = self
            .rows(
                "SELECT t.tgname, c.relname, t.tgtype::int::text FROM pg_trigger t \
                 JOIN pg_class c ON c.oid = t.tgrelid JOIN pg_namespace n ON n.oid = c.relnamespace \
                 WHERE n.nspname = $1 AND NOT t.tgisinternal ORDER BY t.tgname",
                &[&db],
            )
            .await?
            .iter()
            .map(|r| {
                let (timing, event) = trigger_kind(num(r, 2) as u32);
                TriggerInfo { name: s(r, 0), table: s(r, 1), timing, event }
            })
            .collect();
        Ok(DbObjects { tables, views, procedures, functions, triggers, events: Vec::new(), ..Default::default() })
    }

    pub async fn columns(&mut self, db: &str, table: &str) -> Result<Vec<ColumnInfo>> {
        let rows = self.rows(&format!("{COLUMNS_SQL} AND n.nspname = $1 AND c.relname = $2 ORDER BY a.attnum"), &[&db, &table]).await?;
        Ok(rows.iter().map(|r| column_from_row(r)).collect())
    }

    /// Labels of the columns whose type is an enum.
    pub(crate) async fn enum_columns(&mut self, db: &str, table: &str) -> Result<Vec<(String, Vec<String>)>> {
        let rows = self
            .rows(
                "SELECT a.attname::text, e.enumlabel::text FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid \
                 JOIN pg_namespace n ON n.oid = c.relnamespace JOIN pg_enum e ON e.enumtypid = a.atttypid \
                 WHERE n.nspname = $1 AND c.relname = $2 AND NOT a.attisdropped ORDER BY a.attnum, e.enumsortorder",
                &[&db, &table],
            )
            .await?;
        let mut out: Vec<(String, Vec<String>)> = Vec::new();
        for r in rows {
            let [Some(column), Some(label)] = [r[0].clone(), r[1].clone()] else { continue };
            match out.last_mut().filter(|c| c.0 == column) {
                Some(c) => c.1.push(label),
                None => out.push((column, vec![label])),
            }
        }
        Ok(out)
    }

    pub async fn all_columns(&mut self, db: &str) -> Result<BTreeMap<String, Vec<ColumnInfo>>> {
        let rows = self.rows(&format!("{COLUMNS_SQL} AND n.nspname = $1 ORDER BY c.relname, a.attnum"), &[&db]).await?;
        let mut map: BTreeMap<String, Vec<ColumnInfo>> = BTreeMap::new();
        for r in &rows {
            map.entry(s(r, 0)).or_default().push(column_from_row(r));
        }
        Ok(map)
    }

    /// Indexes with their real names; `.1` = backs the primary key.
    async fn indexes_raw(&mut self, db: &str, table: &str) -> Result<Vec<(IndexInfo, bool)>> {
        let rows = self
            .rows(
                "SELECT ic.relname, i.indisunique::text, i.indisprimary::text, upper(am.amname), k.n::text, \
                 CASE WHEN i.indkey[k.n - 1] > 0 THEN \
                   (SELECT attname::text FROM pg_attribute WHERE attrelid = i.indrelid AND attnum = i.indkey[k.n - 1]) \
                 ELSE pg_get_indexdef(i.indexrelid, k.n, true) END, \
                 ((i.indoption[k.n - 1]) & 1)::text, COALESCE(obj_description(ic.oid, 'pg_class'), '') \
                 FROM pg_index i JOIN pg_class ic ON ic.oid = i.indexrelid JOIN pg_class tc ON tc.oid = i.indrelid \
                 JOIN pg_namespace n ON n.oid = tc.relnamespace JOIN pg_am am ON am.oid = ic.relam \
                 CROSS JOIN LATERAL generate_series(1, i.indnkeyatts::int) AS k(n) \
                 WHERE n.nspname = $1 AND tc.relname = $2 ORDER BY ic.relname, k.n",
                &[&db, &table],
            )
            .await?;
        let mut out: Vec<(IndexInfo, bool)> = Vec::new();
        for r in &rows {
            let name = s(r, 0);
            let col = IndexColumn { name: s(r, 5), sub_part: None, descending: s(r, 6) == "1" };
            if let Some((ix, _)) = out.iter_mut().find(|(i, _)| i.name == name) {
                ix.columns.push(col);
            } else {
                out.push((
                    IndexInfo { name, unique: s(r, 1) == "true", index_type: s(r, 3), columns: vec![col], comment: s(r, 7) },
                    s(r, 2) == "true",
                ));
            }
        }
        out.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.name.cmp(&b.0.name)));
        Ok(out)
    }

    /// Indexes of a table. The primary key index is reported as `PRIMARY`.
    pub async fn indexes(&mut self, db: &str, table: &str) -> Result<Vec<IndexInfo>> {
        Ok(self
            .indexes_raw(db, table)
            .await?
            .into_iter()
            .map(|(mut i, pk)| {
                if pk {
                    i.name = "PRIMARY".into();
                }
                i
            })
            .collect())
    }

    async fn fks(&mut self, db: &str, table: Option<&str>) -> Result<Vec<ForeignKeyInfo>> {
        let sql = "SELECT tc.relname, con.conname, att.attname::text, rn.nspname::text, rc.relname::text, ratt.attname::text, \
             con.confupdtype::text, con.confdeltype::text \
             FROM pg_constraint con JOIN pg_class tc ON tc.oid = con.conrelid \
             JOIN pg_namespace n ON n.oid = tc.relnamespace \
             JOIN pg_class rc ON rc.oid = con.confrelid JOIN pg_namespace rn ON rn.oid = rc.relnamespace \
             CROSS JOIN LATERAL unnest(con.conkey, con.confkey) WITH ORDINALITY AS u(a, b, ord) \
             JOIN pg_attribute att ON att.attrelid = con.conrelid AND att.attnum = u.a \
             JOIN pg_attribute ratt ON ratt.attrelid = con.confrelid AND ratt.attnum = u.b \
             WHERE con.contype = 'f' AND n.nspname = $1";
        let rows = match table {
            Some(t) => self.rows(&format!("{sql} AND tc.relname = $2 ORDER BY tc.relname, con.conname, u.ord"), &[&db, &t]).await?,
            None => self.rows(&format!("{sql} ORDER BY tc.relname, con.conname, u.ord"), &[&db]).await?,
        };
        let rule = |c: &str| match c {
            "a" => "NO ACTION",
            "r" => "RESTRICT",
            "c" => "CASCADE",
            "n" => "SET NULL",
            "d" => "SET DEFAULT",
            _ => "NO ACTION",
        };
        let mut out: Vec<ForeignKeyInfo> = Vec::new();
        for r in &rows {
            let (t, name) = (s(r, 0), s(r, 1));
            if let Some(fk) = out.iter_mut().find(|f| f.name == name && f.table == t) {
                fk.columns.push(s(r, 2));
                fk.ref_columns.push(s(r, 5));
            } else {
                out.push(ForeignKeyInfo {
                    name,
                    table: t,
                    columns: vec![s(r, 2)],
                    ref_schema: s(r, 3),
                    ref_table: s(r, 4),
                    ref_columns: vec![s(r, 5)],
                    on_update: rule(&s(r, 6)).into(),
                    on_delete: rule(&s(r, 7)).into(),
                });
            }
        }
        Ok(out)
    }

    pub async fn foreign_keys(&mut self, db: &str, table: &str) -> Result<Vec<ForeignKeyInfo>> {
        self.fks(db, Some(table)).await
    }

    /// Foreign keys of every table of the schema, including ones that
    /// reference other schemas (`ref_schema`).
    pub async fn all_foreign_keys(&mut self, db: &str) -> Result<Vec<ForeignKeyInfo>> {
        self.fks(db, None).await
    }

    pub async fn check_constraints(&mut self, db: &str, table: &str) -> Result<Vec<CheckInfo>> {
        let rows = self
            .rows(
                "SELECT con.conname, pg_get_expr(con.conbin, con.conrelid) FROM pg_constraint con \
                 JOIN pg_class c ON c.oid = con.conrelid JOIN pg_namespace n ON n.oid = c.relnamespace \
                 WHERE con.contype = 'c' AND n.nspname = $1 AND c.relname = $2 ORDER BY con.conname",
                &[&db, &table],
            )
            .await?;
        Ok(rows.iter().map(|r| CheckInfo { name: s(r, 0), clause: s(r, 1) }).collect())
    }

    pub async fn primary_key(&mut self, db: &str, table: &str) -> Result<Vec<String>> {
        let ix = self.indexes_raw(db, table).await?;
        if let Some((pk, _)) = ix.iter().find(|(_, p)| *p) {
            return Ok(pk.columns.iter().map(|c| c.name.clone()).collect());
        }
        // First unique, non-partial index over NOT NULL plain columns.
        let cols = self.columns(db, table).await?;
        let partial: Vec<String> = self
            .rows(
                "SELECT ic.relname FROM pg_index i JOIN pg_class ic ON ic.oid = i.indexrelid \
                 JOIN pg_class tc ON tc.oid = i.indrelid JOIN pg_namespace n ON n.oid = tc.relnamespace \
                 WHERE n.nspname = $1 AND tc.relname = $2 AND (i.indpred IS NOT NULL OR i.indexprs IS NOT NULL)",
                &[&db, &table],
            )
            .await?
            .iter()
            .map(|r| s(r, 0))
            .collect();
        for (i, _) in ix.iter().filter(|(i, _)| i.unique && !partial.contains(&i.name)) {
            let ok = i.columns.iter().all(|ic| cols.iter().find(|c| c.name == ic.name).map(|c| !c.nullable).unwrap_or(false));
            if ok {
                return Ok(i.columns.iter().map(|c| c.name.clone()).collect());
            }
        }
        Ok(Vec::new())
    }

    async fn relation_oid(&mut self, db: &str, name: &str) -> Result<(String, String)> {
        let rows = self
            .rows(
                "SELECT c.oid::text, c.relkind::text FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
                 WHERE n.nspname = $1 AND c.relname = $2 AND c.relkind IN ('r','p','f','v','m')",
                &[&db, &name],
            )
            .await?;
        rows.first().map(|r| (s(r, 0), s(r, 1))).ok_or_else(|| Error::invalid(format!("{db}.{name} not found")))
    }

    pub async fn show_create(&mut self, kind: ObjectKind, db: &str, name: &str) -> Result<String> {
        match kind {
            ObjectKind::Table | ObjectKind::View => {
                let (oid, relkind) = self.relation_oid(db, name).await?;
                match relkind.as_str() {
                    "v" | "m" => {
                        let def = self.rows("SELECT pg_get_viewdef($1::text::oid, true)", &[&oid]).await?;
                        let body = def.first().map(|r| s(r, 0)).unwrap_or_default();
                        let body = body.trim_end().trim_end_matches(';');
                        Ok(if relkind == "m" {
                            format!("CREATE MATERIALIZED VIEW {} AS\n{body}\nWITH DATA;", qualified(db, name))
                        } else {
                            format!("CREATE OR REPLACE VIEW {} AS\n{body};", qualified(db, name))
                        })
                    }
                    _ => self.table_ddl(db, name, &oid, &relkind).await,
                }
            }
            ObjectKind::Procedure | ObjectKind::Function => {
                let wanted = if kind == ObjectKind::Procedure { "p" } else { "f" };
                let rows = self
                    .rows(
                        "SELECT pg_get_functiondef(p.oid) FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace \
                         WHERE n.nspname = $1 AND p.proname = $2 AND (p.prokind::text = $3 OR ($3 = 'f' AND p.prokind::text = 'w')) \
                         ORDER BY p.oid",
                        &[&db, &name, &wanted],
                    )
                    .await?;
                if rows.is_empty() {
                    return Err(Error::invalid(format!("{} {name} not found", kind.keyword())));
                }
                Ok(rows.iter().map(|r| s(r, 0).trim_end().to_string()).collect::<Vec<_>>().join(";\n\n") + ";")
            }
            ObjectKind::Trigger => {
                let rows = self
                    .rows(
                        "SELECT pg_get_triggerdef(t.oid, true) FROM pg_trigger t JOIN pg_class c ON c.oid = t.tgrelid \
                         JOIN pg_namespace n ON n.oid = c.relnamespace \
                         WHERE n.nspname = $1 AND t.tgname = $2 AND NOT t.tgisinternal ORDER BY t.oid",
                        &[&db, &name],
                    )
                    .await?;
                if rows.is_empty() {
                    return Err(Error::invalid(format!("Trigger {name} not found")));
                }
                Ok(rows.iter().map(|r| format!("{};", s(r, 0))).collect::<Vec<_>>().join("\n\n"))
            }
            ObjectKind::Event => Err(super::unsupported(EngineKind::Postgres, "events")),
            other => Err(super::unsupported(EngineKind::Postgres, other.plural())),
        }
    }

    /// Reconstruct `CREATE TABLE` (+ indexes and comments) from the catalog.
    async fn table_ddl(&mut self, db: &str, name: &str, oid: &str, relkind: &str) -> Result<String> {
        let cols = self.columns(db, name).await?;
        let mut lines: Vec<String> = Vec::new();
        for c in &cols {
            let mut l = format!("    {} {}", quote_ident(&c.name), c.column_type);
            if !c.collation.is_empty() {
                l.push_str(&format!(" COLLATE {}", quote_ident(&c.collation)));
            }
            let extra = c.extra.to_ascii_lowercase();
            if c.is_generated() {
                l.push_str(&format!(" GENERATED ALWAYS AS ({}) STORED", c.generation_expression));
            } else if extra.contains("identity always") {
                l.push_str(" GENERATED ALWAYS AS IDENTITY");
            } else if extra.contains("identity by default") {
                l.push_str(" GENERATED BY DEFAULT AS IDENTITY");
            } else if let Some(d) = &c.default {
                l.push_str(&format!(" DEFAULT {d}"));
            }
            if !c.nullable {
                l.push_str(" NOT NULL");
            }
            lines.push(l);
        }
        let cons = self
            .rows(
                "SELECT conname, pg_get_constraintdef(oid, true) FROM pg_constraint \
                 WHERE conrelid = $1::text::oid AND contype IN ('p','u','c','f','x') \
                 ORDER BY CASE contype WHEN 'p' THEN 0 WHEN 'u' THEN 1 WHEN 'c' THEN 2 WHEN 'f' THEN 3 ELSE 4 END, conname",
                &[&oid],
            )
            .await?;
        for r in &cons {
            lines.push(format!("    CONSTRAINT {} {}", quote_ident(&s(r, 0)), s(r, 1)));
        }
        let prefix = if relkind == "f" { "CREATE FOREIGN TABLE" } else { "CREATE TABLE" };
        let mut out = format!("{prefix} {} (\n{}\n)", qualified(db, name), lines.join(",\n"));
        if relkind == "p" {
            let k = self.rows("SELECT pg_get_partkeydef($1::text::oid)", &[&oid]).await?;
            if let Some(r) = k.first() {
                out.push_str(&format!("\nPARTITION BY {}", s(r, 0)));
            }
        }
        out.push_str(";\n");
        let ixs = self
            .rows(
                "SELECT pg_get_indexdef(i.indexrelid) FROM pg_index i WHERE i.indrelid = $1::text::oid \
                 AND NOT EXISTS (SELECT 1 FROM pg_constraint c WHERE c.conindid = i.indexrelid AND c.contype IN ('p','u','x')) \
                 ORDER BY 1",
                &[&oid],
            )
            .await?;
        if !ixs.is_empty() {
            out.push('\n');
            for r in &ixs {
                out.push_str(&format!("{};\n", s(r, 0)));
            }
        }
        let tcomment = self.rows("SELECT obj_description($1::text::oid, 'pg_class')", &[&oid]).await?;
        let mut comments = String::new();
        if let Some(c) = tcomment.first().and_then(|r| r[0].clone()) {
            comments.push_str(&format!("COMMENT ON TABLE {} IS {};\n", qualified(db, name), quote_literal(&c)));
        }
        for c in cols.iter().filter(|c| !c.comment.is_empty()) {
            comments.push_str(&format!(
                "COMMENT ON COLUMN {}.{} IS {};\n",
                qualified(db, name),
                quote_ident(&c.name),
                quote_literal(&c.comment)
            ));
        }
        if !comments.is_empty() {
            out.push('\n');
            out.push_str(&comments);
        }
        Ok(out)
    }

    // ---- data ------------------------------------------------------------

    /// Column name → full type for casting edited values.
    fn type_map(cols: &[ColumnInfo]) -> BTreeMap<String, ColumnInfo> {
        cols.iter().map(|c| (c.name.clone(), c.clone())).collect()
    }

    pub async fn browse(&mut self, req: &BrowseRequest) -> Result<Page> {
        let cols = self.columns(&req.db, &req.table).await?;
        if cols.is_empty() {
            return Err(Error::invalid(format!("{}.{} not found", req.db, req.table)));
        }
        let key_columns = self.primary_key(&req.db, &req.table).await?;
        let types = Self::type_map(&cols);
        let (where_sql, params) = where_clause(req, &types)?;
        let select_list = cols.iter().map(|c| format!("{0}::text AS {0}", quote_ident(&c.name))).collect::<Vec<_>>().join(", ");
        let table = qualified(&req.db, &req.table);
        let mut sql = format!("SELECT {select_list} FROM {table}{where_sql}");
        sql.push_str(&req.order_clause(quote_ident));
        if req.limit > 0 {
            sql.push_str(&format!(" LIMIT {} OFFSET {}", req.limit, req.offset));
        }
        let refs: Vec<&(dyn ToSql + Sync)> = params.iter().map(|p| p as &(dyn ToSql + Sync)).collect();
        let rows = self.client.query(&sql, &refs).await.map_err(map_err)?;
        let columns = cols
            .iter()
            .map(|c| ColumnMeta {
                name: c.name.clone(),
                org_name: c.name.clone(),
                table: req.table.clone(),
                org_table: req.table.clone(),
                schema: req.db.clone(),
                type_name: c.column_type.clone(),
                numeric: numeric_type_name(&c.data_type),
                binary: c.data_type == "bytea",
                primary_key: key_columns.contains(&c.name),
                not_null: !c.nullable,
                auto_increment: c.is_auto_increment(),
                unsigned: false,
            })
            .collect();
        let mut result = ResultSet { columns, ..Default::default() };
        for r in &rows {
            let mut row = Vec::with_capacity(cols.len());
            for (i, col) in cols.iter().enumerate() {
                row.push(match r.try_get::<_, Option<String>>(i).map_err(map_err)? {
                    // `bytea` arrives as `\x0a1b`; hand on the bytes.
                    Some(t) if col.data_type == "bytea" => {
                        t.strip_prefix("\\x").and_then(crate::db::value::parse_hex).map(Cell::Bytes).unwrap_or(Cell::Text(t))
                    }
                    Some(t) => Cell::Text(t),
                    None => Cell::Null,
                });
            }
            result.rows.push(row);
        }
        result.total_rows = result.rows.len() as u64;
        let count_sql = format!("SELECT count(*)::text FROM {table}{where_sql}");
        let total =
            self.client.query_one(&count_sql, &refs).await.map_err(map_err)?.try_get::<_, String>(0).map_err(map_err)?.parse().unwrap_or(0);
        Ok(Page { result, total, key_columns })
    }

    pub async fn apply_changes(&mut self, db: &str, table: &str, changes: &[RowChange], whole_row: bool) -> Result<ApplyReport> {
        self.apply_changes_with(db, table, changes, whole_row, false).await
    }

    /// `nested`: inside the user's open transaction, using a savepoint.
    pub async fn apply_changes_with(
        &mut self,
        db: &str,
        table: &str,
        changes: &[RowChange],
        whole_row: bool,
        nested: bool,
    ) -> Result<ApplyReport> {
        let cols = self.columns(db, table).await?;
        let types = Self::type_map(&cols);
        let mut built = Vec::with_capacity(changes.len());
        for ch in changes {
            let mut params: Vec<Option<String>> = Vec::new();
            let sql = change_sql(db, table, ch, whole_row, &mut |col, cell| {
                let ty = types.get(col).ok_or_else(|| Error::invalid(format!("Unknown column '{col}' in {db}.{table}")))?;
                params.push(cell_text(cell));
                Ok(format!("${}::text::{}", params.len(), ty.column_type))
            })?;
            built.push((sql, params));
        }
        let (begin, commit, rollback) = if nested {
            ("SAVEPOINT sqlvanta_grid", "RELEASE SAVEPOINT sqlvanta_grid", "ROLLBACK TO SAVEPOINT sqlvanta_grid")
        } else {
            ("BEGIN", "COMMIT", "ROLLBACK")
        };
        self.client.batch_execute(begin).await.map_err(map_err)?;
        let written = self.write_changes(changes, built).await;
        let ended = self.client.batch_execute(if written.is_ok() { commit } else { rollback }).await;
        let report = written?;
        ended.map_err(map_err)?;
        Ok(report)
    }

    async fn write_changes(&self, changes: &[RowChange], built: Vec<(String, Vec<Option<String>>)>) -> Result<ApplyReport> {
        let mut report = ApplyReport::default();
        for (ch, (sql, params)) in changes.iter().zip(built) {
            let refs: Vec<&(dyn ToSql + Sync)> = params.iter().map(|p| p as &(dyn ToSql + Sync)).collect();
            let n = self.client.execute(sql.as_str(), &refs).await.map_err(map_err)?;
            match ch {
                RowChange::Insert { .. } => {
                    report.inserted += n;
                    report.insert_ids.push(None);
                }
                RowChange::Update { .. } | RowChange::Delete { .. } => {
                    if n != 1 {
                        return Err(Error::invalid(format!(
                            "A row to {} matched {n} rows instead of 1 — it was probably changed or deleted by someone else. Nothing was saved; reload the data and try again.",
                            if matches!(ch, RowChange::Update { .. }) { "update" } else { "delete" }
                        )));
                    }
                    if matches!(ch, RowChange::Update { .. }) {
                        report.updated += 1;
                    } else {
                        report.deleted += 1;
                    }
                }
            }
        }
        Ok(report)
    }

    /// Statements `apply_changes` would run, with values inlined as
    /// literals. `numeric` lists the numeric columns (written unquoted).
    pub fn preview_changes(&self, db: &str, table: &str, changes: &[RowChange], whole_row: bool, numeric: &[String]) -> String {
        preview_sql(db, table, changes, whole_row, numeric)
    }

    // ---- session ---------------------------------------------------------

    pub async fn use_database(&mut self, db: &str) -> Result<()> {
        check_ident(db, "Schema name")?;
        self.client.batch_execute(&format!("SET search_path TO {}", quote_ident(db))).await.map_err(map_err)
    }

    pub async fn current_database(&mut self) -> Result<Option<String>> {
        let r = self.rows("SELECT current_schema()::text", &[]).await?;
        Ok(r.first().and_then(|r| r[0].clone()))
    }

    /// Run `EXPLAIN …`, which the server must parse as a single statement.
    async fn run_explain(&self, sql: String) -> Result<RunResult> {
        self.client.prepare(&sql).await.map_err(map_err)?;
        self.run(&sql, 0).await
    }

    pub async fn explain(&mut self, sql: &str) -> Result<ResultSet> {
        let mut r = self.run_explain(format!("EXPLAIN {sql}")).await?;
        Ok(r.sets.pop().unwrap_or_default())
    }

    /// `EXPLAIN (FORMAT JSON)` plan text (the statement is not executed).
    pub async fn explain_json(&mut self, sql: &str) -> Result<String> {
        let r = self.run_explain(format!("EXPLAIN (FORMAT JSON) {sql}")).await?;
        r.sets
            .first()
            .and_then(|s| s.rows.first())
            .and_then(|row| row.first())
            .and_then(|c| c.as_text())
            .ok_or_else(|| Error::invalid("EXPLAIN returned no plan"))
    }

    pub async fn processlist(&mut self) -> Result<ResultSet> {
        let mut r = self
            .run(
                "SELECT pid AS \"Id\", COALESCE(usename, '') AS \"User\", COALESCE(client_addr::text, '') AS \"Host\", \
                 COALESCE(datname, '') AS \"db\", COALESCE(state, '') AS \"Command\", \
                 COALESCE(EXTRACT(EPOCH FROM (now() - COALESCE(query_start, backend_start)))::bigint, 0) AS \"Time\", \
                 COALESCE(wait_event_type || ': ' || wait_event, '') AS \"State\", \
                 left(COALESCE(query, ''), 2000) AS \"Info\" \
                 FROM pg_stat_activity WHERE datname IS NOT NULL AND pid <> pg_backend_pid() \
                 ORDER BY 6 DESC",
                0,
            )
            .await?;
        let mut set = r.sets.pop().unwrap_or_default();
        for c in &mut set.columns {
            c.numeric = matches!(c.name.as_str(), "Id" | "Time");
        }
        Ok(set)
    }

    /// `query_only`: cancel the running statement; otherwise terminate the
    /// backend.
    pub async fn kill(&mut self, id: u64, query_only: bool) -> Result<()> {
        let f = if query_only { "pg_cancel_backend" } else { "pg_terminate_backend" };
        let ok: bool =
            self.client.query_one(&format!("SELECT {f}($1::int)"), &[&(id as i32)]).await.map_err(map_err)?.try_get(0).map_err(map_err)?;
        if ok {
            Ok(())
        } else {
            Err(Error::invalid(format!("No backend with id {id} could be signalled")))
        }
    }

    /// The settings of `pg_settings` with their units.
    pub async fn variables(&mut self) -> Result<Vec<(String, String)>> {
        let rows = self.rows("SELECT name, current_setting(name) FROM pg_settings ORDER BY name", &[]).await?;
        Ok(rows.iter().map(|r| (s(r, 0), s(r, 1))).collect())
    }

    pub async fn status(&mut self) -> Result<Vec<(String, String)>> {
        let mut out = Vec::new();
        let r = self
            .rows(
                "SELECT EXTRACT(EPOCH FROM now() - pg_postmaster_start_time())::bigint::text, \
                 (SELECT count(*) FROM pg_stat_activity WHERE backend_type = 'client backend')::text, \
                 current_setting('max_connections'), pg_database_size(current_database())::text, current_setting('block_size')",
                &[],
            )
            .await?;
        if let Some(r) = r.first() {
            out.push(("Uptime".into(), s(r, 0)));
            out.push(("Threads_connected".into(), s(r, 1)));
            out.push(("max_connections".into(), s(r, 2)));
            out.push(("database_size_bytes".into(), s(r, 3)));
            out.push(("block_size".into(), s(r, 4)));
        }
        let names = [
            "numbackends",
            "xact_commit",
            "xact_rollback",
            "blks_read",
            "blks_hit",
            "tup_returned",
            "tup_fetched",
            "tup_inserted",
            "tup_updated",
            "tup_deleted",
            "conflicts",
            "temp_files",
            "temp_bytes",
            "deadlocks",
        ];
        let sql = format!(
            "SELECT {}, COALESCE(EXTRACT(EPOCH FROM stats_reset), 0)::text FROM pg_stat_database WHERE datname = current_database()",
            names.iter().map(|n| format!("{n}::text")).collect::<Vec<_>>().join(", ")
        );
        if let Some(r) = self.rows(&sql, &[]).await?.first() {
            for (i, n) in names.iter().enumerate() {
                out.push((n.to_string(), s(r, i)));
            }
            out.push(("stats_reset".into(), s(r, names.len())));
        }
        Ok(out)
    }

    // ---- designer --------------------------------------------------------

    pub async fn table_design(&mut self, db: &str, table: &str) -> Result<TableDesign> {
        let cols = self.columns(db, table).await?;
        if cols.is_empty() {
            return Err(Error::invalid(format!("{db}.{table} not found")));
        }
        let raw = self.indexes_raw(db, table).await?;
        let fks = self.foreign_keys(db, table).await?;
        let checks = self.check_constraints(db, table).await?;
        let (oid, _) = self.relation_oid(db, table).await?;
        let comment = self
            .rows("SELECT COALESCE(obj_description($1::text::oid, 'pg_class'), '')", &[&oid])
            .await?
            .first()
            .map(|r| s(r, 0))
            .unwrap_or_default();
        let indexes = raw
            .iter()
            .map(|(i, pk)| IndexDef {
                name: i.name.clone(),
                kind: if *pk {
                    IndexKind::Primary
                } else if i.unique {
                    IndexKind::Unique
                } else {
                    IndexKind::Index
                },
                parts: i.columns.iter().map(|c| IndexPart { column: c.name.clone(), length: None, descending: c.descending }).collect(),
                comment: i.comment.clone(),
                original_name: Some(i.name.clone()),
            })
            .collect();
        Ok(TableDesign {
            name: table.to_string(),
            engine: String::new(),
            collation: String::new(),
            comment,
            columns: cols.iter().map(column_def_from_info).collect(),
            indexes,
            foreign_keys: fks
                .iter()
                .map(|f| ForeignKeyDef {
                    name: f.name.clone(),
                    columns: f.columns.clone(),
                    ref_schema: if f.ref_schema == db { String::new() } else { f.ref_schema.clone() },
                    ref_table: f.ref_table.clone(),
                    ref_columns: f.ref_columns.clone(),
                    on_delete: f.on_delete.clone(),
                    on_update: f.on_update.clone(),
                    original_name: Some(f.name.clone()),
                })
                .collect(),
            checks: checks
                .iter()
                .map(|c| CheckDef { name: c.name.clone(), clause: c.clause.clone(), original_name: Some(c.name.clone()) })
                .collect(),
            original_name: Some(table.to_string()),
            options: Default::default(),
        })
    }

    /// `CREATE TABLE` (new) or `ALTER TABLE` statements for the designer.
    /// Column order changes are ignored (PostgreSQL cannot reorder columns).
    pub fn design_sql(&self, db: &str, old: Option<&TableDesign>, new: &TableDesign) -> Result<Vec<String>> {
        design_sql_impl(db, old, new, self.major)
    }
}

// ---------------------------------------------------------------------------
// Row helpers
// ---------------------------------------------------------------------------

fn s(r: &[Option<String>], i: usize) -> String {
    r.get(i).cloned().flatten().unwrap_or_default()
}

fn num(r: &[Option<String>], i: usize) -> u64 {
    r.get(i).cloned().flatten().and_then(|v| v.parse::<i64>().ok()).map(|v| v.max(0) as u64).unwrap_or(0)
}

fn trigger_kind(tgtype: u32) -> (String, String) {
    let timing = if tgtype & 64 != 0 {
        "INSTEAD OF"
    } else if tgtype & 2 != 0 {
        "BEFORE"
    } else {
        "AFTER"
    };
    let mut ev = Vec::new();
    for (bit, name) in [(4, "INSERT"), (8, "DELETE"), (16, "UPDATE"), (32, "TRUNCATE")] {
        if tgtype & bit != 0 {
            ev.push(name);
        }
    }
    (timing.to_string(), ev.join(" OR "))
}

const COLUMNS_SQL: &str = "SELECT c.relname, a.attname, format_type(a.atttypid, a.atttypmod), format_type(a.atttypid, NULL), \
     a.attnotnull::text, CASE WHEN a.attgenerated = '' THEN pg_get_expr(d.adbin, d.adrelid) END, \
     a.attidentity::text, a.attgenerated::text, \
     CASE WHEN EXISTS (SELECT 1 FROM pg_index i WHERE i.indrelid = a.attrelid AND i.indisprimary AND a.attnum = ANY (i.indkey)) THEN 'PRI' \
          WHEN EXISTS (SELECT 1 FROM pg_index i WHERE i.indrelid = a.attrelid AND i.indisunique AND i.indnkeyatts = 1 AND i.indkey[0] = a.attnum) THEN 'UNI' \
          WHEN EXISTS (SELECT 1 FROM pg_index i WHERE i.indrelid = a.attrelid AND i.indkey[0] = a.attnum) THEN 'MUL' ELSE '' END, \
     COALESCE(col_description(a.attrelid, a.attnum), ''), \
     CASE WHEN a.attcollation <> 0 AND co.collname <> 'default' THEN co.collname::text ELSE '' END, \
     CASE WHEN a.attgenerated <> '' THEN pg_get_expr(d.adbin, d.adrelid) ELSE '' END, a.attnum::text \
     FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid JOIN pg_namespace n ON n.oid = c.relnamespace \
     LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum \
     LEFT JOIN pg_collation co ON co.oid = a.attcollation \
     WHERE c.relkind IN ('r','p','f','v','m') AND a.attnum > 0 AND NOT a.attisdropped ";

fn column_from_row(r: &[Option<String>]) -> ColumnInfo {
    let default = r.get(5).cloned().flatten();
    let identity = s(r, 6);
    let generated = !s(r, 7).is_empty();
    let serial = default.as_deref().map(|d| d.starts_with("nextval(")).unwrap_or(false);
    let extra = if generated {
        "STORED GENERATED".to_string()
    } else if identity == "a" {
        "auto_increment identity always".to_string()
    } else if identity == "d" {
        "auto_increment identity by default".to_string()
    } else if serial {
        "auto_increment".to_string()
    } else {
        String::new()
    };
    ColumnInfo {
        name: s(r, 1),
        column_type: s(r, 2),
        data_type: s(r, 3),
        nullable: s(r, 4) != "true",
        default: if generated { None } else { default },
        extra,
        key: s(r, 8),
        comment: s(r, 9),
        charset: String::new(),
        collation: s(r, 10),
        generation_expression: s(r, 11),
        ordinal: num(r, 12) as u32,
    }
}

/// Parse a catalog default expression into the shared model: numbers and
/// plain (optionally cast) string constants become literals.
fn parse_pg_default(c: &ColumnInfo) -> DefaultValue {
    let Some(d) = c.default.as_deref() else {
        return DefaultValue::None;
    };
    if c.is_auto_increment() {
        return DefaultValue::None;
    }
    let t = d.trim();
    if t.eq_ignore_ascii_case("null") || t.to_ascii_lowercase().starts_with("null::") {
        return DefaultValue::Null;
    }
    if looks_numeric(t) {
        return DefaultValue::Literal(t.to_string());
    }
    if let Some(rest) = t.strip_prefix('\'') {
        // Find the closing quote (doubled quotes are escapes).
        let b = rest.as_bytes();
        let mut i = 0;
        let mut val = String::new();
        while i < b.len() {
            if b[i] == b'\'' {
                if i + 1 < b.len() && b[i + 1] == b'\'' {
                    val.push('\'');
                    i += 2;
                    continue;
                }
                let after = &rest[i + 1..];
                if after.is_empty()
                    || (after.starts_with("::")
                        && after[2..]
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '_' | '(' | ')' | ',' | '[' | ']' | '.')))
                {
                    return DefaultValue::Literal(val);
                }
                break;
            }
            let ch = rest[i..].chars().next().unwrap();
            val.push(ch);
            i += ch.len_utf8();
        }
    }
    DefaultValue::Expression(t.to_string())
}

fn column_def_from_info(c: &ColumnInfo) -> ColumnDef {
    ColumnDef {
        name: c.name.clone(),
        data_type: c.column_type.clone(),
        nullable: c.nullable,
        default: if c.is_generated() { DefaultValue::None } else { parse_pg_default(c) },
        auto_increment: c.is_auto_increment(),
        on_update: String::new(),
        comment: c.comment.clone(),
        collation: c.collation.clone(),
        generated: if c.is_generated() { c.generation_expression.clone() } else { String::new() },
        generated_stored: c.is_generated(),
        original_name: Some(c.name.clone()),
    }
}

// ---------------------------------------------------------------------------
// Data editing SQL
// ---------------------------------------------------------------------------

/// Types without an equality operator are compared as text.
fn needs_text_compare(data_type: &str) -> bool {
    matches!(data_type, "json" | "xml" | "point" | "box" | "line" | "lseg" | "path" | "polygon" | "circle")
}

fn like_escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '%' | '_' | '\\') {
            o.push('\\');
        }
        o.push(c);
    }
    o
}

fn where_clause(req: &BrowseRequest, types: &BTreeMap<String, ColumnInfo>) -> Result<(String, Vec<String>)> {
    let mut conds = Vec::new();
    let mut params: Vec<String> = Vec::new();
    let mut any = Vec::new();
    let all = req.filters.iter().map(|f| (f, false)).chain(req.any.iter().map(|f| (f, true)));
    for (Filter { column, op, value }, or) in all {
        if column.is_empty() {
            continue;
        }
        let info = types.get(column).ok_or_else(|| Error::invalid(format!("Unknown column '{column}'")))?;
        let c = quote_ident(column);
        let cond = match op {
            FilterOp::Contains | FilterOp::StartsWith | FilterOp::EndsWith => {
                let pat = match op {
                    FilterOp::Contains => format!("%{}%", like_escape(value)),
                    FilterOp::StartsWith => format!("{}%", like_escape(value)),
                    _ => format!("%{}", like_escape(value)),
                };
                params.push(pat);
                format!("{c}::text ILIKE ${}", params.len())
            }
            FilterOp::IsNull => format!("{c} IS NULL"),
            FilterOp::IsNotNull => format!("{c} IS NOT NULL"),
            op => {
                params.push(value.clone());
                let sym = match op {
                    FilterOp::Equals => "=",
                    FilterOp::NotEquals => "<>",
                    FilterOp::Greater => ">",
                    FilterOp::GreaterEq => ">=",
                    FilterOp::Less => "<",
                    _ => "<=",
                };
                if needs_text_compare(&info.data_type) {
                    format!("{c}::text {sym} ${}::text", params.len())
                } else {
                    format!("{c} {sym} ${}::text::{}", params.len(), info.column_type)
                }
            }
        };
        if or {
            any.push(cond);
        } else {
            conds.push(cond);
        }
    }
    if !any.is_empty() {
        conds.push(format!("({})", any.join(" OR ")));
    }
    if !req.raw_where.trim().is_empty() {
        conds.push(format!("({})", req.raw_where.trim()));
    }
    Ok(if conds.is_empty() { (String::new(), params) } else { (format!(" WHERE {}", conds.join(" AND ")), params) })
}

fn cell_text(c: &Cell) -> Option<String> {
    match c {
        Cell::Null => None,
        Cell::Int(i) => Some(i.to_string()),
        Cell::UInt(u) => Some(u.to_string()),
        Cell::Double(d) => Some(d.to_string()),
        Cell::Text(t) => Some(t.clone()),
        Cell::Expr(e) => Some(e.text()),
        Cell::Bytes(b) => {
            let mut s = String::from("\\x");
            for x in b {
                s.push_str(&format!("{x:02x}"));
            }
            Some(s)
        }
    }
}

type Placeholder<'a> = dyn FnMut(&str, &Cell) -> Result<String> + 'a;

/// An expression as it is, anything else through `ph`.
fn value_sql(col: &str, v: &Cell, ph: &mut Placeholder<'_>) -> Result<String> {
    match v {
        Cell::Expr(e) => e.sql(Dialect::Postgres),
        v => ph(col, v),
    }
}

/// Build one statement. `ph` returns the SQL text for a value (a numbered
/// parameter when executing, a literal when previewing).
fn change_sql(db: &str, table: &str, change: &RowChange, whole_row: bool, ph: &mut Placeholder<'_>) -> Result<String> {
    let t = qualified(db, table);
    let where_of = |key: &[(String, Cell)], ph: &mut Placeholder<'_>| -> Result<String> {
        if key.is_empty() {
            return Err(Error::invalid("Cannot identify the row: no key values"));
        }
        let mut parts = Vec::new();
        for (c, v) in key {
            let (column, value) = (quote_ident(c), ph(c, v)?);
            parts.push(match whole_row {
                // Without a key, compare the text that was read, byte for byte:
                // a case-insensitive collation would also take other rows.
                true => format!("{column}::text COLLATE \"C\" IS NOT DISTINCT FROM ({value})::text"),
                false => format!("{column} IS NOT DISTINCT FROM {value}"),
            });
        }
        Ok(parts.join(" AND "))
    };
    Ok(match change {
        RowChange::Insert { values } => {
            if values.is_empty() {
                format!("INSERT INTO {t} DEFAULT VALUES")
            } else {
                let cols: Vec<String> = values.iter().map(|(c, _)| quote_ident(c)).collect();
                let mut vals = Vec::new();
                for (c, v) in values {
                    vals.push(value_sql(c, v, ph)?);
                }
                format!("INSERT INTO {t} ({}) VALUES ({})", cols.join(", "), vals.join(", "))
            }
        }
        RowChange::Update { key, set } => {
            if set.is_empty() {
                return Err(Error::invalid("Nothing to update"));
            }
            let mut assigns = Vec::new();
            for (c, v) in set {
                assigns.push(format!("{} = {}", quote_ident(c), value_sql(c, v, ph)?));
            }
            let w = where_of(key, ph)?;
            if whole_row {
                format!("UPDATE {t} SET {} WHERE (tableoid, ctid) = (SELECT tableoid, ctid FROM {t} WHERE {w} LIMIT 1)", assigns.join(", "))
            } else {
                format!("UPDATE {t} SET {} WHERE {w}", assigns.join(", "))
            }
        }
        RowChange::Delete { key } => {
            let w = where_of(key, ph)?;
            if whole_row {
                format!("DELETE FROM {t} WHERE (tableoid, ctid) = (SELECT tableoid, ctid FROM {t} WHERE {w} LIMIT 1)")
            } else {
                format!("DELETE FROM {t} WHERE {w}")
            }
        }
    })
}

fn literal_of(cell: &Cell, numeric: bool) -> String {
    match cell {
        Cell::Null => "NULL".into(),
        Cell::Int(i) => i.to_string(),
        Cell::UInt(u) => u.to_string(),
        Cell::Double(d) if d.is_finite() => d.to_string(),
        Cell::Double(_) => "NULL".into(),
        Cell::Text(t) => {
            if numeric && looks_numeric(t) {
                t.clone()
            } else {
                quote_literal(t)
            }
        }
        Cell::Bytes(_) => format!("{}::bytea", quote_literal(&cell_text(cell).unwrap_or_default())),
        Cell::Expr(e) => e.text(),
    }
}

pub(crate) fn preview_sql(db: &str, table: &str, changes: &[RowChange], whole_row: bool, numeric: &[String]) -> String {
    let mut out = String::new();
    for ch in changes {
        let sql = change_sql(db, table, ch, whole_row, &mut |col, cell| Ok(literal_of(cell, numeric.iter().any(|n| n == col))));
        if let Ok(sql) = sql {
            out.push_str(&sql);
            out.push_str(";\n");
        }
    }
    out
}

// ---------------------------------------------------------------------------
// DDL generation
// ---------------------------------------------------------------------------

fn pg_default(d: &DefaultValue) -> Result<Option<String>> {
    Ok(match d {
        DefaultValue::None => None,
        DefaultValue::Null => Some("NULL".into()),
        DefaultValue::Literal(v) => {
            if v.contains('\0') {
                return Err(Error::invalid("Default value cannot contain NUL characters"));
            }
            Some(if looks_numeric(v) { v.clone() } else { quote_literal(v) })
        }
        DefaultValue::Expression(e) => {
            check_expr(e, "Default expression")?;
            Some(e.trim().to_string())
        }
    })
}

fn is_int_type(t: &str) -> bool {
    let t = t.trim().to_ascii_lowercase();
    matches!(t.as_str(), "smallint" | "integer" | "int" | "int2" | "int4" | "int8" | "bigint")
}

/// Column definition after the name: type, collation, generation or
/// identity or default, nullability.
fn column_clause(c: &ColumnDef) -> Result<String> {
    check_ident(&c.name, "Column name")?;
    check_type(&c.data_type, &c.name)?;
    let mut s = c.data_type.trim().to_string();
    if !c.collation.is_empty() {
        check_ident(&c.collation, "Collation")?;
        s.push_str(&format!(" COLLATE {}", quote_ident(&c.collation)));
    }
    if !c.generated.trim().is_empty() {
        check_expr(&c.generated, "Generation expression")?;
        s.push_str(&format!(" GENERATED ALWAYS AS ({}) STORED", c.generated.trim()));
    } else if c.auto_increment {
        if !is_int_type(&c.data_type) {
            return Err(Error::invalid(format!("Column '{}': auto-increment needs an integer type", c.name)));
        }
        s.push_str(" GENERATED BY DEFAULT AS IDENTITY");
    } else if let Some(d) = pg_default(&c.default)? {
        s.push_str(&format!(" DEFAULT {d}"));
    }
    if !c.nullable {
        s.push_str(" NOT NULL");
    }
    Ok(s)
}

fn comment_stmt(target: &str, text: &str) -> String {
    if text.is_empty() {
        format!("COMMENT ON {target} IS NULL")
    } else {
        format!("COMMENT ON {target} IS {}", quote_literal(text))
    }
}

fn cols_sql(cols: &[String]) -> String {
    cols.iter().map(|c| quote_ident(c)).collect::<Vec<_>>().join(", ")
}

fn index_parts_sql(ix: &IndexDef, table: &TableDesign) -> Result<String> {
    if ix.parts.is_empty() {
        return Err(Error::invalid(format!("Index '{}' has no columns", ix.name)));
    }
    let mut v = Vec::new();
    for p in &ix.parts {
        if !table.columns.iter().any(|c| c.name == p.column) {
            return Err(Error::invalid(format!("Index '{}' uses unknown column or expression '{}'", ix.name, p.column)));
        }
        v.push(format!("{}{}", quote_ident(&p.column), if p.descending { " DESC" } else { "" }));
    }
    Ok(v.join(", "))
}

/// Statement(s) adding an index / key to `table_q` (a qualified name).
fn add_index_stmt(db: &str, table: &TableDesign, ix: &IndexDef) -> Result<String> {
    let tq = qualified(db, &table.name);
    let parts = index_parts_sql(ix, table)?;
    let simple_cols = !ix.parts.iter().any(|p| p.descending);
    match ix.kind {
        IndexKind::Primary => {
            let name = if ix.name.is_empty() || ix.name == "PRIMARY" {
                String::new()
            } else {
                check_ident(&ix.name, "Index name")?;
                format!("CONSTRAINT {} ", quote_ident(&ix.name))
            };
            let cols = cols_sql(&ix.parts.iter().map(|p| p.column.clone()).collect::<Vec<_>>());
            // Primary keys cannot have DESC parts; the cols list ignores it.
            Ok(format!("ALTER TABLE {tq} ADD {name}PRIMARY KEY ({cols})"))
        }
        IndexKind::Unique if simple_cols => {
            check_ident(&ix.name, "Index name")?;
            Ok(format!("ALTER TABLE {tq} ADD CONSTRAINT {} UNIQUE ({parts})", quote_ident(&ix.name)))
        }
        kind => {
            check_ident(&ix.name, "Index name")?;
            let (unique, using, parts) = match kind {
                IndexKind::Unique => ("UNIQUE ", String::new(), parts),
                IndexKind::Fulltext => (
                    "",
                    " USING gin".to_string(),
                    format!(
                        "(to_tsvector('simple', {}))",
                        ix.parts
                            .iter()
                            .map(|p| format!("COALESCE({}::text, '')", quote_ident(&p.column)))
                            .collect::<Vec<_>>()
                            .join(" || ' ' || ")
                    ),
                ),
                IndexKind::Spatial => ("", " USING gist".to_string(), parts),
                _ => ("", String::new(), parts),
            };
            let parts = if kind == IndexKind::Fulltext { parts } else { format!("({parts})") };
            Ok(format!("CREATE {unique}INDEX {} ON {tq}{using} {parts}", quote_ident(&ix.name)))
        }
    }
}

fn fk_clause(db: &str, f: &ForeignKeyDef) -> Result<String> {
    if f.columns.is_empty() || f.columns.len() != f.ref_columns.len() {
        return Err(Error::invalid(format!("Foreign key '{}' must have the same number of local and referenced columns", f.name)));
    }
    if f.ref_table.is_empty() {
        return Err(Error::invalid(format!("Foreign key '{}' needs a referenced table", f.name)));
    }
    let schema = if f.ref_schema.is_empty() { db } else { &f.ref_schema };
    let mut s = String::new();
    if !f.name.is_empty() {
        check_ident(&f.name, "Foreign key name")?;
        s.push_str(&format!("CONSTRAINT {} ", quote_ident(&f.name)));
    }
    s.push_str(&format!(
        "FOREIGN KEY ({}) REFERENCES {} ({})",
        cols_sql(&f.columns),
        qualified(schema, &f.ref_table),
        cols_sql(&f.ref_columns)
    ));
    let del = check_fk_action(&f.on_delete)?;
    if !del.is_empty() && del != "NO ACTION" {
        s.push_str(&format!(" ON DELETE {del}"));
    }
    let upd = check_fk_action(&f.on_update)?;
    if !upd.is_empty() && upd != "NO ACTION" {
        s.push_str(&format!(" ON UPDATE {upd}"));
    }
    Ok(s)
}

fn check_clause(c: &CheckDef) -> Result<String> {
    check_expr(&c.clause, "CHECK expression")?;
    let mut s = String::new();
    if !c.name.is_empty() {
        check_ident(&c.name, "Check name")?;
        s.push_str(&format!("CONSTRAINT {} ", quote_ident(&c.name)));
    }
    s.push_str(&format!("CHECK ({})", c.clause.trim()));
    Ok(s)
}

fn validate_design(t: &TableDesign) -> Result<()> {
    check_ident(&t.name, "Table name")?;
    if t.columns.is_empty() {
        return Err(Error::invalid("A table needs at least one column"));
    }
    let mut seen = std::collections::HashSet::new();
    for c in &t.columns {
        if !seen.insert(c.name.to_lowercase()) {
            return Err(Error::invalid(format!("Duplicate column name '{}'", c.name)));
        }
    }
    if t.indexes.iter().filter(|i| i.kind == IndexKind::Primary).count() > 1 {
        return Err(Error::invalid("A table can have only one primary key"));
    }
    Ok(())
}

fn create_table_stmts(db: &str, t: &TableDesign) -> Result<Vec<String>> {
    validate_design(t)?;
    let mut lines = Vec::new();
    for c in &t.columns {
        lines.push(format!("    {} {}", quote_ident(&c.name), column_clause(c)?));
    }
    let mut after = Vec::new();
    for ix in &t.indexes {
        let simple = !ix.parts.iter().any(|p| p.descending);
        let parts = index_parts_sql(ix, t)?;
        match ix.kind {
            IndexKind::Primary => {
                let cols = cols_sql(&ix.parts.iter().map(|p| p.column.clone()).collect::<Vec<_>>());
                if ix.name.is_empty() || ix.name == "PRIMARY" {
                    lines.push(format!("    PRIMARY KEY ({cols})"));
                } else {
                    check_ident(&ix.name, "Index name")?;
                    lines.push(format!("    CONSTRAINT {} PRIMARY KEY ({cols})", quote_ident(&ix.name)));
                }
            }
            IndexKind::Unique if simple => {
                check_ident(&ix.name, "Index name")?;
                lines.push(format!("    CONSTRAINT {} UNIQUE ({parts})", quote_ident(&ix.name)));
            }
            _ => after.push(add_index_stmt(db, t, ix)?),
        }
        if !ix.comment.is_empty() && ix.kind != IndexKind::Primary {
            after.push(comment_stmt(&format!("INDEX {}", qualified(db, &ix.name)), &ix.comment));
        }
    }
    for f in &t.foreign_keys {
        lines.push(format!("    {}", fk_clause(db, f)?));
    }
    for c in &t.checks {
        lines.push(format!("    {}", check_clause(c)?));
    }
    let mut out = vec![format!("CREATE TABLE {} (\n{}\n)", qualified(db, &t.name), lines.join(",\n"))];
    out.extend(after);
    if !t.comment.is_empty() {
        out.push(comment_stmt(&format!("TABLE {}", qualified(db, &t.name)), &t.comment));
    }
    for c in t.columns.iter().filter(|c| !c.comment.is_empty()) {
        out.push(comment_stmt(&format!("COLUMN {}.{}", qualified(db, &t.name), quote_ident(&c.name)), &c.comment));
    }
    Ok(out)
}

fn drop_index_stmts(db: &str, table: &str, ix: &IndexDef) -> Vec<String> {
    let tq = qualified(db, table);
    if ix.kind == IndexKind::Primary {
        if ix.name.is_empty() || ix.name == "PRIMARY" {
            // Name unknown: PostgreSQL's default is <table>_pkey.
            return vec![format!("ALTER TABLE {tq} DROP CONSTRAINT {}", quote_ident(&format!("{table}_pkey")))];
        }
        return vec![format!("ALTER TABLE {tq} DROP CONSTRAINT {}", quote_ident(&ix.name))];
    }
    // A unique key may be a constraint or a plain index; try both.
    let mut v = Vec::new();
    if ix.kind == IndexKind::Unique {
        v.push(format!("ALTER TABLE {tq} DROP CONSTRAINT IF EXISTS {}", quote_ident(&ix.name)));
    }
    v.push(format!("DROP INDEX IF EXISTS {}", qualified(db, &ix.name)));
    v
}

fn fk_same(a: &ForeignKeyDef, b: &ForeignKeyDef) -> bool {
    let act = |x: &str| match x.to_ascii_uppercase().as_str() {
        "" | "NO ACTION" => "NO ACTION".to_string(),
        o => o.to_string(),
    };
    a.name == b.name
        && a.columns == b.columns
        && a.ref_schema == b.ref_schema
        && a.ref_table == b.ref_table
        && a.ref_columns == b.ref_columns
        && act(&a.on_delete) == act(&b.on_delete)
        && act(&a.on_update) == act(&b.on_update)
}

fn index_same(a: &IndexDef, b: &IndexDef) -> bool {
    a.kind == b.kind && a.parts == b.parts && a.comment == b.comment && (a.kind == IndexKind::Primary || a.name == b.name)
}

fn norm_type(t: &str) -> String {
    let t = t.trim().to_ascii_lowercase();
    match t.as_str() {
        "int" | "int4" => "integer".into(),
        "int2" => "smallint".into(),
        "int8" => "bigint".into(),
        "bool" => "boolean".into(),
        "varchar" => "character varying".into(),
        "timestamptz" => "timestamp with time zone".into(),
        _ => t,
    }
}

pub(crate) fn design_sql_impl(db: &str, old: Option<&TableDesign>, new: &TableDesign, major: u16) -> Result<Vec<String>> {
    let Some(old) = old else {
        return create_table_stmts(db, new);
    };
    validate_design(new)?;
    let mut stmts: Vec<String> = Vec::new();
    let mut table = old.name.clone();
    let tq = |t: &str| qualified(db, t);

    // 1. Drop foreign keys, checks and indexes that are removed or changed.
    let mut add_fk = Vec::new();
    for ofk in &old.foreign_keys {
        let kept = new.foreign_keys.iter().find(|n| n.original_name.as_deref() == Some(ofk.name.as_str()));
        match kept {
            Some(n) if fk_same(n, ofk) => {}
            Some(n) => {
                stmts.push(format!("ALTER TABLE {} DROP CONSTRAINT {}", tq(&table), quote_ident(&ofk.name)));
                add_fk.push(n);
            }
            None => stmts.push(format!("ALTER TABLE {} DROP CONSTRAINT {}", tq(&table), quote_ident(&ofk.name))),
        }
    }
    for nfk in
        new.foreign_keys.iter().filter(|n| n.original_name.as_ref().map(|o| !old.foreign_keys.iter().any(|f| &f.name == o)).unwrap_or(true))
    {
        add_fk.push(nfk);
    }
    let mut add_ck = Vec::new();
    for ock in &old.checks {
        let kept = new.checks.iter().find(|n| n.original_name.as_deref() == Some(ock.name.as_str()));
        match kept {
            Some(n) if n.name == ock.name && n.clause.trim() == ock.clause.trim() => {}
            Some(n) => {
                stmts.push(format!("ALTER TABLE {} DROP CONSTRAINT {}", tq(&table), quote_ident(&ock.name)));
                add_ck.push(n);
            }
            None => stmts.push(format!("ALTER TABLE {} DROP CONSTRAINT {}", tq(&table), quote_ident(&ock.name))),
        }
    }
    for nck in new.checks.iter().filter(|n| n.original_name.is_none()) {
        add_ck.push(nck);
    }
    let mut add_ix = Vec::new();
    for oix in &old.indexes {
        let kept = new.indexes.iter().find(|n| n.original_name.as_deref() == Some(oix.name.as_str()));
        match kept {
            Some(n) if index_same(n, oix) => {}
            Some(n) => {
                stmts.extend(drop_index_stmts(db, &table, oix));
                add_ix.push(n);
            }
            None => stmts.extend(drop_index_stmts(db, &table, oix)),
        }
    }
    for nix in new.indexes.iter().filter(|n| n.original_name.as_ref().map(|o| !old.indexes.iter().any(|i| &i.name == o)).unwrap_or(true)) {
        add_ix.push(nix);
    }

    // 2. Rename the table.
    if new.name != old.name {
        check_ident(&new.name, "Table name")?;
        stmts.push(format!("ALTER TABLE {} RENAME TO {}", tq(&table), quote_ident(&new.name)));
        table = new.name.clone();
    }

    // 3. Columns: drop, rename, add, alter.
    let new_by_orig = |name: &str| new.columns.iter().find(|n| n.original_name.as_deref() == Some(name));
    for oc in &old.columns {
        if new_by_orig(&oc.name).is_none() {
            stmts.push(format!("ALTER TABLE {} DROP COLUMN {}", tq(&table), quote_ident(&oc.name)));
        }
    }
    let mut comment_stmts = Vec::new();
    for nc in &new.columns {
        let old_col = nc.original_name.as_deref().and_then(|o| old.columns.iter().find(|c| c.name == o));
        let cq = |name: &str| format!("ALTER TABLE {} ALTER COLUMN {}", tq(&table), quote_ident(name));
        let Some(oc) = old_col else {
            stmts.push(format!("ALTER TABLE {} ADD COLUMN {} {}", tq(&table), quote_ident(&nc.name), column_clause(nc)?));
            if !nc.comment.is_empty() {
                comment_stmts.push(comment_stmt(&format!("COLUMN {}.{}", tq(&table), quote_ident(&nc.name)), &nc.comment));
            }
            continue;
        };
        if nc.name != oc.name {
            check_ident(&nc.name, "Column name")?;
            stmts.push(format!("ALTER TABLE {} RENAME COLUMN {} TO {}", tq(&table), quote_ident(&oc.name), quote_ident(&nc.name)));
        }
        let name = &nc.name;
        check_type(&nc.data_type, name)?;
        let type_changed =
            norm_type(&nc.data_type) != norm_type(&oc.data_type) || (nc.collation != oc.collation && !nc.collation.is_empty());
        let gen_changed = nc.generated.trim() != oc.generated.trim();
        if gen_changed {
            if nc.generated.trim().is_empty() {
                stmts.push(format!("{} DROP EXPRESSION", cq(name)));
            } else if oc.generated.trim().is_empty() || major < 17 {
                // Re-create the column: its values are recomputed.
                stmts.push(format!("ALTER TABLE {} DROP COLUMN {}", tq(&table), quote_ident(name)));
                stmts.push(format!("ALTER TABLE {} ADD COLUMN {} {}", tq(&table), quote_ident(name), column_clause(nc)?));
                continue;
            } else {
                check_expr(&nc.generated, "Generation expression")?;
                stmts.push(format!("{} SET EXPRESSION AS ({})", cq(name), nc.generated.trim()));
            }
        }
        let default_changed = nc.default != oc.default;
        if type_changed && nc.generated.trim().is_empty() {
            if oc.default != DefaultValue::None {
                stmts.push(format!("{} DROP DEFAULT", cq(name)));
            }
            let mut s = format!("{} TYPE {}", cq(name), nc.data_type.trim());
            if !nc.collation.is_empty() {
                check_ident(&nc.collation, "Collation")?;
                s.push_str(&format!(" COLLATE {}", quote_ident(&nc.collation)));
            }
            s.push_str(&format!(" USING {}::{}", quote_ident(name), nc.data_type.trim()));
            stmts.push(s);
        }
        if nc.generated.trim().is_empty() && !nc.auto_increment {
            if let Some(d) = pg_default(&nc.default)? {
                if default_changed || (type_changed && oc.default != DefaultValue::None) {
                    stmts.push(format!("{} SET DEFAULT {d}", cq(name)));
                }
            } else if default_changed && !type_changed && !oc.auto_increment {
                stmts.push(format!("{} DROP DEFAULT", cq(name)));
            }
        }
        if nc.nullable != oc.nullable {
            stmts.push(format!("{} {} NOT NULL", cq(name), if nc.nullable { "DROP" } else { "SET" }));
        }
        if nc.auto_increment != oc.auto_increment && nc.generated.trim().is_empty() {
            if nc.auto_increment {
                if !is_int_type(&nc.data_type) {
                    return Err(Error::invalid(format!("Column '{name}': auto-increment needs an integer type")));
                }
                stmts.push(format!("{} DROP DEFAULT", cq(name)));
                stmts.push(format!("{} SET NOT NULL", cq(name)));
                stmts.push(format!("{} ADD GENERATED BY DEFAULT AS IDENTITY", cq(name)));
            } else {
                // Identity or serial: drop whichever applies.
                stmts.push(format!("{} DROP IDENTITY IF EXISTS", cq(name)));
                stmts.push(format!("{} DROP DEFAULT", cq(name)));
            }
        }
        if nc.comment != oc.comment {
            comment_stmts.push(comment_stmt(&format!("COLUMN {}.{}", tq(&table), quote_ident(name)), &nc.comment));
        }
    }

    // 4. Add indexes, checks, foreign keys.
    for ix in add_ix {
        stmts.push(add_index_stmt(db, new, ix)?);
        if !ix.comment.is_empty() && ix.kind != IndexKind::Primary {
            comment_stmts.push(comment_stmt(&format!("INDEX {}", qualified(db, &ix.name)), &ix.comment));
        }
    }
    for ck in add_ck {
        stmts.push(format!("ALTER TABLE {} ADD {}", tq(&table), check_clause(ck)?));
    }
    for fk in add_fk {
        stmts.push(format!("ALTER TABLE {} ADD {}", tq(&table), fk_clause(db, fk)?));
    }

    // 5. Comments.
    if new.comment != old.comment {
        comment_stmts.push(comment_stmt(&format!("TABLE {}", tq(&table)), &new.comment));
    }
    stmts.extend(comment_stmts);
    Ok(stmts)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn sqls(script: &str) -> Vec<String> {
        split_pg(script).into_iter().map(|s| s.sql).collect()
    }

    #[test]
    fn splits_simple_and_comments() {
        assert_eq!(sqls("select 1; select 2;"), vec!["select 1", "select 2"]);
        assert_eq!(sqls("-- only a comment\n/* x */ ;"), Vec::<String>::new());
        assert_eq!(sqls("select 1 -- trailing ; comment\n; select 2"), vec!["select 1 -- trailing ; comment", "select 2"]);
        assert_eq!(sqls("select /* a ; /* nested ; */ b */ 1; select 2"), vec!["select /* a ; /* nested ; */ b */ 1", "select 2"]);
    }

    #[test]
    fn splits_strings_and_idents() {
        assert_eq!(sqls("select 'a;b'; select 2"), vec!["select 'a;b'", "select 2"]);
        assert_eq!(sqls("select 'it''s;'; select 2"), vec!["select 'it''s;'", "select 2"]);
        assert_eq!(sqls("select E'a\\';b'; select 2"), vec!["select E'a\\';b'", "select 2"]);
        assert_eq!(sqls("select 'a\\'; select 2"), vec!["select 'a\\'", "select 2"]);
        assert_eq!(sqls("select \"a;b\" from t; select 2"), vec!["select \"a;b\" from t", "select 2"]);
    }

    #[test]
    fn splits_dollar_quotes() {
        let f = "create function f() returns int language plpgsql as $$ begin return 1; end; $$;\nselect f();";
        let v = sqls(f);
        assert_eq!(v.len(), 2);
        assert!(v[0].ends_with("$$"));
        let g = "do $body$ begin perform 1; end $body$; select $1, 2";
        assert_eq!(sqls(g).len(), 2);
        assert_eq!(sqls("select $a$x;y$a$; select 2").len(), 2);
        // $1 is a parameter, not a dollar quote.
        assert_eq!(sqls("select $1; select 2"), vec!["select $1", "select 2"]);
    }

    #[test]
    fn splits_begin_atomic() {
        let f = "create function f() returns int language sql begin atomic select 1; select 2; end; select 3";
        let v = sqls(f);
        assert_eq!(v.len(), 2);
        assert!(v[0].ends_with("end"));
    }

    #[test]
    fn statement_positions() {
        let v = split_pg("select 1;\n\n  select 2");
        assert_eq!(v[1].line, 3);
        assert_eq!(v[1].start, 13);
        assert_eq!(&"select 1;\n\n  select 2"[v[1].start..v[1].end], "select 2");
    }

    #[test]
    fn quoting() {
        assert_eq!(quote_ident("a\"b"), "\"a\"\"b\"");
        assert_eq!(qualified("public", "Users"), "\"public\".\"Users\"");
        assert_eq!(quote_literal("it's"), "'it''s'");
        assert_eq!(quote_literal("a\\b"), "E'a\\\\b'");
    }

    #[test]
    fn versions() {
        assert_eq!(parse_pg_version("17.2 (Debian 17.2-1.pgdg120+1)"), (17, 2, 0));
        assert_eq!(parse_pg_version("9.6.24"), (9, 6, 24));
        assert_eq!(parse_pg_version("18beta1"), (18, 0, 0));
    }

    fn cell(t: &str) -> Cell {
        Cell::Text(t.into())
    }

    #[test]
    fn change_statements() {
        let types: BTreeMap<String, String> =
            [("id", "integer"), ("name", "character varying(10)")].into_iter().map(|(a, b)| (a.to_string(), b.to_string())).collect();
        let mut n = 0;
        let mut ph = |c: &str, _: &Cell| -> Result<String> {
            n += 1;
            Ok(format!("${n}::text::{}", types[c]))
        };
        let sql = change_sql(
            "s",
            "t",
            &RowChange::Update { key: vec![("id".into(), Cell::Int(5))], set: vec![("name".into(), cell("x"))] },
            false,
            &mut ph,
        )
        .unwrap();
        assert_eq!(
            sql,
            "UPDATE \"s\".\"t\" SET \"name\" = $1::text::character varying(10) WHERE \"id\" IS NOT DISTINCT FROM $2::text::integer"
        );
        let mut n2 = 0;
        let mut ph2 = |_: &str, _: &Cell| -> Result<String> {
            n2 += 1;
            Ok(format!("${n2}"))
        };
        let sql = change_sql("s", "t", &RowChange::Delete { key: vec![("a".into(), Cell::Null)] }, true, &mut ph2).unwrap();
        let want = "DELETE FROM \"s\".\"t\" WHERE (tableoid, ctid) = (SELECT tableoid, ctid FROM \"s\".\"t\" \
                    WHERE \"a\"::text COLLATE \"C\" IS NOT DISTINCT FROM ($1)::text LIMIT 1)";
        assert_eq!(sql, want);
        assert!(change_sql("s", "t", &RowChange::Delete { key: vec![] }, false, &mut ph2).is_err());
        let sql = change_sql("s", "t", &RowChange::Insert { values: vec![] }, false, &mut ph2).unwrap();
        assert_eq!(sql, "INSERT INTO \"s\".\"t\" DEFAULT VALUES");
    }

    #[test]
    fn preview() {
        let s = preview_sql(
            "s",
            "t",
            &[RowChange::Update {
                key: vec![("id".into(), cell("5"))],
                set: vec![("name".into(), cell("O'Brien")), ("n".into(), Cell::Null)],
            }],
            false,
            &["id".to_string()],
        );
        assert_eq!(s, "UPDATE \"s\".\"t\" SET \"name\" = 'O''Brien', \"n\" = NULL WHERE \"id\" IS NOT DISTINCT FROM 5;\n");
    }

    #[test]
    fn browse_where() {
        let types: BTreeMap<String, ColumnInfo> =
            [("name", "character varying(10)", "character varying"), ("age", "integer", "integer"), ("doc", "json", "json")]
                .into_iter()
                .map(|(n, t, d)| {
                    (n.to_string(), ColumnInfo { name: n.into(), column_type: t.into(), data_type: d.into(), ..Default::default() })
                })
                .collect();
        let req = BrowseRequest {
            db: "s".into(),
            table: "t".into(),
            filters: vec![
                Filter { column: "name".into(), op: FilterOp::Contains, value: "50%_".into() },
                Filter { column: "age".into(), op: FilterOp::GreaterEq, value: "18".into() },
                Filter { column: "doc".into(), op: FilterOp::Equals, value: "{}".into() },
                Filter { column: "age".into(), op: FilterOp::IsNull, value: String::new() },
            ],
            raw_where: "age < 100".into(),
            ..Default::default()
        };
        let (sql, p) = where_clause(&req, &types).unwrap();
        assert_eq!(
            sql,
            " WHERE \"name\"::text ILIKE $1 AND \"age\" >= $2::text::integer AND \"doc\"::text = $3::text AND \"age\" IS NULL AND (age < 100)"
        );
        assert_eq!(p, vec!["%50\\%\\_%", "18", "{}"]);
        let bad = BrowseRequest { filters: vec![Filter { column: "nope".into(), op: FilterOp::Equals, value: "1".into() }], ..req };
        assert!(where_clause(&bad, &types).is_err());
    }

    fn col(name: &str, ty: &str) -> ColumnDef {
        ColumnDef { name: name.into(), data_type: ty.into(), nullable: true, ..Default::default() }
    }

    fn sample() -> TableDesign {
        let mut id = col("id", "integer");
        id.nullable = false;
        id.auto_increment = true;
        let mut email = col("email", "character varying(100)");
        email.nullable = false;
        email.default = DefaultValue::Literal("a@b".into());
        email.comment = "Mail".into();
        TableDesign {
            name: "people".into(),
            comment: "People".into(),
            columns: vec![id, email, col("team_id", "integer")],
            indexes: vec![
                IndexDef {
                    name: "people_pkey".into(),
                    kind: IndexKind::Primary,
                    parts: vec![IndexPart { column: "id".into(), ..Default::default() }],
                    ..Default::default()
                },
                IndexDef {
                    name: "people_email_key".into(),
                    kind: IndexKind::Unique,
                    parts: vec![IndexPart { column: "email".into(), ..Default::default() }],
                    ..Default::default()
                },
            ],
            foreign_keys: vec![ForeignKeyDef {
                name: "people_team_fk".into(),
                columns: vec!["team_id".into()],
                ref_table: "teams".into(),
                ref_columns: vec!["id".into()],
                on_delete: "SET NULL".into(),
                ..Default::default()
            }],
            checks: vec![CheckDef { name: "id_pos".into(), clause: "id > 0".into(), original_name: None }],
            ..Default::default()
        }
    }

    #[test]
    fn create_table() {
        let v = design_sql_impl("app", None, &sample(), 17).unwrap();
        assert_eq!(v[0], "CREATE TABLE \"app\".\"people\" (\n    \"id\" integer GENERATED BY DEFAULT AS IDENTITY NOT NULL,\n    \"email\" character varying(100) DEFAULT 'a@b' NOT NULL,\n    \"team_id\" integer,\n    CONSTRAINT \"people_pkey\" PRIMARY KEY (\"id\"),\n    CONSTRAINT \"people_email_key\" UNIQUE (\"email\"),\n    CONSTRAINT \"people_team_fk\" FOREIGN KEY (\"team_id\") REFERENCES \"app\".\"teams\" (\"id\") ON DELETE SET NULL,\n    CONSTRAINT \"id_pos\" CHECK (id > 0)\n)");
        assert!(v.contains(&"COMMENT ON TABLE \"app\".\"people\" IS 'People'".to_string()));
        assert!(v.contains(&"COMMENT ON COLUMN \"app\".\"people\".\"email\" IS 'Mail'".to_string()));
    }

    #[test]
    fn alter_table() {
        let old = {
            let mut o = sample();
            for c in &mut o.columns {
                c.original_name = Some(c.name.clone());
            }
            for i in &mut o.indexes {
                i.original_name = Some(i.name.clone());
            }
            for f in &mut o.foreign_keys {
                f.original_name = Some(f.name.clone());
            }
            o.checks[0].original_name = Some("id_pos".into());
            o.original_name = Some("people".into());
            o
        };
        assert!(design_sql_impl("app", Some(&old), &old, 17).unwrap().is_empty());
        let mut new = old.clone();
        new.columns[1].name = "mail".into();
        new.columns[1].data_type = "text".into();
        new.columns[1].default = DefaultValue::None;
        new.columns[1].nullable = true;
        new.columns[1].comment = String::new();
        new.columns.push(col("note", "text"));
        new.columns.remove(2);
        new.indexes.remove(1);
        new.indexes.push(IndexDef {
            name: "people_mail_idx".into(),
            kind: IndexKind::Index,
            parts: vec![IndexPart { column: "mail".into(), descending: true, length: None }],
            ..Default::default()
        });
        new.foreign_keys.clear();
        new.name = "persons".into();
        let v = design_sql_impl("app", Some(&old), &new, 17).unwrap();
        let joined = v.join("\n");
        for expect in [
            "ALTER TABLE \"app\".\"people\" DROP CONSTRAINT \"people_team_fk\"",
            "ALTER TABLE \"app\".\"people\" DROP CONSTRAINT IF EXISTS \"people_email_key\"",
            "DROP INDEX IF EXISTS \"app\".\"people_email_key\"",
            "ALTER TABLE \"app\".\"people\" RENAME TO \"persons\"",
            "ALTER TABLE \"app\".\"persons\" DROP COLUMN \"team_id\"",
            "ALTER TABLE \"app\".\"persons\" RENAME COLUMN \"email\" TO \"mail\"",
            "ALTER TABLE \"app\".\"persons\" ALTER COLUMN \"mail\" DROP DEFAULT",
            "ALTER TABLE \"app\".\"persons\" ALTER COLUMN \"mail\" TYPE text USING \"mail\"::text",
            "ALTER TABLE \"app\".\"persons\" ALTER COLUMN \"mail\" DROP NOT NULL",
            "ALTER TABLE \"app\".\"persons\" ADD COLUMN \"note\" text",
            "CREATE INDEX \"people_mail_idx\" ON \"app\".\"persons\" (\"mail\" DESC)",
            "COMMENT ON COLUMN \"app\".\"persons\".\"mail\" IS NULL",
        ] {
            assert!(joined.contains(expect), "missing: {expect}\n{joined}");
        }
        // Drop of FK precedes the rename; the rename precedes column work.
        let pos = |s: &str| v.iter().position(|x| x == s).unwrap();
        assert!(
            pos("ALTER TABLE \"app\".\"people\" DROP CONSTRAINT \"people_team_fk\"")
                < pos("ALTER TABLE \"app\".\"people\" RENAME TO \"persons\"")
        );
    }

    #[test]
    fn design_validation() {
        let mut t = sample();
        t.columns[0].data_type = "int); DROP TABLE x; --".into();
        assert!(design_sql_impl("app", None, &t, 17).is_err());
        let mut t = sample();
        t.checks[0].clause = "id > 0; drop table x".into();
        assert!(design_sql_impl("app", None, &t, 17).is_err());
        let mut t = sample();
        t.columns[1].default = DefaultValue::Expression("1; select 2".into());
        assert!(design_sql_impl("app", None, &t, 17).is_err());
        let mut t = sample();
        t.name = String::new();
        assert!(design_sql_impl("app", None, &t, 17).is_err());
        let mut t = sample();
        t.columns[1].auto_increment = true;
        assert!(design_sql_impl("app", None, &t, 17).is_err());
    }

    #[test]
    fn default_parsing() {
        let c = |d: &str| ColumnInfo { default: Some(d.into()), ..Default::default() };
        assert_eq!(parse_pg_default(&c("0")), DefaultValue::Literal("0".into()));
        assert_eq!(parse_pg_default(&c("'a''b'::character varying")), DefaultValue::Literal("a'b".into()));
        assert_eq!(parse_pg_default(&c("now()")), DefaultValue::Expression("now()".into()));
        assert_eq!(parse_pg_default(&c("NULL::integer")), DefaultValue::Null);
        assert_eq!(parse_pg_default(&c("'x'::text || 'y'")), DefaultValue::Expression("'x'::text || 'y'".into()));
        assert_eq!(parse_pg_default(&ColumnInfo::default()), DefaultValue::None);
    }

    #[test]
    fn trigger_events() {
        assert_eq!(trigger_kind(1 | 2 | 4 | 16), ("BEFORE".into(), "INSERT OR UPDATE".into()));
        assert_eq!(trigger_kind(1 | 4), ("AFTER".into(), "INSERT".into()));
        assert_eq!(trigger_kind(1 | 64 | 8), ("INSTEAD OF".into(), "DELETE".into()));
    }
}
