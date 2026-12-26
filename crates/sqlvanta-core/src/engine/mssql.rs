//! Microsoft SQL Server driver (`tiberius`).
//!
//! Contract: see `engine/mod.rs`. Every public method keeps the signature the
//! dispatcher expects and returns the shared types of [`crate::db`].
//!
//! # Semantics
//!
//! * "database" is a SQL Server database. Metadata of any database can be read
//!   from any connection because catalog queries use three-part names
//!   (`[db].sys.tables`); only `USE` changes the connection's own context.
//! * Table (and view / routine / trigger) names are returned as `schema.name`
//!   when the schema is not `dbo` and as the plain name otherwise, so
//!   [`Dialect::SqlServer`]`.qualified(db, name)` works on every returned name.
//! * Parameters use the `@P1..@Pn` syntax of `sp_executesql`; values are never
//!   formatted into SQL except by [`preview_sql`], which is for display only.
//!
//! # Limitations (reported as errors or documented behaviour)
//!
//! * **Cancellation.** SQL Server (and TDS through `tiberius`) has no way to
//!   cancel just the running statement from another connection: [`MsSession::cancel`]
//!   and [`MsConn::kill`] run `KILL <spid>`, which terminates the whole session.
//!   The UI should reconnect the tab afterwards. `KILL` needs the
//!   `ALTER ANY CONNECTION` permission (or `sysadmin`).
//! * **Statement timeout.** There is no server-side statement timeout.
//!   `dedicated(timeout_secs)` enforces it client side: on expiry the session
//!   is killed and the connection reports `ConnectionLost`.
//! * **Rows affected** of a batch without a result set come from a follow-up
//!   `SELECT @@ROWCOUNT` (only for INSERT/UPDATE/DELETE/MERGE/SELECT INTO/EXEC).
//! * **Designer.** Column order cannot be changed (new columns are appended);
//!   `IDENTITY` cannot be added to or removed from an existing column; included
//!   index columns, filtered indexes, column-store, XML, spatial and full-text
//!   indexes, column comments and collation changes of the table are not
//!   handled by the designer.
//! * **JSON explain** is not available (`explain_json` returns `Unsupported`).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::TryStreamExt;
use tiberius::error::Error as TdsError;
use tiberius::{AuthMethod, Client, ColumnData, ColumnType, Config, EncryptionLevel, FromSql, Query, QueryItem, QueryStream};
use tokio::net::TcpStream;
use tokio_util::compat::{Compat, TokioAsyncWriteCompatExt};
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
use crate::sql::classify::{is_batch_read_only, leading_keywords};
use crate::sql::ident::{validate_data_type, validate_ident};
use crate::sql::split_statements;
use crate::sql::text::tsql_outer;
use crate::{Error, Result};

pub(crate) type MsClient = Client<Compat<TcpStream>>;

fn unsupported(what: &str) -> Error {
    super::unsupported(EngineKind::SqlServer, what)
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

fn code_u16(c: u32) -> u16 {
    u16::try_from(c).unwrap_or(u16::MAX)
}

pub(crate) fn map_err(e: TdsError) -> Error {
    match e {
        TdsError::Server(t) => Error::Server { code: code_u16(t.code()), state: t.state().to_string(), message: t.message().to_string() },
        TdsError::Io { message, .. } => Error::ConnectionLost(message),
        TdsError::Tls(m) => Error::Driver(format!("TLS error: {m}")),
        other => Error::Driver(other.to_string()),
    }
}

// ---------------------------------------------------------------------------
// Connecting
// ---------------------------------------------------------------------------

/// Everything needed to open (or kill) a connection. The password never
/// leaves this struct and is zeroized on drop.
struct Link {
    profile: ConnectionProfile,
    password: Zeroizing<String>,
}

enum OpenErr {
    Auth(Error),
    Tcp(String),
    Timeout,
    Tds(TdsError),
}

fn connect_timeout(profile: &ConnectionProfile) -> Duration {
    Duration::from_secs(profile.connect_timeout_secs.clamp(1, 300))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Enc {
    Off,
    TrustAll,
    Verify,
}

fn encryption_for(mode: SslMode) -> Enc {
    match mode {
        SslMode::Disabled => Enc::Off,
        SslMode::Preferred | SslMode::Required => Enc::TrustAll,
        SslMode::VerifyCa | SslMode::VerifyIdentity => Enc::Verify,
    }
}

/// How to log in. `secret` is the password, or the token of this connection.
fn auth_method(p: &ConnectionProfile, secret: &str) -> AuthMethod {
    match p.auth {
        a if a.is_token() => AuthMethod::aad_token(secret),
        #[cfg(windows)]
        crate::auth::AuthKind::Windows => AuthMethod::Integrated,
        #[cfg(windows)]
        crate::auth::AuthKind::Ntlm => AuthMethod::windows(&p.username, secret),
        _ => AuthMethod::sql_server(p.username.clone(), secret),
    }
}

fn build_config(link: &Link, secret: &str, enc: Enc) -> Config {
    let p = &link.profile;
    let mut cfg = Config::new();
    // The name the certificate must carry: the real server, also through a
    // tunnel. The TCP connection is made separately, see `address`.
    cfg.host(p.endpoint().0);
    cfg.port(p.port);
    let db = p.first_database();
    if !db.is_empty() {
        cfg.database(db);
    }
    cfg.authentication(auth_method(p, secret));
    cfg.application_name("SQLvanta");
    // `connect_timeout` and the statement timeout of the settings apply. The
    // driver's own limit would end every query that is silent for 30 seconds.
    cfg.handshake_timeout(None);
    cfg.command_timeout(None);
    match enc {
        Enc::Off => cfg.encryption(EncryptionLevel::NotSupported),
        Enc::TrustAll => {
            cfg.encryption(EncryptionLevel::Required);
            cfg.trust_cert();
        }
        Enc::Verify => {
            cfg.encryption(EncryptionLevel::Required);
            let ca = p.ssl_ca_path.trim();
            if !ca.is_empty() {
                cfg.trust_cert_ca(ca);
            }
        }
    }
    cfg
}

/// Where to open the TCP connection.
fn address(p: &ConnectionProfile) -> (String, u16) {
    let host = match p.host.trim() {
        "." => "localhost",
        h => h,
    };
    (host.to_string(), p.port)
}

async fn connect_once(link: &Link, enc: Enc) -> std::result::Result<MsClient, OpenErr> {
    let secret = crate::auth::secret(&link.profile, &link.password).await.map_err(OpenErr::Auth)?;
    let cfg = build_config(link, &secret, enc);
    let addr = address(&link.profile);
    let work = async {
        let tcp = TcpStream::connect((addr.0.as_str(), addr.1)).await.map_err(|e| OpenErr::Tcp(e.to_string()))?;
        let _ = tcp.set_nodelay(true);
        Client::connect(cfg, tcp.compat_write()).await.map_err(OpenErr::Tds)
    };
    match tokio::time::timeout(connect_timeout(&link.profile), work).await {
        Err(_) => Err(OpenErr::Timeout),
        Ok(r) => r,
    }
}

fn open_err(link: &Link, e: OpenErr) -> Error {
    let target = format!("{}:{}", link.profile.host, link.profile.port);
    match e {
        OpenErr::Auth(e) => e,
        OpenErr::Timeout => Error::Timeout(target),
        OpenErr::Tcp(reason) => Error::Connect { target, reason },
        OpenErr::Tds(TdsError::Server(t)) => map_err(TdsError::Server(t)),
        OpenErr::Tds(other) => Error::Connect { target, reason: other.to_string() },
    }
}

/// Open a connection. For [`SslMode::Preferred`] a TLS/protocol failure falls
/// back to an unencrypted login (like the MySQL driver). Returns whether the
/// connection is encrypted.
async fn open(link: &Link) -> Result<(MsClient, bool)> {
    let enc = encryption_for(link.profile.ssl_mode);
    let first = connect_once(link, enc).await;
    let (mut client, tls) = match first {
        Ok(c) => (c, enc != Enc::Off),
        Err(OpenErr::Tds(TdsError::Tls(_) | TdsError::Protocol(_)))
            if link.profile.ssl_mode == SslMode::Preferred && !crate::auth::tls_required(&link.profile) =>
        {
            tracing::info!("server {} did not accept TLS, falling back to an unencrypted login", link.profile.display_target());
            match connect_once(link, Enc::Off).await {
                Ok(c) => (c, false),
                Err(e) => return Err(open_err(link, e)),
            }
        }
        Err(e) => return Err(open_err(link, e)),
    };
    for stmt in split_statements(&link.profile.init_sql) {
        run_simple(&mut client, &stmt.sql).await?;
    }
    Ok((client, tls))
}

async fn run_simple(client: &mut MsClient, sql: &str) -> Result<()> {
    let stream = client.simple_query(sql).await.map_err(map_err)?;
    stream.into_results().await.map_err(map_err)?;
    Ok(())
}

async fn kill_spid(link: &Link, spid: u64) -> Result<()> {
    let spid = i32::try_from(spid).map_err(|_| Error::invalid("Invalid session id"))?;
    let (mut c, _) = open(link).await?;
    run_simple(&mut c, &format!("KILL {spid}")).await?;
    let _ = c.close().await;
    Ok(())
}

async fn fetch_client(client: &mut MsClient, sql: &str) -> Result<Vec<Vec<Cell>>> {
    let stream = client.simple_query(sql).await.map_err(map_err)?;
    let rows = stream.into_first_result().await.map_err(map_err)?;
    Ok(rows.into_iter().map(row_cells).collect())
}

async fn read_server_info(client: &mut MsClient, tls: bool) -> Result<(ServerInfo, u64)> {
    let rows = fetch_client(
        client,
        "SELECT CAST(SERVERPROPERTY('ProductVersion') AS NVARCHAR(128)), \
         CAST(SUSER_SNAME() AS NVARCHAR(256)), CAST(@@SPID AS INT)",
    )
    .await?;
    let r = rows.first().cloned().unwrap_or_default();
    let version = s(&r, 0);
    let (_, major, minor, patch) = ServerInfo::parse_version(&version);
    Ok((ServerInfo { version, flavor: Flavor::SqlServer, major, minor, patch, tls, current_user: s(&r, 1) }, u(&r, 2)))
}

/// A session to one SQL Server instance. Connections are not pooled: every
/// [`MsSession::conn`] opens a new TCP connection.
pub struct MsSession {
    pub profile: ConnectionProfile,
    pub info: ServerInfo,
    link: Arc<Link>,
}

impl std::fmt::Debug for MsSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MsSession")
            .field("target", &self.profile.display_target())
            .field("server", &self.info.version)
            .finish_non_exhaustive()
    }
}

fn make_link(profile: &ConnectionProfile, password: Option<&str>) -> Link {
    Link { profile: profile.clone(), password: Zeroizing::new(password.unwrap_or_default().to_string()) }
}

impl MsSession {
    pub async fn test(profile: &ConnectionProfile, password: Option<&str>) -> Result<TestReport> {
        crate::init_tls();
        profile.validate()?;
        let link = make_link(profile, password);
        let started = Instant::now();
        let (mut client, tls) = open(&link).await?;
        let connect_time = started.elapsed();
        let p = Instant::now();
        run_simple(&mut client, "SELECT 1").await?;
        let ping_time = p.elapsed();
        let (info, _) = read_server_info(&mut client, tls).await?;
        let _ = client.close().await;
        Ok(TestReport { info, connect_time, ping_time })
    }

    pub async fn connect(profile: ConnectionProfile, password: Option<&str>) -> Result<Self> {
        crate::init_tls();
        profile.validate()?;
        let link = make_link(&profile, password);
        let (mut client, tls) = open(&link).await?;
        let (info, _) = read_server_info(&mut client, tls).await?;
        let _ = client.close().await;
        tracing::info!("connected to {} ({})", profile.display_target(), info.version);
        Ok(MsSession { profile, info, link: Arc::new(link) })
    }

    async fn new_conn(&self, timeout_secs: u64) -> Result<MsConn> {
        let (mut client, tls) = open(&self.link).await?;
        let (_, spid) = read_server_info(&mut client, tls).await?;
        Ok(MsConn {
            client: Box::new(client),
            spid,
            link: self.link.clone(),
            timeout: (timeout_secs > 0).then(|| Duration::from_secs(timeout_secs)),
            broken: false,
            describe_results: false,
        })
    }

    /// A new connection for metadata and background work.
    pub async fn conn(&self) -> Result<MsConn> {
        self.new_conn(0).await
    }

    /// A new connection for a query tab. `timeout_secs` > 0 is enforced client
    /// side (SQL Server has no statement timeout): when a batch runs longer the
    /// session is killed and the connection must be reopened.
    pub async fn dedicated(&self, timeout_secs: u64) -> Result<MsConn> {
        self.new_conn(timeout_secs).await
    }

    /// Stop the work of connection `id` (see [`MsConn::id`]).
    ///
    /// SQL Server can only kill a whole session (`KILL <spid>`), not just the
    /// running statement, so the connection is gone afterwards and the UI
    /// should reconnect it.
    pub async fn cancel(&self, id: u64) -> Result<()> {
        kill_spid(&self.link, id).await
    }

    pub async fn disconnect(self) {}
}

/// One live connection.
pub struct MsConn {
    client: Box<MsClient>,
    spid: u64,
    link: Arc<Link>,
    timeout: Option<Duration>,
    broken: bool,
    /// Look up which table columns query results come from.
    pub(crate) describe_results: bool,
}

// ---------------------------------------------------------------------------
// Values
// ---------------------------------------------------------------------------

/// A bound parameter (`@Pn`).
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Param {
    Null,
    Int(i64),
    Float(f64),
    Text(String),
    Bytes(Vec<u8>),
}

impl Param {
    fn from_cell(c: &Cell) -> Param {
        match c {
            Cell::Null => Param::Null,
            Cell::Int(i) => Param::Int(*i),
            Cell::UInt(u) => match i64::try_from(*u) {
                Ok(i) => Param::Int(i),
                Err(_) => Param::Text(u.to_string()),
            },
            Cell::Double(d) => Param::Float(*d),
            Cell::Text(t) => Param::Text(t.clone()),
            Cell::Bytes(b) => Param::Bytes(b.clone()),
            Cell::Expr(e) => Param::Text(e.text()),
        }
    }
}

fn build_query<'a>(sql: &'a str, params: &'a [Param]) -> Query<'a> {
    let mut q = Query::new(sql);
    for p in params {
        match p {
            Param::Null => q.bind(Option::<&str>::None),
            Param::Int(i) => q.bind(*i),
            Param::Float(f) => q.bind(*f),
            Param::Text(t) => q.bind(t.as_str()),
            Param::Bytes(b) => q.bind(b.as_slice()),
        }
    }
    q
}

fn format_numeric(n: tiberius::numeric::Numeric) -> String {
    let value = n.value();
    let scale = n.scale() as usize;
    let neg = value < 0;
    let digits = value.unsigned_abs().to_string();
    let body = if scale == 0 {
        digits
    } else {
        let padded = if digits.len() <= scale { format!("{}{}", "0".repeat(scale + 1 - digits.len()), digits) } else { digits };
        let (i, f) = padded.split_at(padded.len() - scale);
        format!("{i}.{f}")
    };
    if neg {
        format!("-{body}")
    } else {
        body
    }
}

fn from<'a, T: FromSql<'a>>(d: &'a ColumnData<'static>) -> Option<T> {
    T::from_sql(d).ok().flatten()
}

