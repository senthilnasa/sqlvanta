//! Engine-independent access to every supported database.
//!
//! The UI and CLI only use [`Session`] and [`Connection`]. Each variant
//! dispatches to the engine's own module:
//!
//! | Engine              | Module                 | Driver          |
//! |---------------------|------------------------|-----------------|
//! | MySQL / MariaDB     | [`crate::db`]          | `mysql_async`   |
//! | PostgreSQL          | [`postgres`]           | `tokio-postgres`|
//! | Microsoft SQL Server| [`mssql`]              | `tiberius`      |
//! | SQLite              | [`sqlite`]             | `rusqlite`      |
//! | Oracle Database     | [`oracle`]             | `oracle` (ODPI) |
//!
//! All engines return the shared types from [`crate::db`] (`ResultSet`,
//! `StatementOutcome`, `meta::*`, `data::*`, `ddl::*`), so results, the
//! explorer tree, the grid and the designer look the same everywhere.
//!
//! "Database" in this API means the top level of the explorer tree:
//! a MySQL database, a PostgreSQL *schema* of the connected database, a SQL
//! Server database, or an SQLite attached database (`main`, ...).
//!
//! Operations an engine cannot do return [`Error::Unsupported`] and are
//! reported by [`Capabilities`] so the UI can disable them.

pub mod mssql;
pub mod oracle;
mod pg_gss;
pub mod postgres;
pub mod sqlite;

use crate::db::data::{ApplyReport, BrowseRequest, Page, RowChange};
use crate::db::ddl::TableDesign;
use crate::db::meta::{CheckInfo, ColumnInfo, DatabaseInfo, DbObjects, ForeignKeyInfo, IndexInfo, ObjectKind};
use crate::db::{CancelToken, ExecOptions, ResultSet, ServerInfo, StatementOutcome, TestReport};
use crate::profile::{ConnectionProfile, EngineKind};
use crate::{Error, Result};

/// What an engine supports. Used by the UI to enable or hide features.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// What the desktop app and CLI may offer for an engine. Flags reflect what
/// SQLvanta implements, not what the server could do.
pub struct Capabilities {
    pub multiple_databases: bool,
    pub create_database: bool,
    pub procedures: bool,
    pub functions: bool,
    pub triggers: bool,
    pub events: bool,
    pub users: bool,
    pub processlist: bool,
    pub table_designer: bool,
    pub backup: bool,
    pub schema_compare: bool,
    pub explain_json: bool,
    pub kill_query: bool,
}

impl Capabilities {
    pub fn for_engine(kind: EngineKind) -> Self {
        match kind {
            EngineKind::MySql => Capabilities {
                multiple_databases: true,
                create_database: true,
                procedures: true,
                functions: true,
                triggers: true,
                events: true,
                users: true,
                processlist: true,
                table_designer: true,
                backup: true,
                schema_compare: true,
                explain_json: true,
                kill_query: true,
            },
            EngineKind::Postgres => Capabilities {
                multiple_databases: true,
                create_database: true,
                procedures: true,
                functions: true,
                triggers: true,
                events: false,
                users: true,
                processlist: true,
                table_designer: true,
                backup: true,
                schema_compare: true,
                explain_json: true,
                kill_query: true,
            },
            EngineKind::SqlServer => Capabilities {
                multiple_databases: true,
                create_database: true,
                procedures: true,
                functions: true,
                triggers: true,
                events: false,
                users: true,
                processlist: true,
                table_designer: true,
                backup: true,
                schema_compare: true,
                explain_json: false,
                kill_query: true,
            },
            // Not SQL databases: they have their own tools (`crate::mongo`,
            // `crate::kv`), and none of these features.
            EngineKind::MongoDb | EngineKind::Redis => Capabilities {
                multiple_databases: true,
                create_database: false,
                procedures: false,
                functions: false,
                triggers: false,
                events: false,
                users: false,
                processlist: false,
                table_designer: false,
                backup: false,
                schema_compare: false,
                explain_json: false,
                kill_query: false,
            },
            EngineKind::Sqlite => Capabilities {
                multiple_databases: false,
                create_database: false,
                procedures: false,
                functions: false,
                triggers: true,
                events: false,
                users: false,
                processlist: false,
                table_designer: true,
                backup: true,
                schema_compare: true,
                explain_json: false,
                kill_query: false,
            },
            EngineKind::Oracle => Capabilities {
                multiple_databases: true,
                // A schema is a user: creating one is user management.
                create_database: false,
                procedures: true,
                functions: true,
                triggers: true,
                events: false,
                users: true,
                processlist: true,
                table_designer: true,
                backup: true,
                schema_compare: true,
                explain_json: true,
                kill_query: true,
            },
        }
    }
}

/// SQL dialect helpers for code that builds statements (UI templates, data
/// generator, query builder).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum Dialect {
    #[default]
    MySql,
    Postgres,
    SqlServer,
    Sqlite,
    Oracle,
}