fn col_to_cell(d: ColumnData<'static>) -> Cell {
    use chrono::{DateTime, FixedOffset, NaiveDate, NaiveDateTime, NaiveTime};
    match &d {
        ColumnData::U8(v) => v.map(|x| Cell::Int(x as i64)).unwrap_or(Cell::Null),
        ColumnData::I16(v) => v.map(|x| Cell::Int(x as i64)).unwrap_or(Cell::Null),
        ColumnData::I32(v) => v.map(|x| Cell::Int(x as i64)).unwrap_or(Cell::Null),
        ColumnData::I64(v) => v.map(Cell::Int).unwrap_or(Cell::Null),
        ColumnData::F32(v) => v.map(|x| Cell::Double(x.to_string().parse::<f64>().unwrap_or(x as f64))).unwrap_or(Cell::Null),
        ColumnData::F64(v) => v.map(Cell::Double).unwrap_or(Cell::Null),
        ColumnData::Bit(v) => v.map(|b| Cell::Int(b as i64)).unwrap_or(Cell::Null),
        ColumnData::String(v) => v.as_ref().map(|s| Cell::Text(s.to_string())).unwrap_or(Cell::Null),
        ColumnData::Guid(v) => v.map(|g| Cell::Text(g.to_string().to_ascii_uppercase())).unwrap_or(Cell::Null),
        ColumnData::Binary(v) => v.as_ref().map(|b| Cell::Bytes(b.to_vec())).unwrap_or(Cell::Null),
        ColumnData::Numeric(v) => v.map(|n| Cell::Text(format_numeric(n))).unwrap_or(Cell::Null),
        ColumnData::Xml(v) => v.as_ref().map(|x| Cell::Text(x.to_string())).unwrap_or(Cell::Null),
        ColumnData::DateTime(_) | ColumnData::SmallDateTime(_) | ColumnData::DateTime2(_) => match from::<NaiveDateTime>(&d) {
            Some(v) => Cell::Text(v.format("%Y-%m-%d %H:%M:%S%.f").to_string()),
            None => Cell::Null,
        },
        ColumnData::Date(_) => match from::<NaiveDate>(&d) {
            Some(v) => Cell::Text(v.format("%Y-%m-%d").to_string()),
            None => Cell::Null,
        },
        ColumnData::Time(_) => match from::<NaiveTime>(&d) {
            Some(v) => Cell::Text(v.format("%H:%M:%S%.f").to_string()),
            None => Cell::Null,
        },
        ColumnData::DateTimeOffset(_) => match from::<DateTime<FixedOffset>>(&d) {
            Some(v) => Cell::Text(v.format("%Y-%m-%d %H:%M:%S%.f %:z").to_string()),
            None => Cell::Null,
        },
    }
}

fn row_cells(row: tiberius::Row) -> Vec<Cell> {
    row.into_iter().map(col_to_cell).collect()
}

fn column_meta(c: &tiberius::Column) -> ColumnMeta {
    use ColumnType::*;
    let ty = c.column_type();
    let type_name = match ty {
        Null => "NULL",
        Bit | Bitn => "BIT",
        Int1 => "TINYINT",
        Int2 => "SMALLINT",
        Int4 | Intn => "INT",
        Int8 => "BIGINT",
        Datetime4 => "SMALLDATETIME",
        Float4 => "REAL",
        Float8 | Floatn => "FLOAT",
        Money | Money4 => "MONEY",
        Datetime | Datetimen => "DATETIME",
        Guid => "UNIQUEIDENTIFIER",
        Decimaln | Numericn => "DECIMAL",
        Daten => "DATE",
        Timen => "TIME",
        Datetime2 => "DATETIME2",
        DatetimeOffsetn => "DATETIMEOFFSET",
        BigVarBin => "VARBINARY",
        BigVarChar => "VARCHAR",
        BigBinary => "BINARY",
        BigChar => "CHAR",
        NVarchar => "NVARCHAR",
        NChar => "NCHAR",
        Xml => "XML",
        Udt => "UDT",
        Text => "TEXT",
        Image => "IMAGE",
        NText => "NTEXT",
        SSVariant => "SQL_VARIANT",
    };
    let numeric = matches!(ty, Int1 | Int2 | Int4 | Int8 | Intn | Float4 | Float8 | Floatn | Money | Money4 | Decimaln | Numericn);
    let binary = matches!(ty, BigVarBin | BigBinary | Image | Udt);
    ColumnMeta {
        name: c.name().to_string(),
        org_name: String::new(),
        table: String::new(),
        org_table: String::new(),
        schema: String::new(),
        type_name: type_name.to_string(),
        numeric,
        binary,
        primary_key: false,
        not_null: false,
        auto_increment: false,
        unsigned: false,
    }
}

// Row helpers for metadata queries.
fn s(r: &[Cell], i: usize) -> String {
    r.get(i).and_then(|c| c.as_text()).unwrap_or_default()
}
fn opt(r: &[Cell], i: usize) -> Option<String> {
    r.get(i).and_then(|c| c.as_text())
}
fn u(r: &[Cell], i: usize) -> u64 {
    match r.get(i) {
        Some(Cell::Int(v)) => (*v).max(0) as u64,
        Some(Cell::UInt(v)) => *v,
        Some(Cell::Double(v)) => (*v).max(0.0) as u64,
        Some(Cell::Text(t)) => t.trim().parse().unwrap_or(0),
        _ => 0,
    }
}
fn flag(r: &[Cell], i: usize) -> bool {
    match r.get(i) {
        Some(Cell::Int(v)) => *v != 0,
        Some(Cell::UInt(v)) => *v != 0,
        Some(Cell::Text(t)) => t == "1" || t.eq_ignore_ascii_case("true"),
        _ => false,
    }
}

/// Read every result set of a stream. Rows beyond `row_limit` are counted but
/// dropped. On a mid-stream error the sets read so far are still returned.
async fn collect_stream(mut stream: QueryStream<'_>, row_limit: usize, cancel: &CancelToken) -> (Vec<ResultSet>, Option<TdsError>) {
    let mut sets: Vec<ResultSet> = Vec::new();
    let mut cur: Option<ResultSet> = None;
    let mut err = None;
    loop {
        match stream.try_next().await {
            Ok(Some(QueryItem::Metadata(m))) => {
                if let Some(rs) = cur.take() {
                    sets.push(rs);
                }
                cur = Some(ResultSet { columns: m.columns().iter().map(column_meta).collect(), ..Default::default() });
            }
            Ok(Some(QueryItem::Row(row))) => {
                let rs = cur.get_or_insert_with(ResultSet::default);
                rs.total_rows += 1;
                if row_limit > 0 && rs.rows.len() >= row_limit {
                    rs.truncated = true;
                } else {
                    rs.rows.push(row_cells(row));
                }
                if cancel.is_cancelled() {
                    rs.truncated = true;
                    break;
                }
            }
            Ok(None) => break,
            Err(e) => {
                err = Some(e);
                break;
            }
        }
    }
    if let Some(rs) = cur.take() {
        sets.push(rs);
    }
    (sets, err)
}

async fn run_batch_inner(client: &mut MsClient, sql: &str, row_limit: usize, cancel: &CancelToken) -> (Vec<ResultSet>, u64, Option<Error>) {
    let stream = match client.simple_query(sql).await {
        Ok(s) => s,
        Err(e) => return (Vec::new(), 0, Some(map_err(e))),
    };
    let (sets, err) = collect_stream(stream, row_limit, cancel).await;
    if let Some(e) = err {
        return (sets, 0, Some(map_err(e)));
    }
    let mut affected = 0;
    if sets.is_empty() && reports_rowcount(sql) {
        if let Ok(rows) = fetch_client(client, "SELECT CAST(@@ROWCOUNT AS BIGINT)").await {
            affected = rows.first().map(|r| u(r, 0)).unwrap_or(0);
        }
    }
    (sets, affected, None)
}

/// Statements whose affected-row count is worth a `SELECT @@ROWCOUNT`.
fn reports_rowcount(sql: &str) -> bool {
    matches!(
        leading_keywords(sql, 1).first().map(String::as_str),
        Some("INSERT" | "UPDATE" | "DELETE" | "MERGE" | "SELECT" | "WITH" | "EXEC" | "EXECUTE")
    )
}

// ---------------------------------------------------------------------------
// Script splitting (GO)
// ---------------------------------------------------------------------------

/// One batch of a script (the text between `GO` lines).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Batch {
    pub sql: String,
    pub start: usize,
    pub end: usize,
    /// 1-based line of the first non-blank character.
    pub line: usize,
    /// `GO n` repeat count (1 when absent).
    pub count: usize,
}

/// `Some(count)` when `line` is a `GO` batch separator: the word GO
/// (case-insensitive), optionally followed by a repeat count, optionally
/// followed by a `--` comment.
fn go_line(line: &str) -> Option<usize> {
    let t = line.trim();
    let t = match t.find("--") {
        Some(p) => t[..p].trim_end(),
        None => t,
    };
    let mut parts = t.split_whitespace();
    let first = parts.next()?;
    if !first.eq_ignore_ascii_case("go") {
        return None;
    }
    match parts.next() {
        None => Some(1),
        Some(n) => {
            if parts.next().is_some() {
                return None;
            }
            n.parse::<usize>().ok().map(|c| c.max(1))
        }
    }
}

/// Split a script into batches on lines consisting solely of `GO [count]`.
/// `GO` inside block comments or string literals is not a separator. Empty and
/// comment-only batches are dropped.
pub(crate) fn split_batches(script: &str) -> Vec<Batch> {
    let mut out = Vec::new();
    let mut in_block = false;
    // The closing character of an open string or quoted identifier.
    let mut quote: Option<u8> = None;
    let mut batch_start = 0usize;
    let mut offset = 0usize;
    let mut line_no = 0usize;
    let mut batch_line = 1usize;

    let push = |out: &mut Vec<Batch>, from: usize, to: usize, first_line: usize, count: usize| {
        let raw = &script[from..to];
        let text = raw.trim();
        if text.is_empty() || is_comment_only(text) {
            return;
        }
        let lead = raw.len() - raw.trim_start().len();
        let lead_lines = raw[..lead].matches('\n').count();
        out.push(Batch { sql: text.to_string(), start: from + lead, end: from + lead + text.len(), line: first_line + lead_lines, count });
    };

    for raw_line in script.split_inclusive('\n') {
        line_no += 1;
        let line_start = offset;
        offset += raw_line.len();
        let content = raw_line.trim_end_matches(['\n', '\r']);
        if !in_block && quote.is_none() {
            if let Some(count) = go_line(content) {
                push(&mut out, batch_start, line_start, batch_line, count);
                batch_start = offset;
                batch_line = line_no + 1;
                continue;
            }
        }
        // Track comment / string state across lines.
        let b = content.as_bytes();
        let mut i = 0;
        while i < b.len() {
            if in_block {
                if b[i] == b'*' && b.get(i + 1) == Some(&b'/') {
                    in_block = false;
                    i += 1;
                }
            } else if let Some(end) = quote {
                if b[i] == end {
                    // Doubled, it stands for itself.
                    if b.get(i + 1) == Some(&end) {
                        i += 1;
                    } else {
                        quote = None;
                    }
                }
            } else if b[i] == b'-' && b.get(i + 1) == Some(&b'-') {
                break;
            } else if b[i] == b'/' && b.get(i + 1) == Some(&b'*') {
                in_block = true;
                i += 1;
            } else if matches!(b[i], b'\'' | b'"') {
                quote = Some(b[i]);
            } else if b[i] == b'[' {
                quote = Some(b']');
            }
            i += 1;
        }
    }
    push(&mut out, batch_start, script.len(), batch_line, 1);
    out
}

/// The batch at byte `cursor` when it defines a view, procedure, function or
/// trigger.
pub(crate) fn module_batch_at(script: &str, cursor: usize) -> Option<crate::sql::splitter::Statement> {
    let b = split_batches(script).into_iter().take_while(|b| b.start <= cursor).last()?;
    let w = leading_keywords(&b.sql, 4);
    let kind = match w.first().map(String::as_str) {
        Some("CREATE") if w.get(1).is_some_and(|x| x == "OR") => w.get(3),
        Some("CREATE" | "ALTER") => w.get(1),
        _ => None,
    };
    let module = matches!(kind.map(String::as_str), Some("VIEW" | "PROC" | "PROCEDURE" | "FUNCTION" | "TRIGGER"));
    module.then_some(crate::sql::splitter::Statement { sql: b.sql, start: b.start, end: b.end, line: b.line })
}

fn is_comment_only(text: &str) -> bool {
    let mut rest = text.trim_start();
    loop {
        if let Some(r) = rest.strip_prefix("--") {
            rest = match r.find('\n') {
                Some(p) => r[p + 1..].trim_start(),
                None => return true,
            };
        } else if let Some(r) = rest.strip_prefix("/*") {
            rest = match r.find("*/") {
                Some(p) => r[p + 2..].trim_start(),
                None => return true,
            };
        } else {
            return rest.is_empty();
        }
    }
}

// ---------------------------------------------------------------------------
// Identifiers and names
// ---------------------------------------------------------------------------

fn qi(name: &str) -> String {
    Dialect::SqlServer.quote_ident(name)
}

/// `[db].[schema].[table]` for an API table name (`table` or `schema.table`).
fn qualified(db: &str, table: &str) -> String {
    Dialect::SqlServer.qualified(db, table)
}

/// `(schema, name)` of an API object name.
/// `nvarchar(20)` -> `nvarchar`.
fn base_type(data_type: &str) -> String {
    data_type.split('(').next().unwrap_or_default().trim().to_ascii_lowercase()
}

fn split_obj(name: &str) -> (String, String) {
    match name.split_once('.') {
        Some((sch, t)) => (sch.to_string(), t.to_string()),
        None => ("dbo".to_string(), name.to_string()),
    }
}

/// API name of an object: plain for `dbo`, else `schema.name`. A `dbo` object
/// whose name contains a dot is returned as `dbo.name.with.dot` so that it
/// splits back correctly.
fn display_name(schema: &str, name: &str) -> String {
    if schema.eq_ignore_ascii_case("dbo") && !name.contains('.') {
        name.to_string()
    } else {
        format!("{schema}.{name}")
    }
}

/// `[schema].[table]` without the database.
fn schema_table(table: &str) -> String {
    let (sch, t) = split_obj(table);
    format!("{}.{}", qi(&sch), qi(&t))
}

/// SQL string literal for a T-SQL `N'...'` constant.
fn nlit(v: &str) -> String {
    format!("N'{}'", v.replace('\'', "''"))
}

// ---------------------------------------------------------------------------
// Metadata
// ---------------------------------------------------------------------------

/// Remove balanced outer parentheses: `((0))` -> `0`, `(getdate())` -> `getdate()`.
fn strip_outer_parens(text: &str) -> String {
    let mut t = text.trim();
    loop {
        if !(t.starts_with('(') && t.ends_with(')')) {
            return t.to_string();
        }
        // The first '(' must close at the very last character.
        let mut depth = 0i32;
        let mut in_str = false;
        let mut closes_at_end = false;
        let chars: Vec<char> = t.chars().collect();
        for (i, c) in chars.iter().enumerate() {
            match c {
                '\'' => in_str = !in_str,
                '(' if !in_str => depth += 1,
                ')' if !in_str => {
                    depth -= 1;
                    if depth == 0 {
                        closes_at_end = i == chars.len() - 1;
                        break;
                    }
                }
                _ => {}
            }
        }
        if !closes_at_end {
            return t.to_string();
        }
        t = t[1..t.len() - 1].trim();
    }
}

/// Default constraint text as stored by SQL Server -> bare expression/literal.
fn normalize_default(def: &str) -> String {
    let t = strip_outer_parens(def);
    match t.strip_prefix('N') {
        Some(rest) if rest.starts_with('\'') => rest.to_string(),
        _ => t,
    }
}

fn parse_default_ms(text: Option<&str>) -> DefaultValue {
    let Some(d) = text else { return DefaultValue::None };
    if d.eq_ignore_ascii_case("NULL") {
        return DefaultValue::Null;
    }
    if d.len() >= 2 && d.starts_with('\'') && d.ends_with('\'') {
        let inner = &d[1..d.len() - 1];
        // A single quote inside must be doubled, otherwise this is an expression
        // like 'a' + 'b'.
        if !inner.replace("''", "").contains('\'') {
            return DefaultValue::Literal(inner.replace("''", "'"));
        }
    }
    if looks_numeric(d) {
        return DefaultValue::Literal(d.to_string());
    }
    DefaultValue::Expression(d.to_string())
}