impl Dialect {
    pub fn of(kind: EngineKind) -> Self {
        match kind {
            EngineKind::MySql => Dialect::MySql,
            EngineKind::Postgres => Dialect::Postgres,
            EngineKind::SqlServer => Dialect::SqlServer,
            EngineKind::Sqlite => Dialect::Sqlite,
            EngineKind::Oracle => Dialect::Oracle,
            // Never used: nothing builds SQL for these.
            EngineKind::MongoDb | EngineKind::Redis => Dialect::default(),
        }
    }

    pub fn quote_ident(self, name: &str) -> String {
        match self {
            Dialect::MySql => crate::sql::quote_ident(name),
            Dialect::Postgres | Dialect::Sqlite | Dialect::Oracle => format!("\"{}\"", name.replace('"', "\"\"")),
            Dialect::SqlServer => format!("[{}]", name.replace(']', "]]")),
        }
    }

    /// The statements of a script, split the way the engine reads it.
    pub fn split_statements(self, script: &str) -> Vec<crate::sql::splitter::Statement> {
        match self {
            Dialect::Oracle => oracle::split(script),
            Dialect::Postgres => postgres::split_pg(script)
                .into_iter()
                .map(|s| crate::sql::splitter::Statement { sql: s.sql, start: s.start, end: s.end, line: s.line })
                .collect(),
            Dialect::Sqlite => sqlite::split_sqlite(script),
            _ => crate::sql::split_statements(script),
        }
    }

    /// The statement at byte `cursor` of a script.
    pub fn statement_at(self, script: &str, cursor: usize) -> Option<crate::sql::splitter::Statement> {
        match self {
            Dialect::Oracle => oracle::statement_at(script, cursor),
            // A procedure or trigger body has semicolons of its own: its batch is one statement.
            Dialect::SqlServer => mssql::module_batch_at(script, cursor).or_else(|| crate::sql::splitter::statement_at(script, cursor)),
            // The one the cursor is in, or else the one before it.
            _ => {
                self.split_statements(script).into_iter().enumerate().take_while(|(i, s)| *i == 0 || s.start <= cursor).last().map(|x| x.1)
            }
        }
    }

    /// The name an object gets when it is created from typed or imported
    /// text: Oracle stores unquoted names in upper case, so a plain lower-case
    /// name is created that way. Names of existing objects stay as they are.
    pub fn new_name(self, name: &str) -> String {
        let plain = name.starts_with(|c: char| c.is_ascii_lowercase())
            && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "_$#".contains(c));
        match self {
            Dialect::Oracle if plain => name.to_ascii_uppercase(),
            _ => name.to_string(),
        }
    }

    /// The line a `.sql` file with this dialect's literals starts with.
    pub fn script_setup(self) -> String {
        match self {
            Dialect::MySql => format!("{};\n", crate::sql::BACKSLASH_ESCAPES_ON),
            _ => String::new(),
        }
    }

    /// `db.table` (MySQL), `schema.table` (PostgreSQL), `db.dbo.table` /
    /// `db.schema.table` (SQL Server, when `table` is `schema.table`),
    /// `db.table` (SQLite).
    pub fn qualified(self, db: &str, table: &str) -> String {
        match self {
            Dialect::SqlServer => {
                let (schema, t) = table.split_once('.').unwrap_or(("dbo", table));
                format!("{}.{}.{}", self.quote_ident(db), self.quote_ident(schema), self.quote_ident(t))
            }
            _ => format!("{}.{}", self.quote_ident(db), self.quote_ident(table)),
        }
    }

    pub fn quote_literal(self, value: &str) -> String {
        match self {
            Dialect::MySql => crate::sql::quote_literal(value),
            Dialect::Postgres => crate::engine::postgres::quote_literal(value),
            // Standard SQL: only quotes are doubled.
            _ => format!("'{}'", value.replace('\'', "''")),
        }
    }

    /// A literal for text the user typed or a table holds. SQL Server reads a
    /// literal without `N` in the database's code page and turns the letters
    /// that page lacks into `?`. Not [`Dialect::quote_literal`], which some
    /// callers put the `N` in front of themselves.
    pub fn text_literal(self, value: &str) -> String {
        match self {
            Dialect::SqlServer => format!("N{}", self.quote_literal(value)),
            _ => self.quote_literal(value),
        }
    }

    /// A value as a literal in this dialect.
    pub fn literal(self, cell: &crate::db::Cell, numeric: bool) -> String {
        use crate::db::Cell;
        let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
        match cell {
            // Oracle limits one literal to 4000 bytes; longer text is joined.
            Cell::Text(s) if self == Dialect::Oracle && s.len() > 4000 => {
                let chars: Vec<char> = s.chars().collect();
                let parts: Vec<String> =
                    chars.chunks(1000).map(|c| format!("TO_CLOB({})", self.quote_literal(&c.iter().collect::<String>()))).collect();
                parts.join(" || ")
            }
            Cell::Text(s) if !(numeric && crate::db::value::looks_numeric(s)) => self.text_literal(s),
            Cell::Bytes(b) if self == Dialect::Postgres => self.quote_literal(&format!("\\x{}", hex(b))),
            Cell::Bytes(b) if self == Dialect::SqlServer => format!("0x{}", hex(b)),
            Cell::Bytes(b) if self == Dialect::Oracle => format!("HEXTORAW('{}')", hex(b)),
            other => other.to_sql_literal(numeric),
        }
    }

    /// `SELECT ... LIMIT n` for a whole table.
    pub fn select_limit(self, db: &str, table: &str, limit: u64) -> String {
        match self {
            Dialect::SqlServer => format!("SELECT TOP ({limit}) * FROM {}", self.qualified(db, table)),
            Dialect::Oracle => format!("SELECT * FROM {} FETCH FIRST {limit} ROWS ONLY", self.qualified(db, table)),
            _ => format!("SELECT * FROM {} LIMIT {limit}", self.qualified(db, table)),
        }
    }
}