pub(crate) fn format_type(name: &str, max_len: i64, precision: i64, scale: i64) -> String {
    match name.to_ascii_lowercase().as_str() {
        "char" | "varchar" | "binary" | "varbinary" => {
            if max_len < 0 {
                format!("{name}(max)")
            } else {
                format!("{name}({max_len})")
            }
        }
        "nchar" | "nvarchar" => {
            if max_len < 0 {
                format!("{name}(max)")
            } else {
                format!("{name}({})", max_len / 2)
            }
        }
        "decimal" | "numeric" => format!("{name}({precision},{scale})"),
        "datetime2" | "time" | "datetimeoffset" => format!("{name}({scale})"),
        _ => name.to_string(),
    }
}

fn int(r: &[Cell], i: usize) -> i64 {
    match r.get(i) {
        Some(Cell::Int(v)) => *v,
        Some(Cell::UInt(v)) => *v as i64,
        Some(Cell::Text(t)) => t.trim().parse().unwrap_or(0),
        _ => 0,
    }
}

fn columns_sql(d: &str, by_table: bool) -> String {
    let filter = if by_table { "WHERE sc.name = @P1 AND o.name = @P2" } else { "WHERE o.is_ms_shipped = 0" };
    format!(
        "SELECT sc.name, o.name, c.name, ty.name, c.max_length, c.precision, c.scale, c.is_nullable, c.is_identity, \
         cc.definition, cc.is_persisted, dc.definition, c.column_id, c.collation_name, \
         CASE WHEN EXISTS (SELECT 1 FROM {d}.sys.index_columns ic JOIN {d}.sys.indexes i \
              ON i.object_id = ic.object_id AND i.index_id = ic.index_id \
              WHERE ic.object_id = c.object_id AND ic.column_id = c.column_id AND i.is_primary_key = 1) THEN 'PRI' \
              WHEN EXISTS (SELECT 1 FROM {d}.sys.index_columns ic JOIN {d}.sys.indexes i \
              ON i.object_id = ic.object_id AND i.index_id = ic.index_id \
              WHERE ic.object_id = c.object_id AND ic.column_id = c.column_id AND ic.key_ordinal = 1 AND i.is_unique = 1) THEN 'UNI' \
              WHEN EXISTS (SELECT 1 FROM {d}.sys.index_columns ic \
              WHERE ic.object_id = c.object_id AND ic.column_id = c.column_id AND ic.key_ordinal = 1) THEN 'MUL' \
              ELSE '' END, \
         COALESCE(CAST((SELECT TOP 1 ep.value FROM {d}.sys.extended_properties ep WHERE ep.class = 1 \
              AND ep.major_id = c.object_id AND ep.minor_id = c.column_id AND ep.name = N'MS_Description') AS NVARCHAR(4000)), N'') \
         FROM {d}.sys.columns c \
         JOIN {d}.sys.objects o ON o.object_id = c.object_id AND o.type IN ('U', 'V') \
         JOIN {d}.sys.schemas sc ON sc.schema_id = o.schema_id \
         JOIN {d}.sys.types ty ON ty.user_type_id = c.user_type_id \
         LEFT JOIN {d}.sys.computed_columns cc ON cc.object_id = c.object_id AND cc.column_id = c.column_id \
         LEFT JOIN {d}.sys.default_constraints dc ON dc.object_id = c.default_object_id \
         {filter} ORDER BY sc.name, o.name, c.column_id"
    )
}

fn column_from_row(r: &[Cell]) -> ColumnInfo {
    let identity = flag(r, 8);
    let computed = opt(r, 9);
    let persisted = flag(r, 10);
    let extra = if identity {
        "auto_increment".to_string()
    } else if computed.is_some() {
        if persisted { "STORED GENERATED" } else { "VIRTUAL GENERATED" }.to_string()
    } else {
        String::new()
    };
    ColumnInfo {
        name: s(r, 2),
        column_type: format_type(&s(r, 3), int(r, 4), int(r, 5), int(r, 6)),
        data_type: s(r, 3),
        nullable: flag(r, 7),
        default: opt(r, 11).map(|d| normalize_default(&d)),
        extra,
        key: s(r, 14),
        comment: s(r, 15),
        charset: String::new(),
        collation: s(r, 13),
        generation_expression: computed.map(|c| strip_outer_parens(&c)).unwrap_or_default(),
        ordinal: u(r, 12) as u32,
    }
}

const INDEX_SELECT: &str = "SELECT sc.name, o.name, i.name, i.is_unique, i.type_desc, c.name, ic.is_descending_key, \
     i.is_primary_key, i.is_unique_constraint, ic.key_ordinal, i.index_id";

fn index_sql(d: &str, by_table: bool) -> String {
    let filter = if by_table { "AND sc.name = @P1 AND o.name = @P2" } else { "AND o.is_ms_shipped = 0" };
    format!(
        "{INDEX_SELECT} FROM {d}.sys.indexes i \
         JOIN {d}.sys.objects o ON o.object_id = i.object_id AND o.type IN ('U', 'V') \
         JOIN {d}.sys.schemas sc ON sc.schema_id = o.schema_id \
         JOIN {d}.sys.index_columns ic ON ic.object_id = i.object_id AND ic.index_id = i.index_id AND ic.is_included_column = 0 \
         JOIN {d}.sys.columns c ON c.object_id = ic.object_id AND c.column_id = ic.column_id \
         WHERE i.type > 0 AND i.is_hypothetical = 0 {filter} \
         ORDER BY sc.name, o.name, i.index_id, ic.key_ordinal"
    )
}

/// Group index rows (one per index column) by table.
fn group_indexes(rows: &[Vec<Cell>]) -> BTreeMap<String, Vec<(IndexInfo, bool, bool, String)>> {
    // value: (info, is_primary_key, is_unique_constraint, real name)
    let mut map: BTreeMap<String, Vec<(IndexInfo, bool, bool, String)>> = BTreeMap::new();
    for r in rows {
        let table = display_name(&s(r, 0), &s(r, 1));
        let real = s(r, 2);
        let pk = flag(r, 7);
        let name = if pk { "PRIMARY".to_string() } else { real.clone() };
        let ty = s(r, 4);
        let col = IndexColumn { name: s(r, 5), sub_part: None, descending: flag(r, 6) };
        let list = map.entry(table).or_default();
        if let Some((ix, ..)) = list.iter_mut().find(|(i, ..)| i.name == name) {
            ix.columns.push(col);
        } else {
            let index_type = if ty.to_ascii_uppercase().contains("SPATIAL") { "SPATIAL".to_string() } else { ty };
            list.push((
                IndexInfo { name, unique: flag(r, 3), index_type, columns: vec![col], comment: String::new() },
                pk,
                flag(r, 8),
                real,
            ));
        }
    }
    for list in map.values_mut() {
        list.sort_by(|a, b| b.0.is_primary().cmp(&a.0.is_primary()).then(a.0.name.cmp(&b.0.name)));
    }
    map
}

fn fk_sql(d: &str, by_table: bool) -> String {
    let filter = if by_table { "WHERE sc.name = @P1 AND o.name = @P2" } else { "WHERE o.is_ms_shipped = 0" };
    format!(
        "SELECT sc.name, o.name, fk.name, pc.name, rs.name, ro.name, rc.name, \
         fk.update_referential_action_desc, fk.delete_referential_action_desc, fkc.constraint_column_id \
         FROM {d}.sys.foreign_keys fk \
         JOIN {d}.sys.objects o ON o.object_id = fk.parent_object_id \
         JOIN {d}.sys.schemas sc ON sc.schema_id = o.schema_id \
         JOIN {d}.sys.foreign_key_columns fkc ON fkc.constraint_object_id = fk.object_id \
         JOIN {d}.sys.columns pc ON pc.object_id = fkc.parent_object_id AND pc.column_id = fkc.parent_column_id \
         JOIN {d}.sys.objects ro ON ro.object_id = fkc.referenced_object_id \
         JOIN {d}.sys.schemas rs ON rs.schema_id = ro.schema_id \
         JOIN {d}.sys.columns rc ON rc.object_id = fkc.referenced_object_id AND rc.column_id = fkc.referenced_column_id \
         {filter} ORDER BY sc.name, o.name, fk.name, fkc.constraint_column_id"
    )
}

fn fk_action(desc: &str) -> String {
    desc.replace('_', " ")
}

fn group_fks(db: &str, rows: &[Vec<Cell>]) -> Vec<ForeignKeyInfo> {
    let mut out: Vec<ForeignKeyInfo> = Vec::new();
    for r in rows {
        let table = display_name(&s(r, 0), &s(r, 1));
        let name = s(r, 2);
        if let Some(fk) = out.iter_mut().find(|f| f.name == name && f.table == table) {
            fk.columns.push(s(r, 3));
            fk.ref_columns.push(s(r, 6));
        } else {
            out.push(ForeignKeyInfo {
                table,
                name,
                columns: vec![s(r, 3)],
                ref_schema: db.to_string(),
                ref_table: display_name(&s(r, 4), &s(r, 5)),
                ref_columns: vec![s(r, 6)],
                on_update: fk_action(&s(r, 7)),
                on_delete: fk_action(&s(r, 8)),
            });
        }
    }
    out
}

fn module_type_filter(kind: ObjectKind) -> Option<&'static str> {
    match kind {
        ObjectKind::Table => None,
        ObjectKind::View => Some("'V'"),
        ObjectKind::Procedure => Some("'P', 'PC'"),
        ObjectKind::Function => Some("'FN', 'IF', 'TF', 'FS', 'FT'"),
        ObjectKind::Trigger => Some("'TR'"),
        _ => None,
    }
}

impl MsConn {
    /// Server session id (`@@SPID`), used for [`MsSession::cancel`] and `KILL`.
    pub fn id(&self) -> u64 {
        self.spid
    }

    /// The driver connection, for backups.
    pub(crate) fn client(&mut self) -> &mut MsClient {
        &mut self.client
    }

    /// Run a batch and discard what it returns.
    pub(crate) async fn batch(&mut self, sql: &str) -> Result<()> {
        self.exec(sql).await
    }

    /// The rows of a metadata query without parameters.
    pub(crate) async fn rows(&mut self, sql: &str) -> Result<Vec<Vec<Cell>>> {
        self.fetch(sql, &[]).await
    }

    pub(crate) async fn fetch(&mut self, sql: &str, params: &[Param]) -> Result<Vec<Vec<Cell>>> {
        if self.broken {
            return Err(Error::ConnectionLost("the session was terminated".into()));
        }
        let stream =
            if params.is_empty() { self.client.simple_query(sql).await } else { build_query(sql, params).query(&mut self.client).await }
                .map_err(map_err)?;
        let rows = stream.into_first_result().await.map_err(map_err)?;
        Ok(rows.into_iter().map(row_cells).collect())
    }

    pub(crate) async fn exec(&mut self, sql: &str) -> Result<()> {
        if self.broken {
            return Err(Error::ConnectionLost("the session was terminated".into()));
        }
        run_simple(&mut self.client, sql).await
    }

    /// Run a (possibly parameterised) query and return its first result set
    /// with column metadata.
    async fn query_set(&mut self, sql: &str, params: &[Param], row_limit: usize) -> Result<ResultSet> {
        let mut sets = self.query_sets(sql, params, row_limit).await?;
        Ok(if sets.is_empty() { ResultSet::default() } else { sets.remove(0) })
    }

    async fn query_sets(&mut self, sql: &str, params: &[Param], row_limit: usize) -> Result<Vec<ResultSet>> {
        if self.broken {
            return Err(Error::ConnectionLost("the session was terminated".into()));
        }
        let stream =
            if params.is_empty() { self.client.simple_query(sql).await } else { build_query(sql, params).query(&mut self.client).await }
                .map_err(map_err)?;
        let (sets, err) = collect_stream(stream, row_limit, &CancelToken::new()).await;
        match err {
            Some(e) => Err(map_err(e)),
            None => Ok(sets),
        }
    }

    async fn run_batch(&mut self, sql: &str, row_limit: usize, cancel: &CancelToken) -> (Vec<ResultSet>, u64, Option<Error>) {
        if self.broken {
            return (
                Vec::new(),
                0,
                Some(Error::ConnectionLost("the session was terminated (after a timeout or cancel); reconnect to continue".into())),
            );
        }
        let res = match self.timeout {
            Some(d) => tokio::time::timeout(d, run_batch_inner(&mut self.client, sql, row_limit, cancel)).await.ok(),
            None => Some(run_batch_inner(&mut self.client, sql, row_limit, cancel).await),
        };
        match res {
            Some(r) => r,
            None => {
                let _ = kill_spid(&self.link, self.spid).await;
                self.broken = true;
                let secs = self.timeout.map(|d| d.as_secs()).unwrap_or(0);
                (Vec::new(), 0, Some(Error::ConnectionLost(format!("statement timed out after {secs} s and the session was terminated"))))
            }
        }
    }

    /// SQL Server has no read-only session, so what a read-only connection
    /// sends runs in a transaction that is rolled back.
    async fn run_rolled_back(&mut self, sql: &str, row_limit: usize, cancel: &CancelToken) -> (Vec<ResultSet>, u64, Option<Error>) {
        if let Err(e) = self.exec("BEGIN TRANSACTION").await {
            return (Vec::new(), 0, Some(e));
        }
        let (sets, affected, err) = self.run_batch(sql, row_limit, cancel).await;
        // A failed batch may have ended the transaction already.
        let ended = if self.broken { Ok(()) } else { self.exec("IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION").await };
        (sets, affected, err.or(ended.err()))
    }

    /// Execute a script: batches separated by `GO` lines, each sent as one
    /// batch with all of its result sets collected.
    pub async fn execute_script(
        &mut self,
        script: &str,
        opts: &ExecOptions,
        cancel: &CancelToken,
        mut on_progress: impl FnMut(usize, usize) + Send,
    ) -> Vec<StatementOutcome> {
        let batches = split_batches(script);
        let total: usize = batches.iter().map(|b| b.count).sum();
        let mut out = Vec::with_capacity(total);
        let mut done = 0usize;
        'outer: for b in batches {
            for _ in 0..b.count {
                if cancel.is_cancelled() {
                    break 'outer;
                }
                let started = Instant::now();
                let mut outcome = StatementOutcome {
                    sql: b.sql.clone(),
                    line: b.line,
                    start: b.start,
                    end: b.end,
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
                let (sets, affected, err) = if opts.read_only && !is_batch_read_only(&b.sql) {
                    (
                        Vec::new(),
                        0,
                        Some(Error::invalid("This connection is read-only: only SELECT, SHOW, DESCRIBE and EXPLAIN are allowed")),
                    )
                } else if opts.read_only {
                    self.run_rolled_back(&b.sql, opts.row_limit, cancel).await
                } else {
                    self.run_batch(&b.sql, opts.row_limit, cancel).await
                };
                let mut sets = sets;
                if self.describe_results && err.is_none() {
                    if let Some(first) = sets.first_mut() {
                        self.describe(&b.sql, first).await;
                    }
                }
                outcome.duration = started.elapsed();
                outcome.result_sets = sets;
                outcome.affected_rows = affected;
                done += 1;
                match err {
                    None => {
                        out.push(outcome);
                        on_progress(done, total);
                    }
                    Some(e) => {
                        outcome.error_code = e.server_code();
                        outcome.error = Some(if cancel.is_cancelled() { "Query cancelled by user".to_string() } else { e.to_string() });
                        let lost = e.is_connection_lost();
                        out.push(outcome);
                        on_progress(done, total);
                        if opts.stop_on_error || lost {
                            break 'outer;
                        }
                    }
                }
            }
        }
        out
    }

    /// Fill the source table and key of the result columns of `sql`, so the
    /// result can be edited. Best effort: what the server cannot describe
    /// (temporary tables, dynamic SQL) stays read-only. Only tables whose
    /// whole key is in the result get the information.
    async fn describe(&mut self, sql: &str, set: &mut ResultSet) {
        // After a `USE` the names could resolve in another database.
        if tsql_outer(sql).iter().any(|w| w.0 == "USE") {
            return;
        }
        // The function reports errors as rows; the procedure would raise them
        // and could end the user's transaction.
        let query = "SELECT is_hidden, name, source_database, source_schema, source_table, source_column, \
                     is_computed_column, is_identity_column, is_nullable, error_number, source_server \
                     FROM sys.dm_exec_describe_first_result_set(@P1, NULL, 1) ORDER BY is_hidden, column_ordinal";
        let Ok(rows) = self.fetch(query, &[Param::Text(sql.to_string())]).await else { return };
        let visible = rows.iter().take_while(|r| !flag(r, 0)).count();
        let same_shape = visible == set.columns.len() && set.columns.iter().zip(&rows).all(|(c, r)| c.name == s(r, 1));
        if !same_shape || rows.iter().any(|r| opt(r, 9).is_some()) {
            return;
        }
        // (database, schema, table) of a local table column.
        let table_of = |r: &[Cell]| (opt(r, 10).is_none() && opt(r, 5).is_some()).then(|| (s(r, 2), s(r, 3), s(r, 4)));
        let mut tables: Vec<(String, String, String)> = rows[..visible].iter().filter_map(|r| table_of(r)).collect();
        tables.sort();
        tables.dedup();
        for table in tables {
            let of_table: Vec<usize> = (0..rows.len()).filter(|&i| table_of(&rows[i]).as_ref() == Some(&table)).collect();
            // A column that occurs twice (the server adds the keys as hidden
            // columns) means the table is joined to itself: no telling which
            // row a value belongs to.
            let mut names: Vec<String> = of_table.iter().map(|&i| s(&rows[i], 5)).collect();
            names.sort();
            if names.windows(2).any(|w| w[0] == w[1]) {
                continue;
            }
            let (db, schema, name) = table;
            let api_name = display_name(&schema, &name);
            let Ok(keys) = self.primary_key(&db, &api_name).await else { continue };
            let columns: Vec<usize> = of_table.into_iter().filter(|&i| i < visible && !flag(&rows[i], 6)).collect();
            if keys.is_empty() || !keys.iter().all(|k| columns.iter().any(|&i| s(&rows[i], 5) == *k)) {
                continue;
            }
            for i in columns {
                let (r, m) = (&rows[i], &mut set.columns[i]);
                m.schema = db.clone();
                m.table = name.clone();
                m.org_table = api_name.clone();
                m.org_name = s(r, 5);
                m.primary_key = keys.contains(&m.org_name);
                m.auto_increment = flag(r, 7);
                m.not_null = !flag(r, 8);
            }
        }
    }

    pub async fn list_databases(&mut self) -> Result<Vec<DatabaseInfo>> {
        let rows = self
            .fetch("SELECT name, COALESCE(collation_name, N'') FROM sys.databases WHERE HAS_DBACCESS(name) = 1 ORDER BY name", &[])
            .await?;
        Ok(rows.iter().map(|r| DatabaseInfo { name: s(r, 0), charset: String::new(), collation: s(r, 1) }).collect())
    }

    pub async fn list_objects(&mut self, db: &str) -> Result<DbObjects> {
        let d = qi(db);
        let pages = |cond: &str| {
            format!(
                "CAST(COALESCE((SELECT SUM(au.used_pages) FROM {d}.sys.partitions p \
                 JOIN {d}.sys.allocation_units au ON ((au.type IN (1, 3) AND au.container_id = p.hobt_id) \
                 OR (au.type = 2 AND au.container_id = p.partition_id)) \
                 WHERE p.object_id = t.object_id AND p.index_id {cond}), 0) AS BIGINT) * 8192"
            )
        };
        let tables_sql = format!(
            "SELECT s.name, t.name, \
             CAST(COALESCE((SELECT SUM(p.rows) FROM {d}.sys.partitions p WHERE p.object_id = t.object_id AND p.index_id IN (0, 1)), 0) AS BIGINT), \
             {data}, {idx}, \
             COALESCE(CONVERT(NVARCHAR(30), t.create_date, 120), N''), COALESCE(CONVERT(NVARCHAR(30), t.modify_date, 120), N''), \
             COALESCE(CAST((SELECT TOP 1 ep.value FROM {d}.sys.extended_properties ep WHERE ep.class = 1 \
                  AND ep.major_id = t.object_id AND ep.minor_id = 0 AND ep.name = N'MS_Description') AS NVARCHAR(4000)), N'') \
             FROM {d}.sys.tables t JOIN {d}.sys.schemas s ON s.schema_id = t.schema_id \
             WHERE t.is_ms_shipped = 0 ORDER BY s.name, t.name",
            data = pages("IN (0, 1)"),
            idx = pages("> 1"),
        );
        let tables = self
            .fetch(&tables_sql, &[])
            .await?
            .iter()
            .map(|r| TableInfo {
                name: display_name(&s(r, 0), &s(r, 1)),
                engine: String::new(),
                rows: u(r, 2),
                data_length: u(r, 3),
                index_length: u(r, 4),
                auto_increment: None,
                collation: String::new(),
                comment: s(r, 7),
                create_time: s(r, 5),
                update_time: s(r, 6),
            })
            .collect();

        let views = self
            .fetch(
                &format!(
                    "SELECT s.name, v.name FROM {d}.sys.views v JOIN {d}.sys.schemas s ON s.schema_id = v.schema_id \
                     WHERE v.is_ms_shipped = 0 ORDER BY s.name, v.name"
                ),
                &[],
            )
            .await?
            .iter()
            .map(|r| display_name(&s(r, 0), &s(r, 1)))
            .collect();

        let routines = self
            .fetch(
                &format!(
                    "SELECT s.name, o.name, o.type, COALESCE(rt.name, N''), \
                     COALESCE(CAST((SELECT TOP 1 ep.value FROM {d}.sys.extended_properties ep WHERE ep.class = 1 \
                          AND ep.major_id = o.object_id AND ep.minor_id = 0 AND ep.name = N'MS_Description') AS NVARCHAR(4000)), N'') \
                     FROM {d}.sys.objects o JOIN {d}.sys.schemas s ON s.schema_id = o.schema_id \
                     LEFT JOIN {d}.sys.parameters p ON p.object_id = o.object_id AND p.parameter_id = 0 \
                     LEFT JOIN {d}.sys.types rt ON rt.user_type_id = p.user_type_id \
                     WHERE o.is_ms_shipped = 0 AND o.type IN ('P', 'PC', 'FN', 'IF', 'TF', 'FS', 'FT') \
                     ORDER BY s.name, o.name"
                ),
                &[],
            )
            .await?;
        let mut procedures = Vec::new();
        let mut functions = Vec::new();
        for r in &routines {
            let ty = s(r, 2);
            let ty = ty.trim();
            let info = RoutineInfo {
                name: display_name(&s(r, 0), &s(r, 1)),
                returns: if matches!(ty, "IF" | "TF" | "FT") { "table".to_string() } else { s(r, 3) },
                definer: String::new(),
                comment: s(r, 4),
            };
            if matches!(ty, "P" | "PC") {
                procedures.push(info);
            } else {
                functions.push(info);
            }
        }

        let trig_rows = self
            .fetch(
                &format!(
                    "SELECT s.name, tr.name, ps.name, po.name, tr.is_instead_of_trigger, te.type_desc \
                     FROM {d}.sys.triggers tr \
                     JOIN {d}.sys.objects tro ON tro.object_id = tr.object_id \
                     JOIN {d}.sys.schemas s ON s.schema_id = tro.schema_id \
                     JOIN {d}.sys.objects po ON po.object_id = tr.parent_id \
                     JOIN {d}.sys.schemas ps ON ps.schema_id = po.schema_id \
                     LEFT JOIN {d}.sys.trigger_events te ON te.object_id = tr.object_id \
                     WHERE tr.parent_class = 1 AND tr.is_ms_shipped = 0 ORDER BY s.name, tr.name, te.type"
                ),
                &[],
            )
            .await?;
        let mut triggers: Vec<TriggerInfo> = Vec::new();
        for r in &trig_rows {
            let name = display_name(&s(r, 0), &s(r, 1));
            let event = s(r, 5);
            if let Some(t) = triggers.last_mut().filter(|t| t.name == name) {
                if !event.is_empty() {
                    t.event.push_str(", ");
                    t.event.push_str(&event);
                }
            } else {
                triggers.push(TriggerInfo {
                    name,
                    table: display_name(&s(r, 2), &s(r, 3)),
                    timing: if flag(r, 4) { "INSTEAD OF" } else { "AFTER" }.to_string(),
                    event,
                });
            }
        }

        Ok(DbObjects { tables, views, procedures, functions, triggers, events: Vec::new(), ..Default::default() })
    }

    pub async fn columns(&mut self, db: &str, table: &str) -> Result<Vec<ColumnInfo>> {
        let (sch, t) = split_obj(table);
        let rows = self.fetch(&columns_sql(&qi(db), true), &[Param::Text(sch), Param::Text(t)]).await?;
        Ok(rows.iter().map(|r| column_from_row(r)).collect())
    }

    pub async fn all_columns(&mut self, db: &str) -> Result<BTreeMap<String, Vec<ColumnInfo>>> {
        let rows = self.fetch(&columns_sql(&qi(db), false), &[]).await?;
        let mut map: BTreeMap<String, Vec<ColumnInfo>> = BTreeMap::new();
        for r in &rows {
            map.entry(display_name(&s(r, 0), &s(r, 1))).or_default().push(column_from_row(r));
        }
        Ok(map)
    }

    pub async fn indexes(&mut self, db: &str, table: &str) -> Result<Vec<IndexInfo>> {
        let (sch, t) = split_obj(table);
        let rows = self.fetch(&index_sql(&qi(db), true), &[Param::Text(sch), Param::Text(t)]).await?;
        let mut map = group_indexes(&rows);
        Ok(map.remove(&display_name(&split_obj(table).0, &split_obj(table).1)).unwrap_or_default().into_iter().map(|(i, ..)| i).collect())
    }

    pub async fn foreign_keys(&mut self, db: &str, table: &str) -> Result<Vec<ForeignKeyInfo>> {
        let (sch, t) = split_obj(table);
        let rows = self.fetch(&fk_sql(&qi(db), true), &[Param::Text(sch), Param::Text(t)]).await?;
        Ok(group_fks(db, &rows))
    }

    pub async fn all_foreign_keys(&mut self, db: &str) -> Result<Vec<ForeignKeyInfo>> {
        let rows = self.fetch(&fk_sql(&qi(db), false), &[]).await?;
        Ok(group_fks(db, &rows))
    }

    pub async fn check_constraints(&mut self, db: &str, table: &str) -> Result<Vec<CheckInfo>> {
        let d = qi(db);
        let (sch, t) = split_obj(table);
        let rows = self
            .fetch(
                &format!(
                    "SELECT cc.name, cc.definition FROM {d}.sys.check_constraints cc \
                     JOIN {d}.sys.objects o ON o.object_id = cc.parent_object_id \
                     JOIN {d}.sys.schemas s ON s.schema_id = o.schema_id \
                     WHERE s.name = @P1 AND o.name = @P2 ORDER BY cc.name"
                ),
                &[Param::Text(sch), Param::Text(t)],
            )
            .await?;
        Ok(rows.iter().map(|r| CheckInfo { name: s(r, 0), clause: strip_outer_parens(&s(r, 1)) }).collect())
    }

    /// The DDL of an object. Tables are reconstructed from the catalog; views,
    /// procedures, functions and triggers return their stored definition.
    pub async fn show_create(&mut self, kind: ObjectKind, db: &str, name: &str) -> Result<String> {
        if kind == ObjectKind::Event {
            return Err(unsupported("events"));
        }
        let d = qi(db);
        let (sch, obj) = split_obj(name);
        if kind == ObjectKind::Table {
            let ty = self
                .fetch(
                    &format!(
                        "SELECT o.type FROM {d}.sys.objects o JOIN {d}.sys.schemas s ON s.schema_id = o.schema_id \
                         WHERE s.name = @P1 AND o.name = @P2 AND o.type IN ('U', 'V')"
                    ),
                    &[Param::Text(sch.clone()), Param::Text(obj.clone())],
                )
                .await?;
            return match ty.first().map(|r| s(r, 0)) {
                None => Err(Error::invalid(format!("TABLE {name} not found"))),
                Some(t) if t.trim() == "V" => self.module_definition(&d, "'V'", &sch, &obj, "VIEW", name).await,
                Some(_) => {
                    let design = self.table_design(db, name).await?;
                    Ok(create_table_statements(db, &design)?.join(";\n"))
                }
            };
        }
        let filter = module_type_filter(kind).unwrap_or("'U'");
        self.module_definition(&d, filter, &sch, &obj, kind.keyword(), name).await
    }

    async fn module_definition(&mut self, d: &str, types: &str, sch: &str, obj: &str, what: &str, name: &str) -> Result<String> {
        let rows = self
            .fetch(
                &format!(
                    "SELECT m.definition FROM {d}.sys.sql_modules m \
                     JOIN {d}.sys.objects o ON o.object_id = m.object_id \
                     JOIN {d}.sys.schemas s ON s.schema_id = o.schema_id \
                     WHERE s.name = @P1 AND o.name = @P2 AND o.type IN ({types})"
                ),
                &[Param::Text(sch.to_string()), Param::Text(obj.to_string())],
            )
            .await?;
        let r = rows.first().ok_or_else(|| Error::invalid(format!("{what} {name} not found")))?;
        opt(r, 0).ok_or_else(|| {
            Error::invalid(format!(
                "The server did not return the definition of {what} {name}: it is encrypted or you lack the privileges to view it"
            ))
        })
    }

    pub async fn primary_key(&mut self, db: &str, table: &str) -> Result<Vec<String>> {
        let ix = self.indexes(db, table).await?;
        if let Some(pk) = ix.iter().find(|i| i.is_primary()) {
            return Ok(pk.columns.iter().map(|c| c.name.clone()).collect());
        }
        // First unique index whose columns are all NOT NULL.
        let cols = self.columns(db, table).await?;
        for i in ix.iter().filter(|i| i.unique) {
            let all_not_null = i.columns.iter().all(|ic| cols.iter().find(|c| c.name == ic.name).map(|c| !c.nullable).unwrap_or(false));
            if all_not_null && !i.columns.is_empty() {
                return Ok(i.columns.iter().map(|c| c.name.clone()).collect());
            }
        }
        Ok(Vec::new())
    }

    pub async fn browse(&mut self, req: &BrowseRequest) -> Result<Page> {
        let key_columns = self.primary_key(&req.db, &req.table).await?;
        let (sql, params) = browse_select_sql(req, &key_columns);
        // The typed filter is SQL, and this server takes several statements.
        if self.link.profile.read_only && !is_batch_read_only(&sql) {
            return Err(Error::invalid("This connection is read-only: the filter may not change data"));
        }
        let mut result = self.query_set(&sql, &params, 0).await?;
        let (w, p) = browse_where(req);
        let count_sql = format!("SELECT COUNT_BIG(*) FROM {}{w}", qualified(&req.db, &req.table));
        let total = self.fetch(&count_sql, &p).await?.first().map(|r| u(r, 0)).unwrap_or(0);
        // Fill the editing metadata the grid needs.
        let cols = self.columns(&req.db, &req.table).await.unwrap_or_default();
        let (sch, tname) = split_obj(&req.table);
        for m in &mut result.columns {
            m.table = tname.clone();
            m.org_table = req.table.clone();
            m.schema = req.db.clone();
            m.org_name = m.name.clone();
            m.primary_key = key_columns.contains(&m.name);
            if let Some(c) = cols.iter().find(|c| c.name == m.name) {
                m.not_null = !c.nullable;
                m.auto_increment = c.is_auto_increment();
            }
        }
        let _ = sch;
        Ok(Page { result, total, key_columns })
    }