/// An open session to one server, with its tunnel if one is used.
pub struct Session {
    pub(crate) backend: Backend,
    /// Kept alive for the lifetime of the session.
    _tunnel: Option<crate::tunnel::Tunnel>,
}

/// The engine-specific part of a session.
pub enum Backend {
    MySql(crate::db::Session),
    Postgres(postgres::PgSession),
    SqlServer(mssql::MsSession),
    Sqlite(sqlite::LiteSession),
    Oracle(oracle::OraSession),
    Mongo(crate::mongo::MongoSession),
    Redis(crate::kv::RedisSession),
}

/// Asking for a plan must not be a way to run something.
pub(crate) fn check_plan_only(sql: &str, d: Dialect) -> Result<()> {
    if crate::sql::classify::is_plan_only(sql, d) {
        return Ok(());
    }
    Err(Error::invalid("Only a single query or data change can be explained"))
}

/// One live connection: a query tab, a browse view or a background job.
pub enum Connection {
    MySql(MyConn),
    Postgres(postgres::PgConn),
    SqlServer(mssql::MsConn),
    Sqlite(sqlite::LiteConn),
    Oracle(oracle::OraConn),
}

/// A MySQL / MariaDB connection and the time its statements may take.
pub struct MyConn {
    conn: mysql_async::Conn,
    timeout: Option<std::time::Duration>,
}

impl From<mysql_async::Conn> for MyConn {
    fn from(conn: mysql_async::Conn) -> Self {
        MyConn { conn, timeout: None }
    }
}

impl std::ops::Deref for MyConn {
    type Target = mysql_async::Conn;

    fn deref(&self) -> &Self::Target {
        &self.conn
    }
}

impl std::ops::DerefMut for MyConn {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.conn
    }
}

/// A driver only sees its connection close: the tunnel may know why.
fn tunnel_error(tunnel: &Option<crate::tunnel::Tunnel>, e: Error) -> Error {
    match tunnel.as_ref().and_then(|t| t.problem()) {
        // An answer of the database itself says more.
        Some(why) if !matches!(e, Error::Server { .. }) => Error::Invalid(why),
        _ => e,
    }
}

fn time_limit(secs: u64) -> Option<std::time::Duration> {
    (secs > 0).then(|| std::time::Duration::from_secs(secs))
}

impl Session {
    pub async fn test(profile: &ConnectionProfile, password: Option<&str>) -> Result<TestReport> {
        crate::init_tls();
        match profile.engine {
            EngineKind::MySql => crate::db::Session::test(profile, password).await,
            EngineKind::Postgres => postgres::PgSession::test(profile, password).await,
            EngineKind::SqlServer => mssql::MsSession::test(profile, password).await,
            EngineKind::Sqlite => sqlite::LiteSession::test(profile).await,
            EngineKind::Oracle => oracle::OraSession::test(profile, password).await,
            EngineKind::MongoDb => crate::mongo::MongoSession::test(profile, password).await,
            EngineKind::Redis => crate::kv::RedisSession::test(profile, password).await,
        }
    }

    /// Connect, opening a tunnel first when the profile asks for one.
    /// `ssh_secret` is the SSH password or key passphrase, or the HTTP
    /// tunnel's key.
    pub async fn connect_with_ssh(profile: ConnectionProfile, password: Option<&str>, ssh_secret: Option<&str>) -> Result<Session> {
        let display = profile.clone();
        let (effective, tunnel) = crate::tunnel::apply_tunnel(&profile, ssh_secret).await?;
        let mut backend = Self::connect_backend(effective, password).await.map_err(|e| tunnel_error(&tunnel, e))?;
        // Keep the user's profile (real host) for display.
        match &mut backend {
            Backend::MySql(s) => s.profile = display,
            Backend::Postgres(s) => s.profile = display,
            Backend::SqlServer(s) => s.profile = display,
            Backend::Sqlite(s) => s.profile = display,
            Backend::Oracle(s) => s.profile = display,
            Backend::Mongo(s) => s.profile = display,
            Backend::Redis(s) => s.profile = display,
        }
        Ok(Session { backend, _tunnel: tunnel })
    }