    /// Apply changes atomically. If any UPDATE/DELETE does not match exactly
    /// one row everything is rolled back.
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
        // Build everything first so that invalid input never opens a transaction.
        let columns = if whole_row { self.columns(db, table).await? } else { Vec::new() };
        let mut built = Vec::with_capacity(changes.len());
        for ch in changes {
            built.push(change_sql(db, table, ch, whole_row, &columns)?);
        }
        // With IMPLICIT_TRANSACTIONS on, BEGIN can count twice.
        let (begin, commit, rollback) = if nested {
            (
                "IF @@TRANCOUNT = 0 BEGIN BEGIN TRANSACTION; IF @@TRANCOUNT > 1 COMMIT TRANSACTION END; SAVE TRANSACTION sqlvanta_grid",
                None,
                "IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION sqlvanta_grid",
            )
        } else {
            ("BEGIN TRANSACTION", Some("COMMIT TRANSACTION"), "IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION")
        };
        self.exec(begin).await?;
        let mut report = ApplyReport::default();
        for (ch, (sql, params, _)) in changes.iter().zip(built) {
            let is_insert = matches!(ch, RowChange::Insert { .. });
            let full = if is_insert {
                format!("{sql}; SELECT CAST(SCOPE_IDENTITY() AS BIGINT), @@ROWCOUNT")
            } else {
                format!("{sql}; SELECT @@ROWCOUNT")
            };
            let rows = match self.fetch(&full, &params).await {
                Ok(r) => r,
                Err(e) => {
                    let _ = self.exec(rollback).await;
                    return Err(e);
                }
            };
            let r = rows.first().cloned().unwrap_or_default();
            if is_insert {
                report.inserted += u(&r, 1);
                report.insert_ids.push(match r.first() {
                    Some(Cell::Int(i)) if *i >= 0 => Some(*i as u64),
                    _ => None,
                });
            } else {
                let n = u(&r, 0);
                if n != 1 {
                    let _ = self.exec(rollback).await;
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
        if let Some(commit) = commit {
            self.exec(commit).await?;
        }
        Ok(report)
    }

    /// Text of the statements `apply_changes` would run, with values inlined
    /// for readability (never executed).
    pub fn preview_changes(&self, db: &str, table: &str, changes: &[RowChange], whole_row: bool, numeric: &[String]) -> String {
        preview_sql(db, table, changes, whole_row, numeric)
    }

    pub async fn use_database(&mut self, db: &str) -> Result<()> {
        self.exec(&format!("USE {}", qi(db))).await
    }

    pub async fn current_database(&mut self) -> Result<Option<String>> {
        let rows = self.fetch("SELECT DB_NAME()", &[]).await?;
        Ok(rows.first().and_then(|r| opt(r, 0)))
    }

    /// Estimated execution plan (`SET SHOWPLAN_ALL`) as a tabular result. The
    /// statement is not executed.
    pub async fn explain(&mut self, sql: &str) -> Result<ResultSet> {
        self.exec("SET SHOWPLAN_ALL ON").await?;
        let res = self.query_sets(sql, &[], 0).await;
        let off = self.exec("SET SHOWPLAN_ALL OFF").await;
        let mut sets = res?;
        off?;
        if sets.is_empty() {
            return Ok(ResultSet::default());
        }
        let mut first = sets.remove(0);
        for more in sets {
            if more.columns.len() == first.columns.len() {
                first.total_rows += more.total_rows;
                first.rows.extend(more.rows);
            }
        }
        Ok(first)
    }

    pub async fn explain_json(&mut self, sql: &str) -> Result<String> {
        let _ = sql;
        Err(unsupported("JSON execution plans"))
    }

    pub async fn processlist(&mut self) -> Result<ResultSet> {
        self.query_set(
            "SELECT CAST(s.session_id AS BIGINT) AS ID, s.login_name AS [USER], s.host_name AS HOST, \
             DB_NAME(COALESCE(r.database_id, s.database_id)) AS DB, COALESCE(r.command, N'Sleep') AS COMMAND, \
             CAST(COALESCE(r.total_elapsed_time / 1000, DATEDIFF(SECOND, s.last_request_end_time, GETDATE()), 0) AS BIGINT) AS TIME, \
             COALESCE(r.status, s.status) AS STATE, LEFT(t.text, 2000) AS INFO \
             FROM sys.dm_exec_sessions s \
             LEFT JOIN sys.dm_exec_requests r ON r.session_id = s.session_id \
             OUTER APPLY sys.dm_exec_sql_text(r.sql_handle) t \
             WHERE s.is_user_process = 1 ORDER BY TIME DESC",
            &[],
            0,
        )
        .await
    }

    /// `KILL <id>`. SQL Server cannot kill only the running statement, so
    /// `query_only` is ignored: the whole session ends.
    pub async fn kill(&mut self, id: u64, query_only: bool) -> Result<()> {
        let _ = query_only;
        let id = i32::try_from(id).map_err(|_| Error::invalid("Invalid session id"))?;
        self.exec(&format!("KILL {id}")).await
    }

    /// Server properties, then the settings in use from `sys.configurations`.
    pub async fn variables(&mut self) -> Result<Vec<(String, String)>> {
        const PROPERTIES: [&str; 10] = [
            "ServerName",
            "MachineName",
            "Edition",
            "ProductVersion",
            "ProductLevel",
            "Collation",
            "IsClustered",
            "IsHadrEnabled",
            "IsIntegratedSecurityOnly",
            "IsFullTextInstalled",
        ];
        let properties = PROPERTIES
            .iter()
            .enumerate()
            .map(|(i, p)| format!("SELECT {i} AS o, N'{p}' AS name, CAST(SERVERPROPERTY(N'{p}') AS nvarchar(256)) AS value"))
            .collect::<Vec<_>>()
            .join(" UNION ALL ");
        let sql = format!(
            "SELECT name, value FROM ({properties} UNION ALL \
             SELECT {}, name, CAST(value_in_use AS nvarchar(256)) FROM sys.configurations) AS v ORDER BY o, name",
            PROPERTIES.len()
        );
        let rows = self.fetch(&sql, &[]).await?;
        Ok(rows.iter().map(|r| (s(r, 0), s(r, 1))).collect())
    }

    /// A few server counters for dashboards, as `(name, value)`.
    /// Figures for the dashboard. The packet totals need no permission; the
    /// rest needs VIEW SERVER STATE and is left out, with a note, without it.
    pub async fn status(&mut self) -> Result<Vec<(String, String)>> {
        let mut out = Vec::new();
        // TDS packets read from and written to the network by the whole
        // server since it started. They are `int` there and can wrap. A server
        // that refuses the query (they are not listed for Azure SQL Database)
        // still shows the rest.
        let rows = match self.fetch("SELECT CAST(@@PACK_RECEIVED AS BIGINT), CAST(@@PACK_SENT AS BIGINT)", &[]).await {
            Err(Error::Server { .. }) => Vec::new(),
            other => other?,
        };
        if let Some(r) = rows.first() {
            out.push(("Packets_received".to_string(), s(r, 0)));
            out.push(("Packets_sent".to_string(), s(r, 1)));
        }
        let mut denied = false;
        let rows = self
            .state_rows(
                "SELECT CAST(DATEDIFF(SECOND, sqlserver_start_time, SYSDATETIME()) AS BIGINT), cpu_count, \
                 CAST(physical_memory_kb / 1024 AS BIGINT) FROM sys.dm_os_sys_info",
                &mut denied,
            )
            .await?;
        if let Some(r) = rows.first() {
            out.push(("Uptime".to_string(), s(r, 0)));
            out.push(("Cpu_count".to_string(), s(r, 1)));
            out.push(("Physical_memory_mb".to_string(), s(r, 2)));
        }
        // Without the permission the session views only show the caller.
        let rows = self
            .state_rows(
                "SELECT (SELECT COUNT(*) FROM sys.dm_exec_connections), \
                 (SELECT COUNT(*) FROM sys.dm_exec_sessions WHERE is_user_process = 1), \
                 (SELECT COUNT(*) FROM sys.dm_exec_requests WHERE session_id > 50)",
                &mut denied,
            )
            .await?;
        if let Some(r) = rows.first() {
            out.push(("Connections".to_string(), s(r, 0)));
            out.push(("User_sessions".to_string(), s(r, 1)));
            out.push(("Running_requests".to_string(), s(r, 2)));
        }
        let rows = self
            .state_rows(
                "SELECT RTRIM(counter_name), MAX(cntr_value) FROM sys.dm_os_performance_counters \
                 WHERE counter_name IN (N'User Connections', N'Batch Requests/sec', N'Transactions/sec', \
                 N'Page life expectancy', N'Buffer cache hit ratio', N'Buffer cache hit ratio base', \
                 N'Total Server Memory (KB)', N'Target Server Memory (KB)', N'SQL Compilations/sec', \
                 N'Lock Waits/sec', N'Processes blocked') \
                 GROUP BY RTRIM(counter_name) ORDER BY RTRIM(counter_name)",
                &mut denied,
            )
            .await?;
        for r in &rows {
            out.push((s(r, 0), s(r, 1)));
        }
        if denied {
            out.push((crate::dashboard::NOTE.to_string(), "Some figures need the VIEW SERVER STATE permission.".to_string()));
        }
        Ok(out)
    }

    /// Rows of a server state view, or none (noted in `denied`) when the login
    /// may not read it.
    async fn state_rows(&mut self, sql: &str, denied: &mut bool) -> Result<Vec<Vec<Cell>>> {
        match self.fetch(sql, &[]).await {
            Err(Error::Server { code: 229 | 297 | 300, .. }) => {
                *denied = true;
                Ok(Vec::new())
            }
            other => other,
        }
    }

    /// The design of an existing table for the designer.
    pub async fn table_design(&mut self, db: &str, table: &str) -> Result<TableDesign> {
        let d = qi(db);
        let (sch, t) = split_obj(table);
        let sp = [Param::Text(sch.clone()), Param::Text(t.clone())];
        let cols = self.columns(db, table).await?;
        if cols.is_empty() {
            return Err(Error::invalid(format!("Table {table} not found")));
        }
        let db_collation = self
            .fetch("SELECT collation_name FROM sys.databases WHERE name = @P1", &[Param::Text(db.to_string())])
            .await?
            .first()
            .map(|r| s(r, 0))
            .unwrap_or_default();
        let idx_rows = self.fetch(&index_sql(&d, true), &sp).await?;
        let grouped = group_indexes(&idx_rows).remove(&display_name(&sch, &t)).unwrap_or_default();
        let fks = self.foreign_keys(db, table).await?;
        let checks = self.check_constraints(db, table).await?;
        let comment = self
            .fetch(
                &format!(
                    "SELECT CAST(ep.value AS NVARCHAR(4000)) FROM {d}.sys.extended_properties ep \
                     JOIN {d}.sys.objects o ON o.object_id = ep.major_id \
                     JOIN {d}.sys.schemas s ON s.schema_id = o.schema_id \
                     WHERE ep.class = 1 AND ep.minor_id = 0 AND ep.name = N'MS_Description' AND s.name = @P1 AND o.name = @P2"
                ),
                &sp,
            )
            .await?
            .first()
            .map(|r| s(r, 0))
            .unwrap_or_default();

        let columns = cols
            .iter()
            .map(|c| {
                let generated = c.is_generated();
                ColumnDef {
                    name: c.name.clone(),
                    data_type: c.column_type.clone(),
                    nullable: c.nullable,
                    default: if generated { DefaultValue::None } else { parse_default_ms(c.default.as_deref()) },
                    auto_increment: c.is_auto_increment(),
                    on_update: String::new(),
                    comment: c.comment.clone(),
                    collation: if c.collation.is_empty() || c.collation == db_collation { String::new() } else { c.collation.clone() },
                    generated: if generated { c.generation_expression.clone() } else { String::new() },
                    generated_stored: c.extra.contains("STORED"),
                    original_name: Some(c.name.clone()),
                }
            })
            .collect();

        // Only plain B-tree indexes are editable; other kinds are left alone.
        let indexes = grouped
            .into_iter()
            .filter(|(i, ..)| {
                let ty = i.index_type.to_ascii_uppercase();
                ty == "CLUSTERED" || ty == "NONCLUSTERED" || ty == "HEAP"
            })
            .map(|(i, pk, uq_constraint, real)| IndexDef {
                name: real.clone(),
                kind: if pk {
                    IndexKind::Primary
                } else if i.unique {
                    IndexKind::Unique
                } else {
                    IndexKind::Index
                },
                parts: i.columns.iter().map(|c| IndexPart { column: c.name.clone(), length: None, descending: c.descending }).collect(),
                comment: if uq_constraint { UQ_MARKER.to_string() } else { String::new() },
                original_name: Some(real),
            })
            .collect();

        Ok(TableDesign {
            name: table.to_string(),
            engine: String::new(),
            collation: String::new(),
            comment,
            columns,
            indexes,
            foreign_keys: fks.iter().map(|f| ForeignKeyDef::from_info(f, db)).collect(),
            checks: checks
                .iter()
                .map(|c| CheckDef { name: c.name.clone(), clause: c.clause.clone(), original_name: Some(c.name.clone()) })
                .collect(),
            original_name: Some(table.to_string()),
            options: Default::default(),
        })
    }

    /// `CREATE TABLE` (+ `CREATE INDEX`) or `ALTER TABLE` statements for the
    /// designer. See the module docs for what the designer cannot change.
    pub fn design_sql(&self, db: &str, old: Option<&TableDesign>, new: &TableDesign) -> Result<Vec<String>> {
        design_statements(db, old, new)
    }
}

// ---------------------------------------------------------------------------
// Data browsing and editing
// ---------------------------------------------------------------------------

/// Escape `%`, `_`, `[` and the escape character `\` for `LIKE ... ESCAPE '\'`.
fn like_escape(v: &str) -> String {
    let mut o = String::with_capacity(v.len());
    for c in v.chars() {
        if matches!(c, '%' | '_' | '[' | '\\') {
            o.push('\\');
        }
        o.push(c);
    }
    o
}

/// ` WHERE ...` (or empty) and its parameters for a browse request.
fn browse_where(req: &BrowseRequest) -> (String, Vec<Param>) {
    let mut conds = Vec::new();
    let mut params: Vec<Param> = Vec::new();
    let mut any = Vec::new();
    let all = req.filters.iter().map(|f| (f, false)).chain(req.any.iter().map(|f| (f, true)));
    for (Filter { column, op, value }, or) in all {
        if column.is_empty() {
            continue;
        }
        let c = qi(column);
        let n = params.len() + 1;
        let cond = match op {
            FilterOp::Contains => {
                params.push(Param::Text(format!("%{}%", like_escape(value))));
                format!("{c} LIKE @P{n} ESCAPE '\\'")
            }
            FilterOp::StartsWith => {
                params.push(Param::Text(format!("{}%", like_escape(value))));
                format!("{c} LIKE @P{n} ESCAPE '\\'")
            }
            FilterOp::EndsWith => {
                params.push(Param::Text(format!("%{}", like_escape(value))));
                format!("{c} LIKE @P{n} ESCAPE '\\'")
            }
            FilterOp::IsNull => format!("{c} IS NULL"),
            FilterOp::IsNotNull => format!("{c} IS NOT NULL"),
            other => {
                params.push(Param::Text(value.clone()));
                let sym = match other {
                    FilterOp::Equals => "=",
                    FilterOp::NotEquals => "<>",
                    FilterOp::Greater => ">",
                    FilterOp::GreaterEq => ">=",
                    FilterOp::Less => "<",
                    _ => "<=",
                };
                format!("{c} {sym} @P{n}")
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
    if conds.is_empty() {
        (String::new(), params)
    } else {
        (format!(" WHERE {}", conds.join(" AND ")), params)
    }
}

/// The page query. `OFFSET/FETCH` needs an `ORDER BY`: the requested order,
/// then the key columns (for stable paging), else `(SELECT NULL)`.
fn browse_select_sql(req: &BrowseRequest, key_columns: &[String]) -> (String, Vec<Param>) {
    let (w, p) = browse_where(req);
    let mut sql = format!("SELECT * FROM {}{w}", qualified(&req.db, &req.table));
    let mut order: Vec<String> = Vec::new();
    for (col, desc) in &req.order_by {
        order.push(format!("{}{}", qi(col), if *desc { " DESC" } else { "" }));
    }
    for k in key_columns {
        if req.order_by.iter().all(|(c, _)| c != k) {
            order.push(qi(k));
        }
    }
    if req.limit > 0 {
        if order.is_empty() {
            order.push("(SELECT NULL)".to_string());
        }
        sql.push_str(&format!(" ORDER BY {} OFFSET {} ROWS FETCH NEXT {} ROWS ONLY", order.join(", "), req.offset, req.limit));
    } else if !order.is_empty() {
        sql.push_str(&format!(" ORDER BY {}", order.join(", ")));
    }
    (sql, p)
}

/// The SQL of a new value. `NULL` is written out: a NULL parameter is typed
/// `nvarchar`, which binary columns refuse.
fn value_sql(v: &Cell, param: impl FnOnce() -> usize) -> Result<String> {
    Ok(match v {
        Cell::Expr(e) => e.sql(Dialect::SqlServer)?,
        Cell::Null => "NULL".into(),
        _ => format!("@P{}", param()),
    })
}

/// SQL, parameters and the column name of each parameter (for previews).
/// `columns` are those of a table without a key (else empty). Strings are
/// compared byte for byte, as `=` follows the collation and ignores trailing
/// spaces; a `real` against a `real`, or the number read from it never matches.
fn change_sql(
    db: &str,
    table: &str,
    change: &RowChange,
    whole_row: bool,
    columns: &[ColumnInfo],
) -> Result<(String, Vec<Param>, Vec<String>)> {
    let t = qualified(db, table);
    let mut params: Vec<Param> = Vec::new();
    let mut names: Vec<String> = Vec::new();
    let mut add = |params: &mut Vec<Param>, name: &str, cell: &Cell| -> usize {
        params.push(Param::from_cell(cell));
        names.push(name.to_string());
        params.len()
    };
    fn where_of(
        key: &[(String, Cell)],
        columns: &[ColumnInfo],
        params: &mut Vec<Param>,
        add: &mut dyn FnMut(&mut Vec<Param>, &str, &Cell) -> usize,
    ) -> Result<String> {
        if key.is_empty() {
            return Err(Error::invalid("Cannot identify the row: no key values"));
        }
        let mut parts = Vec::new();
        for (c, v) in key {
            let q = qi(c);
            if v.is_null() {
                parts.push(format!("{q} IS NULL"));
            } else {
                let n = add(params, c, v);
                let data_type = columns.iter().find(|k| k.name == *c).map(|k| base_type(&k.data_type)).unwrap_or_default();
                parts.push(match data_type.as_str() {
                    "char" | "varchar" | "nchar" | "nvarchar" | "text" | "ntext" | "sysname" | "xml" => {
                        format!("CONVERT(varbinary(max), CONVERT(nvarchar(max), {q})) = CONVERT(varbinary(max), @P{n})")
                    }
                    "real" => format!("{q} = CAST(@P{n} AS real)"),
                    _ => format!("{q} = @P{n}"),
                });
            }
        }
        Ok(parts.join(" AND "))
    }
    let sql = match change {
        RowChange::Insert { values } => {
            if values.is_empty() {
                format!("INSERT INTO {t} DEFAULT VALUES")
            } else {
                let cols: Vec<String> = values.iter().map(|(c, _)| qi(c)).collect();
                let mut marks = Vec::new();
                for (c, v) in values {
                    marks.push(value_sql(v, || add(&mut params, c, v))?);
                }
                format!("INSERT INTO {t} ({}) VALUES ({})", cols.join(", "), marks.join(", "))
            }
        }
        RowChange::Update { key, set } => {
            if set.is_empty() {
                return Err(Error::invalid("Nothing to update"));
            }
            let mut assigns = Vec::new();
            for (c, v) in set {
                assigns.push(format!("{} = {}", qi(c), value_sql(v, || add(&mut params, c, v))?));
            }
            let w = where_of(key, columns, &mut params, &mut add)?;
            format!("UPDATE {}{t} SET {} WHERE {w}", if whole_row { "TOP (1) " } else { "" }, assigns.join(", "))
        }
        RowChange::Delete { key } => {
            let w = where_of(key, columns, &mut params, &mut add)?;
            format!("DELETE {}FROM {t} WHERE {w}", if whole_row { "TOP (1) " } else { "" })
        }
    };
    Ok((sql, params, names))
}

/// T-SQL literal of a value for previews and generated scripts.
fn ms_literal(p: &Param, numeric: bool) -> String {
    match p {
        Param::Null => "NULL".into(),
        Param::Int(i) => i.to_string(),
        Param::Float(f) => {
            if f.is_finite() {
                f.to_string()
            } else {
                "NULL".into()
            }
        }
        Param::Text(t) => {
            if numeric && looks_numeric(t) {
                t.clone()
            } else {
                nlit(t)
            }
        }
        Param::Bytes(b) => {
            if b.is_empty() {
                "0x".into()
            } else {
                let mut s = String::from("0x");
                for x in b {
                    s.push_str(&format!("{x:02X}"));
                }
                s
            }
        }
    }
}

/// Replace `@Pn` placeholders (outside `[...]` identifiers and string
/// literals) with the given literals.
fn inline_params(sql: &str, literals: &[String]) -> String {
    let b: Vec<char> = sql.chars().collect();
    let mut out = String::with_capacity(sql.len());
    let mut i = 0;
    let mut in_br = false;
    let mut in_str = false;
    while i < b.len() {
        let c = b[i];
        if in_br {
            if c == ']' {
                in_br = false;
            }
        } else if in_str {
            if c == '\'' {
                in_str = false;
            }
        } else if c == '[' {
            in_br = true;
        } else if c == '\'' {
            in_str = true;
        } else if c == '@' && b.get(i + 1) == Some(&'P') && b.get(i + 2).map(|d| d.is_ascii_digit()).unwrap_or(false) {
            let mut j = i + 2;
            let mut n = 0usize;
            while j < b.len() && b[j].is_ascii_digit() {
                n = n * 10 + b[j].to_digit(10).unwrap_or(0) as usize;
                j += 1;
            }
            if let Some(l) = literals.get(n.wrapping_sub(1)) {
                out.push_str(l);
                i = j;
                continue;
            }
        }
        out.push(c);
        i += 1;
    }
    out
}

fn preview_sql(db: &str, table: &str, changes: &[RowChange], whole_row: bool, numeric: &[String]) -> String {
    let mut out = String::new();
    for ch in changes {
        if let Ok((sql, params, names)) = change_sql(db, table, ch, whole_row, &[]) {
            let lits: Vec<String> = params.iter().zip(&names).map(|(p, n)| ms_literal(p, numeric.contains(n))).collect();
            out.push_str(&inline_params(&sql, &lits));
            out.push_str(";\n");
        }
    }
    out
}

// ---------------------------------------------------------------------------
// DDL generation
// ---------------------------------------------------------------------------

/// Marker kept in `IndexDef::comment` for unique indexes that are UNIQUE
/// constraints (dropped with `DROP CONSTRAINT`, created inline).
const UQ_MARKER: &str = "UNIQUE CONSTRAINT";

fn table_part(table: &str) -> String {
    split_obj(table).1
}

fn check_names(t: &TableDesign) -> Result<()> {
    let (sch, name) = split_obj(&t.name);
    validate_ident(&sch).map_err(|e| Error::invalid(format!("Schema name: {e}")))?;
    validate_ident(&name).map_err(|e| Error::invalid(format!("Table name: {e}")))?;
    Ok(())
}

fn validate_design(t: &TableDesign) -> Result<()> {
    check_names(t)?;
    if t.columns.is_empty() {
        return Err(Error::invalid("A table needs at least one column"));
    }
    let mut seen = std::collections::HashSet::new();
    for c in &t.columns {
        validate_ident(&c.name).map_err(|e| Error::invalid(format!("Column '{}': {e}", c.name)))?;
        if c.generated.trim().is_empty() {
            validate_data_type(&c.data_type).map_err(|e| Error::invalid(format!("Column '{}': {e}", c.name)))?;
        }
        if !seen.insert(c.name.to_lowercase()) {
            return Err(Error::invalid(format!("Duplicate column name '{}'", c.name)));
        }
    }
    if t.indexes.iter().filter(|i| i.kind == IndexKind::Primary).count() > 1 {
        return Err(Error::invalid("A table can have only one primary key"));
    }
    for ix in &t.indexes {
        for p in &ix.parts {
            if p.column.is_empty() || !t.columns.iter().any(|c| c.name == p.column) {
                return Err(Error::invalid(format!("Index '{}' uses unknown column '{}'", ix.name, p.column)));
            }
        }
    }
    if t.columns.iter().filter(|c| c.auto_increment).count() > 1 {
        return Err(Error::invalid("A table can have only one IDENTITY column"));
    }
    Ok(())
}

fn default_clause(d: &DefaultValue) -> Option<String> {
    match d {
        DefaultValue::None => None,
        DefaultValue::Null => Some("NULL".to_string()),
        DefaultValue::Literal(v) => Some(if looks_numeric(v) { v.clone() } else { nlit(v) }),
        DefaultValue::Expression(e) => {
            let t = strip_outer_parens(e);
            Some(format!("({t})"))
        }
    }
}

fn default_name(table: &str, col: &str) -> String {
    let n = format!("DF_{}_{}", table_part(table), col);
    n.chars().take(128).collect()
}

fn pk_name(table: &str, ix: &IndexDef) -> String {
    if ix.name.is_empty() || ix.name == "PRIMARY" {
        format!("PK_{}", table_part(table)).chars().take(128).collect()
    } else {
        ix.name.clone()
    }
}

/// `[col] <definition>` as used in CREATE TABLE and ADD.
fn column_clause(table: &str, c: &ColumnDef) -> Result<String> {
    if !c.generated.trim().is_empty() {
        let mut s = format!("{} AS ({})", qi(&c.name), strip_outer_parens(c.generated.trim()));
        if c.generated_stored {
            s.push_str(" PERSISTED");
        }
        if !c.nullable {
            s.push_str(" NOT NULL");
        }
        return Ok(s);
    }
    let mut s = format!("{} {}", qi(&c.name), c.data_type.trim());
    if !c.collation.trim().is_empty() {
        if !c.collation.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_') {
            return Err(Error::invalid(format!("Invalid collation '{}'", c.collation)));
        }
        s.push_str(&format!(" COLLATE {}", c.collation.trim()));
    }
    if c.auto_increment {
        s.push_str(" IDENTITY(1,1)");
    }
    s.push_str(if c.nullable { " NULL" } else { " NOT NULL" });
    if let Some(d) = default_clause(&c.default) {
        s.push_str(&format!(" CONSTRAINT {} DEFAULT {d}", qi(&default_name(table, &c.name))));
    }
    Ok(s)
}

fn index_parts_sql(ix: &IndexDef) -> Result<String> {
    if ix.parts.is_empty() {
        return Err(Error::invalid(format!("Index '{}' has no columns", ix.name)));
    }
    Ok(ix.parts.iter().map(|p| format!("{}{}", qi(&p.column), if p.descending { " DESC" } else { "" })).collect::<Vec<_>>().join(", "))
}

fn is_unique_constraint(ix: &IndexDef) -> bool {
    ix.kind == IndexKind::Unique && ix.comment == UQ_MARKER
}

/// Inline constraint clause for PK / UNIQUE constraints (None for indexes).
fn constraint_clause(table: &str, ix: &IndexDef) -> Result<Option<String>> {
    let parts = index_parts_sql(ix)?;
    Ok(match ix.kind {
        IndexKind::Primary => Some(format!("CONSTRAINT {} PRIMARY KEY ({parts})", qi(&pk_name(table, ix)))),
        IndexKind::Unique if is_unique_constraint(ix) => {
            validate_ident(&ix.name).map_err(|e| Error::invalid(format!("Index name: {e}")))?;
            Some(format!("CONSTRAINT {} UNIQUE ({parts})", qi(&ix.name)))
        }
        _ => None,
    })
}

fn create_index_sql(db: &str, table: &str, ix: &IndexDef) -> Result<String> {
    validate_ident(&ix.name).map_err(|e| Error::invalid(format!("Index name: {e}")))?;
    match ix.kind {
        IndexKind::Fulltext => return Err(unsupported("creating full-text indexes in the designer")),
        IndexKind::Spatial => return Err(unsupported("creating spatial indexes in the designer")),
        _ => {}
    }
    Ok(format!(
        "CREATE {}INDEX {} ON {} ({})",
        if ix.kind == IndexKind::Unique { "UNIQUE " } else { "" },
        qi(&ix.name),
        qualified(db, table),
        index_parts_sql(ix)?
    ))
}

fn fk_action_sql(a: &str) -> Result<Option<&'static str>> {
    let t = a.trim().to_ascii_uppercase();
    Ok(match t.as_str() {
        "" | "RESTRICT" | "NO ACTION" => None,
        "CASCADE" => Some("CASCADE"),
        "SET NULL" => Some("SET NULL"),
        "SET DEFAULT" => Some("SET DEFAULT"),
        other => return Err(Error::invalid(format!("Invalid foreign key action '{other}'"))),
    })
}

fn fk_clause(db: &str, f: &ForeignKeyDef) -> Result<String> {
    if f.columns.is_empty() || f.columns.len() != f.ref_columns.len() {
        return Err(Error::invalid(format!("Foreign key '{}' must have the same number of local and referenced columns", f.name)));
    }
    if f.ref_table.is_empty() {
        return Err(Error::invalid(format!("Foreign key '{}' needs a referenced table", f.name)));
    }
    if !f.ref_schema.is_empty() && f.ref_schema != db {
        return Err(unsupported("foreign keys that reference another database"));
    }
    let cols = |v: &[String]| v.iter().map(|c| qi(c)).collect::<Vec<_>>().join(", ");
    let mut s = String::new();
    if !f.name.is_empty() {
        validate_ident(&f.name).map_err(|e| Error::invalid(format!("Foreign key name: {e}")))?;
        s.push_str(&format!("CONSTRAINT {} ", qi(&f.name)));
    }
    s.push_str(&format!("FOREIGN KEY ({}) REFERENCES {} ({})", cols(&f.columns), qualified(db, &f.ref_table), cols(&f.ref_columns)));
    if let Some(a) = fk_action_sql(&f.on_delete)? {
        s.push_str(&format!(" ON DELETE {a}"));
    }
    if let Some(a) = fk_action_sql(&f.on_update)? {
        s.push_str(&format!(" ON UPDATE {a}"));
    }
    Ok(s)
}

fn check_clause(c: &CheckDef) -> Result<String> {
    if c.clause.trim().is_empty() {
        return Err(Error::invalid("CHECK constraint expression is empty"));
    }
    let mut s = String::new();
    if !c.name.is_empty() {
        validate_ident(&c.name).map_err(|e| Error::invalid(format!("Check name: {e}")))?;
        s.push_str(&format!("CONSTRAINT {} ", qi(&c.name)));
    }
    s.push_str(&format!("CHECK ({})", c.clause.trim()));
    Ok(s)
}

/// `CREATE TABLE` followed by one `CREATE INDEX` per non-constraint index.
fn create_table_statements(db: &str, t: &TableDesign) -> Result<Vec<String>> {
    validate_design(t)?;
    let mut lines = Vec::new();
    for c in &t.columns {
        lines.push(format!("  {}", column_clause(&t.name, c)?));
    }
    let mut extra = Vec::new();
    for ix in &t.indexes {
        match constraint_clause(&t.name, ix)? {
            Some(cl) => lines.push(format!("  {cl}")),
            None => extra.push(create_index_sql(db, &t.name, ix)?),
        }
    }
    for f in &t.foreign_keys {
        lines.push(format!("  {}", fk_clause(db, f)?));
    }
    for c in &t.checks {
        lines.push(format!("  {}", check_clause(c)?));
    }
    let mut out = vec![format!("CREATE TABLE {} (\n{}\n)", qualified(db, &t.name), lines.join(",\n"))];
    out.extend(extra);
    Ok(out)
}

fn alter_prefix(db: &str, table: &str) -> String {
    format!("ALTER TABLE {}", qualified(db, table))
}

/// Statement dropping the default constraint of a column whatever its name.
fn drop_default_sql(db: &str, table: &str, column: &str) -> String {
    let inner = "DECLARE @c sysname = (SELECT dc.name FROM sys.default_constraints dc \
         JOIN sys.columns c ON c.default_object_id = dc.object_id \
         WHERE dc.parent_object_id = OBJECT_ID(@t) AND c.name = @col); \
         IF @c IS NOT NULL BEGIN DECLARE @sql nvarchar(max) = N'ALTER TABLE ' + @t + N' DROP CONSTRAINT ' + QUOTENAME(@c); EXEC(@sql); END";
    format!(
        "EXEC {}.sys.sp_executesql N'{}', N'@t nvarchar(776), @col sysname', @t = {}, @col = {}",
        qi(db),
        inner.replace('\'', "''"),
        nlit(&schema_table(table)),
        nlit(column)
    )
}

fn norm_type(t: &str) -> String {
    t.split_whitespace().collect::<String>().to_ascii_lowercase()
}

fn norm_expr(e: &str) -> String {
    strip_outer_parens(e).split_whitespace().collect::<Vec<_>>().join(" ").to_ascii_lowercase()
}

fn norm_default(d: &DefaultValue) -> DefaultValue {
    match d {
        DefaultValue::Expression(e) => DefaultValue::Expression(norm_expr(e)),
        other => other.clone(),
    }
}

/// Type, nullability, collation or computed expression changed.
fn column_changed(o: &ColumnDef, n: &ColumnDef) -> bool {
    norm_type(&o.data_type) != norm_type(&n.data_type)
        || o.nullable != n.nullable
        || (!o.collation.is_empty() && !n.collation.is_empty() && o.collation != n.collation)
        || (o.collation.is_empty() != n.collation.is_empty())
}

fn index_same(o: &IndexDef, n: &IndexDef) -> bool {
    o.kind == n.kind
        && o.parts == n.parts
        && (o.kind == IndexKind::Primary || o.name == n.name)
        && is_unique_constraint(o) == is_unique_constraint(n)
}

fn fk_same(o: &ForeignKeyDef, n: &ForeignKeyDef) -> bool {
    let act = |a: &str| match a.trim().to_ascii_uppercase().as_str() {
        "" | "RESTRICT" | "NO ACTION" => "NO ACTION".to_string(),
        x => x.to_string(),
    };
    o.name == n.name
        && o.columns == n.columns
        && o.ref_table == n.ref_table
        && o.ref_columns == n.ref_columns
        && act(&o.on_delete) == act(&n.on_delete)
        && act(&o.on_update) == act(&n.on_update)
}

fn drop_index_sql(db: &str, table: &str, ix: &IndexDef) -> String {
    if ix.kind == IndexKind::Primary {
        format!("{} DROP CONSTRAINT {}", alter_prefix(db, table), qi(&pk_name(table, ix)))
    } else if is_unique_constraint(ix) {
        format!("{} DROP CONSTRAINT {}", alter_prefix(db, table), qi(&ix.name))
    } else {
        format!("DROP INDEX {} ON {}", qi(&ix.name), qualified(db, table))
    }
}

fn add_index_sql(db: &str, table: &str, ix: &IndexDef) -> Result<String> {
    match constraint_clause(table, ix)? {
        Some(cl) => Ok(format!("{} ADD {cl}", alter_prefix(db, table))),
        None => create_index_sql(db, table, ix),
    }
}

/// Statements turning `old` into `new` (or creating `new` when `old` is None).
fn design_statements(db: &str, old: Option<&TableDesign>, new: &TableDesign) -> Result<Vec<String>> {
    let Some(old) = old else {
        return create_table_statements(db, new);
    };
    validate_design(new)?;
    let mut stmts: Vec<String> = Vec::new();
    let old_table = old.name.clone();

    // Match columns by original name.
    let new_for_old = |o: &ColumnDef| new.columns.iter().find(|n| n.original_name.as_deref() == Some(o.name.as_str()));
    let dropped: Vec<&ColumnDef> = old.columns.iter().filter(|o| new_for_old(o).is_none()).collect();
    let added: Vec<&ColumnDef> = new
        .columns
        .iter()
        .filter(|n| n.original_name.as_ref().map(|o| !old.columns.iter().any(|c| &c.name == o)).unwrap_or(true))
        .collect();

    // Columns that need their dependents (indexes, defaults, foreign keys)
    // dropped first: retyped or removed ones.
    let mut retyped: Vec<&ColumnDef> = Vec::new();
    let mut altered: Vec<(&ColumnDef, &ColumnDef)> = Vec::new(); // (old, new)
    let mut recreated: Vec<(&ColumnDef, &ColumnDef)> = Vec::new(); // computed columns
    for o in &old.columns {
        let Some(n) = new_for_old(o) else { continue };
        let o_gen = !o.generated.trim().is_empty();
        let n_gen = !n.generated.trim().is_empty();
        if o_gen != n_gen || (o_gen && (norm_expr(&o.generated) != norm_expr(&n.generated) || o.generated_stored != n.generated_stored)) {
            recreated.push((o, n));
            continue;
        }
        if o.auto_increment != n.auto_increment {
            return Err(Error::invalid(format!(
                "SQL Server cannot add or remove IDENTITY on existing column '{}'. Create a new column or table instead.",
                o.name
            )));
        }
        if !o_gen && column_changed(o, n) {
            altered.push((o, n));
            retyped.push(o);
        }
    }
    let touched: Vec<&str> = dropped
        .iter()
        .map(|c| c.name.as_str())
        .chain(retyped.iter().map(|c| c.name.as_str()))
        .chain(recreated.iter().map(|(o, _)| o.name.as_str()))
        .collect();

    // Foreign keys to drop (removed, changed, or on a touched column).
    let mut drop_fk: Vec<&ForeignKeyDef> = Vec::new();
    let mut add_fk: Vec<&ForeignKeyDef> = Vec::new();
    for ofk in &old.foreign_keys {
        let kept = new.foreign_keys.iter().find(|n| n.original_name.as_deref() == Some(ofk.name.as_str()));
        let touches = ofk.columns.iter().any(|c| touched.contains(&c.as_str()));
        match kept {
            Some(n) if fk_same(ofk, n) && !touches => {}
            Some(n) => {
                drop_fk.push(ofk);
                add_fk.push(n);
            }
            None => drop_fk.push(ofk),
        }
    }
    for n in &new.foreign_keys {
        if n.original_name.as_ref().map(|o| !old.foreign_keys.iter().any(|f| &f.name == o)).unwrap_or(true) {
            add_fk.push(n);
        }
    }

    // Check constraints.
    let mut drop_ck: Vec<&CheckDef> = Vec::new();
    let mut add_ck: Vec<&CheckDef> = Vec::new();
    for oc in &old.checks {
        let kept = new.checks.iter().find(|n| n.original_name.as_deref() == Some(oc.name.as_str()));
        match kept {
            Some(n) if norm_expr(&n.clause) == norm_expr(&oc.clause) && n.name == oc.name => {}
            Some(n) => {
                drop_ck.push(oc);
                add_ck.push(n);
            }
            None => drop_ck.push(oc),
        }
    }
    for n in &new.checks {
        if n.original_name.as_ref().map(|o| !old.checks.iter().any(|c| &c.name == o)).unwrap_or(true) {
            add_ck.push(n);
        }
    }

    // Indexes.
    let mut drop_ix: Vec<&IndexDef> = Vec::new();
    let mut add_ix: Vec<&IndexDef> = Vec::new();
    for oix in &old.indexes {
        let kept = new.indexes.iter().find(|n| match (&n.original_name, oix.kind) {
            (Some(o), _) => o == &oix.name,
            (None, IndexKind::Primary) => n.kind == IndexKind::Primary,
            _ => false,
        });
        let touches = oix.parts.iter().any(|p| touched.contains(&p.column.as_str()));
        match kept {
            Some(n) if index_same(oix, n) && !touches => {}
            Some(n) => {
                drop_ix.push(oix);
                add_ix.push(n);
            }
            None => drop_ix.push(oix),
        }
    }
    for n in &new.indexes {
        let matched = old.indexes.iter().any(|o| match &n.original_name {
            Some(on) => on == &o.name,
            None => n.kind == IndexKind::Primary && o.kind == IndexKind::Primary,
        });
        if !matched {
            add_ix.push(n);
        }
    }

    // 1. Drop dependents.
    for f in &drop_fk {
        stmts.push(format!("{} DROP CONSTRAINT {}", alter_prefix(db, &old_table), qi(&f.name)));
    }
    for c in &drop_ck {
        stmts.push(format!("{} DROP CONSTRAINT {}", alter_prefix(db, &old_table), qi(&c.name)));
    }
    for ix in &drop_ix {
        stmts.push(drop_index_sql(db, &old_table, ix));
    }
    for (o, _) in &altered {
        stmts.push(drop_default_sql(db, &old_table, &o.name));
    }
    // Defaults whose value changed on columns that are not retyped.
    let mut readd_defaults: Vec<(&ColumnDef, &ColumnDef)> = altered.clone();
    for o in &old.columns {
        let Some(n) = new_for_old(o) else { continue };
        if altered.iter().any(|(a, _)| a.name == o.name) || recreated.iter().any(|(a, _)| a.name == o.name) {
            continue;
        }
        if norm_default(&o.default) != norm_default(&n.default) && n.generated.trim().is_empty() {
            stmts.push(drop_default_sql(db, &old_table, &o.name));
            readd_defaults.push((o, n));
        }
    }

    // 2. Drop columns (and recreated computed columns).
    for c in dropped.iter().map(|c| &**c).chain(recreated.iter().map(|(o, _)| *o)) {
        if c.generated.trim().is_empty() {
            stmts.push(drop_default_sql(db, &old_table, &c.name));
        }
        stmts.push(format!("{} DROP COLUMN {}", alter_prefix(db, &old_table), qi(&c.name)));
    }

    // 3. Rename the table, then columns.
    let mut table_name = old_table.clone();
    if new.name != old.name {
        let (osch, _) = split_obj(&old.name);
        let (nsch, nname) = split_obj(&new.name);
        if !osch.eq_ignore_ascii_case(&nsch) {
            return Err(unsupported("moving a table to another schema in the designer (use ALTER SCHEMA ... TRANSFER)"));
        }
        stmts.push(format!(
            "EXEC {}.sys.sp_rename N'{}', N'{}', N'OBJECT'",
            qi(db),
            schema_table(&old.name).replace('\'', "''"),
            nname.replace('\'', "''")
        ));
        table_name = new.name.clone();
    }
    for o in &old.columns {
        if let Some(n) = new_for_old(o) {
            if n.name != o.name {
                let (sch, t) = split_obj(&table_name);
                stmts.push(format!(
                    "EXEC {}.sys.sp_rename N'{}', N'{}', N'COLUMN'",
                    qi(db),
                    format!("{}.{}.{}", qi(&sch), qi(&t), qi(&o.name)).replace('\'', "''"),
                    n.name.replace('\'', "''")
                ));
            }
        }
    }

    // 4. Alter columns.
    for (_, n) in &altered {
        let ty = n.data_type.trim();
        let mut s = format!("{} ALTER COLUMN {} {ty}", alter_prefix(db, &table_name), qi(&n.name));
        if !n.collation.trim().is_empty() {
            if !n.collation.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                return Err(Error::invalid(format!("Invalid collation '{}'", n.collation)));
            }
            s.push_str(&format!(" COLLATE {}", n.collation.trim()));
        }
        s.push_str(if n.nullable { " NULL" } else { " NOT NULL" });
        stmts.push(s);
    }

    // 5. Add columns (including recreated computed ones).
    let to_add: Vec<&ColumnDef> = added.iter().copied().chain(recreated.iter().map(|(_, n)| *n)).collect();
    if !to_add.is_empty() {
        let defs = to_add.iter().map(|c| column_clause(&table_name, c)).collect::<Result<Vec<_>>>()?;
        stmts.push(format!("{} ADD {}", alter_prefix(db, &table_name), defs.join(", ")));
    }
    // Defaults re-added on existing columns.
    for (_, n) in &readd_defaults {
        if let Some(d) = default_clause(&n.default) {
            stmts.push(format!(
                "{} ADD CONSTRAINT {} DEFAULT {d} FOR {}",
                alter_prefix(db, &table_name),
                qi(&default_name(&table_name, &n.name)),
                qi(&n.name)
            ));
        }
    }

    // 6. Indexes and constraints.
    for ix in &add_ix {
        stmts.push(add_index_sql(db, &table_name, ix)?);
    }
    for f in &add_fk {
        stmts.push(format!("{} ADD {}", alter_prefix(db, &table_name), fk_clause(db, f)?));
    }
    for c in &add_ck {
        stmts.push(format!("{} ADD {}", alter_prefix(db, &table_name), check_clause(c)?));
    }
    Ok(stmts)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn col(name: &str, ty: &str) -> ColumnDef {
        ColumnDef { name: name.into(), data_type: ty.into(), nullable: true, original_name: Some(name.into()), ..Default::default() }
    }

    #[test]
    fn the_driver_does_not_end_long_queries() {
        let profile = ConnectionProfile { engine: EngineKind::SqlServer, host: "db".into(), ..Default::default() };
        let link = Link { profile, password: Zeroizing::new(String::new()) };
        let cfg = build_config(&link, "", Enc::TrustAll);
        assert_eq!((cfg.get_command_timeout(), cfg.get_handshake_timeout()), (None, None));
    }

    #[test]
    fn go_separator_detection() {
        assert_eq!(go_line("GO"), Some(1));
        assert_eq!(go_line("  go  "), Some(1));
        assert_eq!(go_line("Go 5"), Some(5));
        assert_eq!(go_line("GO -- done"), Some(1));
        assert_eq!(go_line("GO 5 6"), None);
        assert_eq!(go_line("GOTO x"), None);
        assert_eq!(go_line("SELECT 1 GO"), None);
        assert_eq!(go_line("GO;"), None);
    }

    #[test]
    fn splits_batches_on_go() {
        let script = "CREATE TABLE t (a INT)\nGO\n\nINSERT INTO t VALUES (1)\ngo 3\nSELECT * FROM t\n";
        let b = split_batches(script);
        assert_eq!(b.len(), 3);
        assert_eq!(b[0].sql, "CREATE TABLE t (a INT)");
        assert_eq!(b[0].line, 1);
        assert_eq!(b[0].count, 1);
        assert_eq!(b[1].sql, "INSERT INTO t VALUES (1)");
        assert_eq!(b[1].line, 4);
        assert_eq!(b[1].count, 3);
        assert_eq!(b[2].sql, "SELECT * FROM t");
        assert_eq!(&script[b[2].start..b[2].end], "SELECT * FROM t");
    }

    #[test]
    fn go_in_comments_and_strings_is_not_a_separator() {
        let script = "SELECT 'a\nGO\nb'\nGO\n/* x\nGO\n*/ SELECT 2";
        let b = split_batches(script);
        assert_eq!(b.len(), 2);
        assert!(b[0].sql.contains("GO"));
        assert!(b[1].sql.contains("SELECT 2"));
    }

    #[test]
    fn quotes_inside_identifiers_do_not_open_strings() {
        let b = split_batches("SELECT [a]] it's], \"o'k\"\nGO\nSELECT 2\nGO\n");
        assert_eq!(b.len(), 2);
    }

    #[test]
    fn empty_and_comment_only_batches_are_dropped() {
        assert!(split_batches("GO\nGO\n-- nothing\nGO\n/* c */").is_empty());
        assert_eq!(split_batches("SELECT 1").len(), 1);
    }

    #[test]
    fn quoting_and_names() {
        assert_eq!(qi("a]b"), "[a]]b]");
        assert_eq!(qualified("db", "sales.orders"), "[db].[sales].[orders]");
        assert_eq!(qualified("db", "orders"), "[db].[dbo].[orders]");
        assert_eq!(display_name("dbo", "t"), "t");
        assert_eq!(display_name("sales", "t"), "sales.t");
        assert_eq!(display_name("dbo", "a.b"), "dbo.a.b");
        assert_eq!(split_obj("dbo.a.b"), ("dbo".into(), "a.b".into()));
        assert_eq!(nlit("O'Brien"), "N'O''Brien'");
    }

    #[test]
    fn parens_and_defaults() {
        assert_eq!(strip_outer_parens("((0))"), "0");
        assert_eq!(strip_outer_parens("(getdate())"), "getdate()");
        assert_eq!(strip_outer_parens("([a]>(0))"), "[a]>(0)");
        assert_eq!(strip_outer_parens("(a)+(b)"), "(a)+(b)");
        assert_eq!(normalize_default("(N'abc')"), "'abc'");
        assert_eq!(normalize_default("((1))"), "1");
        assert_eq!(parse_default_ms(Some("'it''s'")), DefaultValue::Literal("it's".into()));
        assert_eq!(parse_default_ms(Some("0")), DefaultValue::Literal("0".into()));
        assert_eq!(parse_default_ms(Some("NULL")), DefaultValue::Null);
        assert_eq!(parse_default_ms(Some("sysutcdatetime()")), DefaultValue::Expression("sysutcdatetime()".into()));
        assert_eq!(parse_default_ms(Some("'a'+'b'")), DefaultValue::Expression("'a'+'b'".into()));
        assert_eq!(parse_default_ms(None), DefaultValue::None);
    }

    #[test]
    fn type_formatting() {
        assert_eq!(format_type("varchar", 50, 0, 0), "varchar(50)");
        assert_eq!(format_type("nvarchar", 200, 0, 0), "nvarchar(100)");
        assert_eq!(format_type("nvarchar", -1, 0, 0), "nvarchar(max)");
        assert_eq!(format_type("decimal", 9, 10, 2), "decimal(10,2)");
        assert_eq!(format_type("datetime2", 8, 27, 7), "datetime2(7)");
        assert_eq!(format_type("int", 4, 10, 0), "int");
    }

    #[test]
    fn numeric_formatting() {
        use tiberius::numeric::Numeric;
        assert_eq!(format_numeric(Numeric::new_with_scale(12345, 2)), "123.45");
        assert_eq!(format_numeric(Numeric::new_with_scale(-5, 2)), "-0.05");
        assert_eq!(format_numeric(Numeric::new_with_scale(7, 0)), "7");
        assert_eq!(format_numeric(Numeric::new_with_scale(5, 3)), "0.005");
    }

    #[test]
    fn where_clause_binds_values() {
        let req = BrowseRequest {
            db: "d".into(),
            table: "sales.t".into(),
            filters: vec![
                Filter { column: "name".into(), op: FilterOp::Contains, value: "50%_[x]".into() },
                Filter { column: "age".into(), op: FilterOp::GreaterEq, value: "18".into() },
                Filter { column: "deleted".into(), op: FilterOp::IsNull, value: String::new() },
            ],
            any: Vec::new(),
            raw_where: "x > 1".into(),
            order_by: vec![("id".into(), true)],
            limit: 100,
            offset: 200,
        };
        let (sql, p) = browse_select_sql(&req, &["id".to_string(), "k".to_string()]);
        assert_eq!(
            sql,
            "SELECT * FROM [d].[sales].[t] WHERE [name] LIKE @P1 ESCAPE '\\' AND [age] >= @P2 AND [deleted] IS NULL AND (x > 1) \
             ORDER BY [id] DESC, [k] OFFSET 200 ROWS FETCH NEXT 100 ROWS ONLY"
        );
        assert_eq!(p[0], Param::Text("%50\\%\\_\\[x]%".into()));
        assert_eq!(p[1], Param::Text("18".into()));
    }

    #[test]
    fn paging_without_order_uses_select_null() {
        let req = BrowseRequest { db: "d".into(), table: "t".into(), limit: 10, ..Default::default() };
        let (sql, p) = browse_select_sql(&req, &[]);
        assert_eq!(sql, "SELECT * FROM [d].[dbo].[t] ORDER BY (SELECT NULL) OFFSET 0 ROWS FETCH NEXT 10 ROWS ONLY");
        assert!(p.is_empty());
        let req = BrowseRequest { db: "d".into(), table: "t".into(), ..Default::default() };
        assert_eq!(browse_select_sql(&req, &[]).0, "SELECT * FROM [d].[dbo].[t]");
    }

    #[test]
    fn change_statements() {
        let (sql, p, names) = change_sql(
            "d",
            "t",
            &RowChange::Update {
                key: vec![("id".into(), Cell::Int(5)), ("n".into(), Cell::Null)],
                set: vec![("name".into(), Cell::Text("x".into()))],
            },
            true,
            &[],
        )
        .unwrap();
        assert_eq!(sql, "UPDATE TOP (1) [d].[dbo].[t] SET [name] = @P1 WHERE [id] = @P2 AND [n] IS NULL");
        assert_eq!(p.len(), 2);
        assert_eq!(names, vec!["name", "id"]);

        let (sql, ..) = change_sql("d", "t", &RowChange::Delete { key: vec![("a".into(), Cell::Int(1))] }, false, &[]).unwrap();
        assert_eq!(sql, "DELETE FROM [d].[dbo].[t] WHERE [a] = @P1");
        let (sql, ..) = change_sql("d", "t", &RowChange::Delete { key: vec![("a".into(), Cell::Int(1))] }, true, &[]).unwrap();
        assert_eq!(sql, "DELETE TOP (1) FROM [d].[dbo].[t] WHERE [a] = @P1");

        let (sql, p, _) = change_sql(
            "d",
            "t",
            &RowChange::Insert { values: vec![("a".into(), Cell::Text("1".into())), ("b]".into(), Cell::Null)] },
            false,
            &[],
        )
        .unwrap();
        assert_eq!(sql, "INSERT INTO [d].[dbo].[t] ([a], [b]]]) VALUES (@P1, NULL)");
        assert_eq!(p.len(), 1);
        let (sql, ..) = change_sql("d", "t", &RowChange::Insert { values: vec![] }, false, &[]).unwrap();
        assert_eq!(sql, "INSERT INTO [d].[dbo].[t] DEFAULT VALUES");
        assert!(change_sql("d", "t", &RowChange::Delete { key: vec![] }, false, &[]).is_err());
    }

    #[test]
    fn preview_inlines_literals() {
        let s = preview_sql(
            "d",
            "t",
            &[RowChange::Update {
                key: vec![("id".into(), Cell::Text("5".into()))],
                set: vec![("name".into(), Cell::Text("O'Brien @P1".into()))],
            }],
            false,
            &["id".to_string()],
        );
        assert_eq!(s, "UPDATE [d].[dbo].[t] SET [name] = N'O''Brien @P1' WHERE [id] = 5;\n");
    }

    #[test]
    fn create_table_sql_is_generated() {
        let mut id = col("id", "int");
        id.nullable = false;
        id.auto_increment = true;
        let mut name = col("name", "nvarchar(100)");
        name.nullable = false;
        name.default = DefaultValue::Literal("anon".into());
        let mut score = col("score", "decimal(10,2)");
        score.default = DefaultValue::Literal("0".into());
        let mut created = col("created", "datetime2(7)");
        created.default = DefaultValue::Expression("sysutcdatetime()".into());
        let mut total = col("total", "int");
        total.generated = "[score]*2".into();
        let design = TableDesign {
            name: "sales.items".into(),
            columns: vec![id, name, score, created, total],
            indexes: vec![
                IndexDef {
                    name: "PRIMARY".into(),
                    kind: IndexKind::Primary,
                    parts: vec![IndexPart { column: "id".into(), length: None, descending: false }],
                    ..Default::default()
                },
                IndexDef {
                    name: "ix_name".into(),
                    kind: IndexKind::Unique,
                    parts: vec![IndexPart { column: "name".into(), length: None, descending: true }],
                    ..Default::default()
                },
            ],
            foreign_keys: vec![],
            checks: vec![CheckDef { name: "ck_score".into(), clause: "[score] >= 0".into(), original_name: None }],
            ..Default::default()
        };
        let stmts = create_table_statements("d", &design).unwrap();
        assert_eq!(stmts.len(), 2);
        assert_eq!(
            stmts[0],
            "CREATE TABLE [d].[sales].[items] (\n  [id] int IDENTITY(1,1) NOT NULL,\n  \
             [name] nvarchar(100) NOT NULL CONSTRAINT [DF_items_name] DEFAULT N'anon',\n  \
             [score] decimal(10,2) NULL CONSTRAINT [DF_items_score] DEFAULT 0,\n  \
             [created] datetime2(7) NULL CONSTRAINT [DF_items_created] DEFAULT (sysutcdatetime()),\n  \
             [total] AS ([score]*2),\n  \
             CONSTRAINT [PK_items] PRIMARY KEY ([id]),\n  \
             CONSTRAINT [ck_score] CHECK ([score] >= 0)\n)"
        );
        assert_eq!(stmts[1], "CREATE UNIQUE INDEX [ix_name] ON [d].[sales].[items] ([name] DESC)");
    }

    #[test]
    fn design_validation() {
        let bad = TableDesign { name: "t".into(), columns: vec![col("a", "int; DROP TABLE x")], ..Default::default() };
        assert!(create_table_statements("d", &bad).is_err());
        let empty = TableDesign { name: "t".into(), ..Default::default() };
        assert!(create_table_statements("d", &empty).is_err());
        let dup = TableDesign { name: "t".into(), columns: vec![col("a", "int"), col("A", "int")], ..Default::default() };
        assert!(create_table_statements("d", &dup).is_err());
        let unknown = TableDesign {
            name: "t".into(),
            columns: vec![col("a", "int")],
            indexes: vec![IndexDef {
                name: "i".into(),
                parts: vec![IndexPart { column: "zz".into(), length: None, descending: false }],
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(create_table_statements("d", &unknown).is_err());
    }

    fn base_design() -> TableDesign {
        let mut id = col("id", "int");
        id.nullable = false;
        id.auto_increment = true;
        let mut name = col("name", "nvarchar(50)");
        name.default = DefaultValue::Literal("x".into());
        TableDesign {
            name: "t".into(),
            original_name: Some("t".into()),
            columns: vec![id, name, col("note", "nvarchar(max)")],
            indexes: vec![
                IndexDef {
                    name: "PK_t".into(),
                    kind: IndexKind::Primary,
                    parts: vec![IndexPart { column: "id".into(), length: None, descending: false }],
                    original_name: Some("PK_t".into()),
                    ..Default::default()
                },
                IndexDef {
                    name: "ix_name".into(),
                    kind: IndexKind::Index,
                    parts: vec![IndexPart { column: "name".into(), length: None, descending: false }],
                    original_name: Some("ix_name".into()),
                    ..Default::default()
                },
            ],
            ..Default::default()
        }
    }

    #[test]
    fn alter_without_changes_is_empty() {
        let d = base_design();
        assert!(design_statements("d", Some(&d), &d.clone()).unwrap().is_empty());
    }

    #[test]
    fn alter_add_rename_drop_columns() {
        let old = base_design();
        let mut new = old.clone();
        new.columns[2].name = "remark".into(); // rename note -> remark
        new.columns.push(col("extra", "int"));
        new.columns.remove(1); // drop name (and its index)
        new.indexes.remove(1);
        let stmts = design_statements("d", Some(&old), &new).unwrap();
        let joined = stmts.join("\n");
        assert!(joined.contains("DROP INDEX [ix_name] ON [d].[dbo].[t]"));
        assert!(joined.contains("ALTER TABLE [d].[dbo].[t] DROP COLUMN [name]"));
        assert!(joined.contains("sp_rename N'[dbo].[t].[note]', N'remark', N'COLUMN'"));
        assert!(joined.contains("ALTER TABLE [d].[dbo].[t] ADD [extra] int NULL"));
        // The index drop precedes the column drop; the rename precedes the add.
        let pos = |s: &str| joined.find(s).unwrap();
        assert!(pos("DROP INDEX") < pos("DROP COLUMN"));
    }

    #[test]
    fn alter_retype_recreates_dependents() {
        let old = base_design();
        let mut new = old.clone();
        new.columns[1].data_type = "nvarchar(200)".into();
        let stmts = design_statements("d", Some(&old), &new).unwrap();
        let joined = stmts.join("\n");
        assert!(joined.contains("DROP INDEX [ix_name]"));
        assert!(joined.contains("ALTER TABLE [d].[dbo].[t] ALTER COLUMN [name] nvarchar(200) NULL"));
        assert!(joined.contains("CREATE INDEX [ix_name] ON [d].[dbo].[t] ([name])"));
        assert!(joined.contains("sys.sp_executesql")); // default dropped by lookup
        assert!(joined.contains("ADD CONSTRAINT [DF_t_name] DEFAULT N'x' FOR [name]"));
    }

    #[test]
    fn alter_identity_toggle_is_rejected() {
        let old = base_design();
        let mut new = old.clone();
        new.columns[0].auto_increment = false;
        assert!(design_statements("d", Some(&old), &new).is_err());
    }

    #[test]
    fn alter_table_rename_and_schema_move() {
        let old = base_design();
        let mut new = old.clone();
        new.name = "t2".into();
        let s = design_statements("d", Some(&old), &new).unwrap();
        assert_eq!(s.len(), 1);
        assert!(s[0].contains("sp_rename N'[dbo].[t]', N't2', N'OBJECT'"));
        new.name = "other.t2".into();
        assert!(design_statements("d", Some(&old), &new).is_err());
    }

    #[test]
    fn foreign_key_clause() {
        let f = ForeignKeyDef {
            name: "fk_a".into(),
            columns: vec!["a".into()],
            ref_table: "s.p".into(),
            ref_columns: vec!["id".into()],
            on_delete: "CASCADE".into(),
            on_update: "RESTRICT".into(),
            ..Default::default()
        };
        assert_eq!(fk_clause("d", &f).unwrap(), "CONSTRAINT [fk_a] FOREIGN KEY ([a]) REFERENCES [d].[s].[p] ([id]) ON DELETE CASCADE");
        let other = ForeignKeyDef { ref_schema: "elsewhere".into(), ..f };
        assert!(fk_clause("d", &other).is_err());
    }

    #[test]
    fn read_only_and_rowcount_detection() {
        assert!(reports_rowcount("UPDATE t SET a = 1"));
        assert!(reports_rowcount("  /* x */ insert into t values (1)"));
        assert!(!reports_rowcount("CREATE TABLE t (a int)"));
        assert!(!reports_rowcount("USE master"));
    }

    #[test]
    fn ssl_mode_mapping() {
        assert!(encryption_for(SslMode::Disabled) == Enc::Off);
        assert!(encryption_for(SslMode::Preferred) == Enc::TrustAll);
        assert!(encryption_for(SslMode::Required) == Enc::TrustAll);
        assert!(encryption_for(SslMode::VerifyCa) == Enc::Verify);
        assert!(encryption_for(SslMode::VerifyIdentity) == Enc::Verify);
    }
}