    pub async fn connect(profile: ConnectionProfile, password: Option<&str>) -> Result<Session> {
        crate::init_tls();
        Self::connect_with_ssh(profile, password, None).await
    }

    /// Test a profile, through its SSH tunnel when enabled.
    pub async fn test_with_ssh(profile: &ConnectionProfile, password: Option<&str>, ssh_secret: Option<&str>) -> Result<TestReport> {
        let (effective, tunnel) = crate::tunnel::apply_tunnel(profile, ssh_secret).await?;
        Self::test(&effective, password).await.map_err(|e| tunnel_error(&tunnel, e))
    }

    async fn connect_backend(profile: ConnectionProfile, password: Option<&str>) -> Result<Backend> {
        Ok(match profile.engine {
            EngineKind::MySql => Backend::MySql(crate::db::Session::connect(profile, password).await?),
            EngineKind::Postgres => Backend::Postgres(postgres::PgSession::connect(profile, password).await?),
            EngineKind::SqlServer => Backend::SqlServer(mssql::MsSession::connect(profile, password).await?),
            EngineKind::Sqlite => Backend::Sqlite(sqlite::LiteSession::connect(profile).await?),
            EngineKind::Oracle => Backend::Oracle(oracle::OraSession::connect(profile, password).await?),
            EngineKind::MongoDb => Backend::Mongo(crate::mongo::MongoSession::connect(profile, password).await?),
            EngineKind::Redis => Backend::Redis(crate::kv::RedisSession::connect(profile, password).await?),
        })
    }

    pub fn profile(&self) -> &ConnectionProfile {
        match &self.backend {
            Backend::MySql(s) => &s.profile,
            Backend::Postgres(s) => &s.profile,
            Backend::SqlServer(s) => &s.profile,
            Backend::Sqlite(s) => &s.profile,
            Backend::Oracle(s) => &s.profile,
            Backend::Mongo(s) => &s.profile,
            Backend::Redis(s) => &s.profile,
        }
    }

    /// The database the browser and new tabs open. On PostgreSQL the browser
    /// lists schemas, so there it is the schema the server starts in.
    pub fn start_database(&self) -> String {
        match &self.backend {
            Backend::Postgres(s) => s.schema.clone(),
            _ => self.profile().start_database(),
        }
    }

    pub fn info(&self) -> &ServerInfo {
        match &self.backend {
            Backend::MySql(s) => &s.info,
            Backend::Postgres(s) => &s.info,
            Backend::SqlServer(s) => &s.info,
            Backend::Sqlite(s) => &s.info,
            Backend::Oracle(s) => &s.info,
            Backend::Mongo(s) => &s.info,
            Backend::Redis(s) => &s.info,
        }
    }

    /// The MySQL/MariaDB session, for MySQL-only features (dumps, compare,
    /// user management).
    pub fn as_mysql(&self) -> Option<&crate::db::Session> {
        match &self.backend {
            Backend::MySql(s) => Some(s),
            _ => None,
        }
    }

    /// The PostgreSQL session, to reach other databases of the server.
    pub fn as_postgres(&self) -> Option<&postgres::PgSession> {
        match &self.backend {
            Backend::Postgres(s) => Some(s),
            _ => None,
        }
    }

    /// The Oracle session, for dumps.
    pub fn as_oracle(&self) -> Option<&oracle::OraSession> {
        match &self.backend {
            Backend::Oracle(s) => Some(s),
            _ => None,
        }
    }

    /// The SQLite session, for file-level backup and restore.
    pub fn as_sqlite(&self) -> Option<&sqlite::LiteSession> {
        match &self.backend {
            Backend::Sqlite(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_mongo(&self) -> Option<&crate::mongo::MongoSession> {
        match &self.backend {
            Backend::Mongo(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_redis(&self) -> Option<&crate::kv::RedisSession> {
        match &self.backend {
            Backend::Redis(s) => Some(s),
            _ => None,
        }
    }

    pub fn kind(&self) -> EngineKind {
        self.profile().engine
    }

    pub fn capabilities(&self) -> Capabilities {
        Capabilities::for_engine(self.kind())
    }

    pub fn dialect(&self) -> Dialect {
        Dialect::of(self.kind())
    }

    /// A short-lived connection for metadata and background work.
    pub async fn conn(&self) -> Result<Connection> {
        Ok(match &self.backend {
            Backend::MySql(s) => Connection::MySql(s.conn().await?.into()),
            Backend::Postgres(s) => Connection::Postgres(s.conn().await?),
            Backend::SqlServer(s) => Connection::SqlServer(s.conn().await?),
            Backend::Sqlite(s) => Connection::Sqlite(s.conn().await?),
            Backend::Oracle(s) => Connection::Oracle(s.conn().await?),
            Backend::Mongo(_) | Backend::Redis(_) => return Err(unsupported(self.kind(), "SQL")),
        })
    }

    /// A dedicated connection for a query tab (own transaction and session
    /// state). `timeout_secs` > 0 sets a statement timeout where supported.
    pub async fn dedicated(&self, timeout_secs: u64) -> Result<Connection> {
        self.new_dedicated(timeout_secs).await.map_err(|e| tunnel_error(&self._tunnel, e))
    }

    async fn new_dedicated(&self, timeout_secs: u64) -> Result<Connection> {
        Ok(match &self.backend {
            Backend::MySql(s) => {
                let mut c = s.dedicated().await?;
                crate::db::session::prepare_tab_conn(&mut c, &s.info, timeout_secs).await?;
                Connection::MySql(MyConn { conn: c, timeout: time_limit(timeout_secs) })
            }
            Backend::Postgres(s) => Connection::Postgres(s.dedicated(timeout_secs).await?),
            Backend::SqlServer(s) => Connection::SqlServer(s.dedicated(timeout_secs).await?),
            Backend::Sqlite(s) => Connection::Sqlite(s.conn().await?.with_timeout(time_limit(timeout_secs))),
            Backend::Oracle(s) => Connection::Oracle(s.dedicated(timeout_secs).await?),
            Backend::Mongo(_) | Backend::Redis(_) => return Err(unsupported(self.kind(), "SQL")),
        })
    }

    /// Interrupt the statement running on connection `id` (see
    /// [`Connection::id`]).
    pub async fn cancel(&self, id: u64) -> Result<()> {
        match &self.backend {
            Backend::MySql(s) => s.kill_query(id as u32).await,
            Backend::Postgres(s) => s.cancel(id).await,
            Backend::SqlServer(s) => s.cancel(id).await,
            Backend::Sqlite(s) => s.cancel(id).await,
            Backend::Oracle(s) => s.cancel(id).await,
            Backend::Mongo(_) | Backend::Redis(_) => Err(unsupported(self.kind(), "SQL")),
        }
    }

    pub async fn disconnect(self) {
        match self.backend {
            Backend::MySql(s) => s.disconnect().await,
            Backend::Postgres(s) => s.disconnect().await,
            Backend::SqlServer(s) => s.disconnect().await,
            Backend::Sqlite(s) => s.disconnect().await,
            Backend::Oracle(s) => s.disconnect().await,
            Backend::Mongo(s) => s.disconnect().await,
            Backend::Redis(_) => {}
        }
    }
}

impl Connection {
    /// Server-side id used for cancellation.
    pub fn id(&self) -> u64 {
        match self {
            Connection::MySql(c) => c.id() as u64,
            Connection::Postgres(c) => c.id(),
            Connection::SqlServer(c) => c.id(),
            Connection::Sqlite(c) => c.id(),
            Connection::Oracle(c) => c.id(),
        }
    }

    pub fn kind(&self) -> EngineKind {
        match self {
            Connection::MySql(_) => EngineKind::MySql,
            Connection::Postgres(_) => EngineKind::Postgres,
            Connection::SqlServer(_) => EngineKind::SqlServer,
            Connection::Sqlite(_) => EngineKind::Sqlite,
            Connection::Oracle(_) => EngineKind::Oracle,
        }
    }

    pub fn dialect(&self) -> Dialect {
        Dialect::of(self.kind())
    }

    pub async fn execute_script(
        &mut self,
        script: &str,
        opts: &ExecOptions,
        cancel: &CancelToken,
        on_progress: impl FnMut(usize, usize) + Send,
    ) -> Vec<StatementOutcome> {
        match self {
            Connection::MySql(c) => {
                let timeout = c.timeout;
                crate::db::query::execute_script_within(c, timeout, script, opts, cancel, on_progress).await
            }
            Connection::Postgres(c) => c.execute_script(script, opts, cancel, on_progress).await,
            Connection::SqlServer(c) => c.execute_script(script, opts, cancel, on_progress).await,
            Connection::Sqlite(c) => c.execute_script(script, opts, cancel, on_progress).await,
            Connection::Oracle(c) => c.execute_script(script, opts, cancel, on_progress).await,
        }
    }

    /// Before running SQL the program wrote on a connection of its own:
    /// see [`crate::sql::BACKSLASH_ESCAPES_ON`]. Nothing to do for other servers.
    pub async fn backslash_escapes(&mut self) -> Result<()> {
        if let Connection::MySql(c) = self {
            mysql_async::prelude::Queryable::query_drop(&mut c.conn, crate::sql::BACKSLASH_ESCAPES_ON).await?;
        }
        Ok(())
    }

    pub async fn list_databases(&mut self) -> Result<Vec<DatabaseInfo>> {
        match self {
            Connection::MySql(c) => crate::db::meta::list_databases(c).await,
            Connection::Postgres(c) => c.list_databases().await,
            Connection::SqlServer(c) => c.list_databases().await,
            Connection::Sqlite(c) => c.list_databases().await,
            Connection::Oracle(c) => c.list_databases().await,
        }
    }

    pub async fn list_objects(&mut self, db: &str) -> Result<DbObjects> {
        match self {
            Connection::MySql(c) => crate::db::meta::list_objects(c, db).await,
            Connection::Postgres(c) => c.list_objects(db).await,
            Connection::SqlServer(c) => c.list_objects(db).await,
            Connection::Sqlite(c) => c.list_objects(db).await,
            Connection::Oracle(c) => c.list_objects(db).await,
        }
    }

    pub async fn columns(&mut self, db: &str, table: &str) -> Result<Vec<ColumnInfo>> {
        match self {
            Connection::MySql(c) => crate::db::meta::columns(c, db, table).await,
            Connection::Postgres(c) => c.columns(db, table).await,
            Connection::SqlServer(c) => c.columns(db, table).await,
            Connection::Sqlite(c) => c.columns(db, table).await,
            Connection::Oracle(c) => c.columns(db, table).await,
        }
    }

    /// Columns of every table/view in `db`, keyed by table (autocomplete,
    /// ER diagram, query builder).
    pub async fn all_columns(&mut self, db: &str) -> Result<std::collections::BTreeMap<String, Vec<ColumnInfo>>> {
        match self {
            Connection::MySql(c) => crate::db::meta::all_columns(c, db).await,
            Connection::Postgres(c) => c.all_columns(db).await,
            Connection::SqlServer(c) => c.all_columns(db).await,
            Connection::Sqlite(c) => c.all_columns(db).await,
            Connection::Oracle(c) => c.all_columns(db).await,
        }
    }

    pub async fn indexes(&mut self, db: &str, table: &str) -> Result<Vec<IndexInfo>> {
        match self {
            Connection::MySql(c) => crate::db::meta::indexes(c, db, table).await,
            Connection::Postgres(c) => c.indexes(db, table).await,
            Connection::SqlServer(c) => c.indexes(db, table).await,
            Connection::Sqlite(c) => c.indexes(db, table).await,
            Connection::Oracle(c) => c.indexes(db, table).await,
        }
    }

    pub async fn foreign_keys(&mut self, db: &str, table: &str) -> Result<Vec<ForeignKeyInfo>> {
        match self {
            Connection::MySql(c) => crate::db::meta::foreign_keys(c, db, table).await,
            Connection::Postgres(c) => c.foreign_keys(db, table).await,
            Connection::SqlServer(c) => c.foreign_keys(db, table).await,
            Connection::Sqlite(c) => c.foreign_keys(db, table).await,
            Connection::Oracle(c) => c.foreign_keys(db, table).await,
        }
    }

    pub async fn all_foreign_keys(&mut self, db: &str) -> Result<Vec<ForeignKeyInfo>> {
        match self {
            Connection::MySql(c) => crate::db::meta::all_foreign_keys(c, db).await,
            Connection::Postgres(c) => c.all_foreign_keys(db).await,
            Connection::SqlServer(c) => c.all_foreign_keys(db).await,
            Connection::Sqlite(c) => c.all_foreign_keys(db).await,
            Connection::Oracle(c) => c.all_foreign_keys(db).await,
        }
    }

    pub async fn check_constraints(&mut self, db: &str, table: &str) -> Result<Vec<CheckInfo>> {
        match self {
            Connection::MySql(c) => crate::db::meta::check_constraints(c, db, table).await,
            Connection::Postgres(c) => c.check_constraints(db, table).await,
            Connection::SqlServer(c) => c.check_constraints(db, table).await,
            Connection::Sqlite(c) => c.check_constraints(db, table).await,
            Connection::Oracle(c) => c.check_constraints(db, table).await,
        }
    }

    /// The DDL of an object.
    pub async fn show_create(&mut self, kind: ObjectKind, db: &str, name: &str) -> Result<String> {
        match self {
            Connection::MySql(c) => crate::db::meta::show_create(c, kind, db, name).await,
            Connection::Postgres(c) => c.show_create(kind, db, name).await,
            Connection::SqlServer(c) => c.show_create(kind, db, name).await,
            Connection::Sqlite(c) => c.show_create(kind, db, name).await,
            Connection::Oracle(c) => c.show_create(kind, db, name).await,
        }
    }

    pub async fn primary_key(&mut self, db: &str, table: &str) -> Result<Vec<String>> {
        match self {
            Connection::MySql(c) => crate::db::meta::primary_key(c, db, table).await,
            Connection::Postgres(c) => c.primary_key(db, table).await,
            Connection::SqlServer(c) => c.primary_key(db, table).await,
            Connection::Sqlite(c) => c.primary_key(db, table).await,
            Connection::Oracle(c) => c.primary_key(db, table).await,
        }
    }

    pub async fn browse(&mut self, req: &BrowseRequest) -> Result<Page> {
        match self {
            Connection::MySql(c) => crate::db::data::browse(c, req).await,
            Connection::Postgres(c) => c.browse(req).await,
            Connection::SqlServer(c) => c.browse(req).await,
            Connection::Sqlite(c) => c.browse(req).await,
            Connection::Oracle(c) => c.browse(req).await,
        }
    }

    pub async fn apply_changes(&mut self, db: &str, table: &str, changes: &[RowChange], whole_row: bool) -> Result<ApplyReport> {
        match self {
            Connection::MySql(c) => crate::db::data::apply_changes(c, db, table, changes, whole_row).await,
            Connection::Postgres(c) => c.apply_changes(db, table, changes, whole_row).await,
            Connection::SqlServer(c) => c.apply_changes(db, table, changes, whole_row).await,
            Connection::Sqlite(c) => c.apply_changes(db, table, changes, whole_row).await,
            Connection::Oracle(c) => c.apply_changes(db, table, changes, whole_row).await,
        }
    }

    /// [`Connection::apply_changes`] inside the user's open transaction: a
    /// failed save is undone to a savepoint and nothing is committed.
    pub async fn apply_changes_nested(&mut self, db: &str, table: &str, changes: &[RowChange], whole_row: bool) -> Result<ApplyReport> {
        match self {
            Connection::MySql(c) => crate::db::data::apply_changes_nested(c, db, table, changes, whole_row).await,
            Connection::Postgres(c) => c.apply_changes_with(db, table, changes, whole_row, true).await,
            Connection::SqlServer(c) => c.apply_changes_with(db, table, changes, whole_row, true).await,
            Connection::Oracle(c) => c.apply_changes_with(db, table, changes, whole_row, true).await,
            // Already a savepoint.
            Connection::Sqlite(c) => c.apply_changes(db, table, changes, whole_row).await,
        }
    }

    /// Preview of the statements `apply_changes` would run.
    pub fn preview_changes(&self, db: &str, table: &str, changes: &[RowChange], whole_row: bool, numeric: &[String]) -> String {
        match self {
            Connection::MySql(_) => crate::db::data::preview_sql(db, table, changes, whole_row, numeric),
            Connection::Postgres(c) => c.preview_changes(db, table, changes, whole_row, numeric),
            Connection::SqlServer(c) => c.preview_changes(db, table, changes, whole_row, numeric),
            Connection::Sqlite(c) => c.preview_changes(db, table, changes, whole_row, numeric),
            Connection::Oracle(c) => c.preview_changes(db, table, changes, whole_row, numeric),
        }
    }

    /// Round trip to the server, to keep an idle connection open.
    pub async fn ping(&mut self) -> Result<()> {
        match self {
            Connection::MySql(c) => mysql_async::prelude::Queryable::ping(&mut **c).await.map_err(Error::from),
            Connection::Sqlite(_) => Ok(()),
            Connection::Oracle(c) => c.ping().await,
            _ => self.current_database().await.map(drop),
        }
    }

    /// Ask for the source table and key of query result columns, needed to
    /// edit them. Only SQL Server needs asking; the others always tell.
    pub fn describe_results(&mut self, on: bool) {
        if let Connection::SqlServer(c) = self {
            c.describe_results = on;
        }
    }

    pub async fn use_database(&mut self, db: &str) -> Result<()> {
        match self {
            Connection::MySql(c) => crate::db::query::use_database(c, db).await,
            Connection::Postgres(c) => c.use_database(db).await,
            Connection::SqlServer(c) => c.use_database(db).await,
            Connection::Sqlite(c) => c.use_database(db).await,
            Connection::Oracle(c) => c.use_database(db).await,
        }
    }

    pub async fn current_database(&mut self) -> Result<Option<String>> {
        match self {
            Connection::MySql(c) => crate::db::query::current_database(c).await,
            Connection::Postgres(c) => c.current_database().await,
            Connection::SqlServer(c) => c.current_database().await,
            Connection::Sqlite(c) => c.current_database().await,
            Connection::Oracle(c) => c.current_database().await,
        }
    }

    /// Execution plan as a tabular result.
    pub async fn explain(&mut self, sql: &str) -> Result<ResultSet> {
        check_plan_only(sql, self.dialect())?;
        match self {
            Connection::MySql(c) => crate::db::query::explain(c, sql).await,
            Connection::Postgres(c) => c.explain(sql).await,
            Connection::SqlServer(c) => c.explain(sql).await,
            Connection::Sqlite(c) => c.explain(sql).await,
            Connection::Oracle(c) => c.explain(sql).await,
        }
    }

    /// Execution plan as JSON text (`EXPLAIN FORMAT=JSON` / `EXPLAIN (FORMAT JSON)`)
    /// for the visual plan view.
    pub async fn explain_json(&mut self, sql: &str) -> Result<String> {
        check_plan_only(sql, self.dialect())?;
        match self {
            Connection::MySql(c) => {
                let rs = crate::db::query::explain_json(c, sql).await?;
                Ok(rs)
            }
            Connection::Postgres(c) => c.explain_json(sql).await,
            Connection::Oracle(c) => c.explain_json(sql).await,
            _ => Err(Error::Unsupported { server: self.kind().label().into(), what: "JSON execution plans".into() }),
        }
    }

    pub async fn processlist(&mut self) -> Result<ResultSet> {
        match self {
            Connection::MySql(c) => crate::db::admin::processlist(c).await,
            Connection::Postgres(c) => c.processlist().await,
            Connection::SqlServer(c) => c.processlist().await,
            Connection::Sqlite(_) => Err(unsupported(EngineKind::Sqlite, "process list")),
            Connection::Oracle(c) => c.processlist().await,
        }
    }

    pub async fn kill(&mut self, id: u64, query_only: bool) -> Result<()> {
        match self {
            Connection::MySql(c) => crate::db::admin::kill(c, id, query_only).await,
            Connection::Postgres(c) => c.kill(id, query_only).await,
            Connection::SqlServer(c) => c.kill(id, query_only).await,
            Connection::Sqlite(_) => Err(unsupported(EngineKind::Sqlite, "killing connections")),
            Connection::Oracle(c) => c.kill(id, query_only).await,
        }
    }

    /// Server status counters for dashboards, as `(name, value)`.
    /// Server settings as `(name, value)`, to read. `global` (rather than
    /// this session's values) is a distinction of MySQL and MariaDB.
    pub async fn variables(&mut self, global: bool) -> Result<Vec<(String, String)>> {
        match self {
            Connection::MySql(c) => crate::db::admin::variables(c, global).await,
            Connection::Postgres(c) => c.variables().await,
            Connection::SqlServer(c) => c.variables().await,
            Connection::Sqlite(c) => c.variables().await,
            Connection::Oracle(c) => c.variables().await,
        }
    }

    pub async fn status(&mut self) -> Result<Vec<(String, String)>> {
        match self {
            Connection::MySql(c) => crate::db::admin::status(c).await,
            Connection::Postgres(c) => c.status().await,
            Connection::SqlServer(c) => c.status().await,
            Connection::Sqlite(c) => c.status().await,
            Connection::Oracle(c) => c.status().await,
        }
    }

    /// Full design of an existing table for the designer.
    pub async fn table_design(&mut self, db: &str, table: &str) -> Result<TableDesign> {
        match self {
            Connection::MySql(c) => crate::db::ddl::load_design(c, db, table).await,
            Connection::Postgres(c) => c.table_design(db, table).await,
            Connection::SqlServer(c) => c.table_design(db, table).await,
            Connection::Sqlite(c) => c.table_design(db, table).await,
            Connection::Oracle(c) => c.table_design(db, table).await,
        }
    }

    /// `CREATE TABLE` (new) or `ALTER TABLE` statements for the designer.
    pub fn design_sql(&self, db: &str, old: Option<&TableDesign>, new: &TableDesign) -> Result<Vec<String>> {
        match self {
            Connection::MySql(_) => match old {
                None => Ok(vec![crate::db::ddl::create_table_sql(db, new)?]),
                Some(o) => crate::db::ddl::alter_table_sql(db, o, new),
            },
            Connection::Postgres(c) => c.design_sql(db, old, new),
            Connection::SqlServer(c) => c.design_sql(db, old, new),
            Connection::Sqlite(c) => c.design_sql(db, old, new),
            Connection::Oracle(c) => c.design_sql(db, old, new),
        }
    }

    /// Run DDL statements (for example from [`Connection::design_sql`]) in
    /// order, stopping at the first error. SQLite uses its transactional
    /// `apply_ddl` so a failed table rebuild rolls back cleanly.
    pub async fn apply_ddl(&mut self, statements: &[String]) -> Result<()> {
        if let Connection::Sqlite(c) = self {
            return c.apply_ddl(statements).await;
        }
        let opts = ExecOptions::default();
        let cancel = CancelToken::new();
        for s in statements {
            let out = self.execute_script(s, &opts, &cancel, |_, _| {}).await;
            if let Some(e) = out.into_iter().find_map(|o| o.error) {
                return Err(Error::invalid(e));
            }
        }
        Ok(())
    }

    /// Escape hatch for MySQL-only features (users, events, maintenance).
    pub fn as_mysql(&mut self) -> Result<&mut mysql_async::Conn> {
        match self {
            Connection::MySql(c) => Ok(c),
            other => Err(unsupported(other.kind(), "this MySQL-specific operation")),
        }
    }
}

pub fn unsupported(kind: EngineKind, what: &str) -> Error {
    Error::Unsupported { server: kind.label().into(), what: what.into() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dialect_quoting() {
        assert_eq!(Dialect::MySql.quote_ident("a`b"), "`a``b`");
        assert_eq!(Dialect::Postgres.quote_ident("a\"b"), "\"a\"\"b\"");
        assert_eq!(Dialect::SqlServer.quote_ident("a]b"), "[a]]b]");
        assert_eq!(Dialect::SqlServer.qualified("db", "sales.orders"), "[db].[sales].[orders]");
        assert_eq!(Dialect::SqlServer.qualified("db", "orders"), "[db].[dbo].[orders]");
        assert_eq!(Dialect::Postgres.quote_literal("a\\'b"), "E'a\\\\''b'");
        assert_eq!(Dialect::SqlServer.select_limit("d", "t", 5), "SELECT TOP (5) * FROM [d].[dbo].[t]");
    }

    #[test]
    fn capabilities_differ() {
        assert!(Capabilities::for_engine(EngineKind::MySql).events);
        assert!(!Capabilities::for_engine(EngineKind::Sqlite).processlist);
    }
}
