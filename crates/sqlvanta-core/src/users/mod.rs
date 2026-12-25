//! Users and permissions of PostgreSQL, SQL Server and Oracle. (MySQL and MariaDB
//! accounts are in [`crate::db::users`].)
//!
//! Both engines share one model: what a principal holds is a set of privileges
//! per [`Securable`], each granted, granted with grant option or (SQL Server)
//! denied. The interface edits a copy of the state read from the server, and
//! [`postgres::changes`] / [`mssql`] write only the difference as [`Stmt`]s.

pub mod mssql;
pub mod oracle;
pub mod postgres;

use std::collections::BTreeMap;

use zeroize::Zeroizing;

use crate::db::{CancelToken, ExecOptions};
use crate::engine::{Connection, Dialect, Session};
use crate::{Error, Result};

/// Shown instead of a password in previews.
pub const MASK: &str = "********";

/// How a privilege is held. Not holding it has no entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum State {
    Grant,
    /// Granted, and may be passed on.
    GrantOption,
    /// SQL Server only.
    Deny,
}

/// The kind of a schema object.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    Table,
    View,
    Sequence,
    Function,
    /// SQL Server table-valued function.
    TableFunction,
    Procedure,
    Type,
    /// Oracle package.
    Package,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Kind::Table => "table",
            Kind::View => "view",
            Kind::Sequence => "sequence",
            Kind::Function | Kind::TableFunction => "function",
            Kind::Procedure => "procedure",
            Kind::Type => "type",
            Kind::Package => "package",
        }
    }
}

/// What default privileges apply to (PostgreSQL).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DefaultKind {
    Tables,
    Sequences,
    Functions,
    Types,
    Schemas,
}

impl DefaultKind {
    pub const ALL: [DefaultKind; 5] =
        [DefaultKind::Tables, DefaultKind::Sequences, DefaultKind::Functions, DefaultKind::Types, DefaultKind::Schemas];

    pub fn sql(self) -> &'static str {
        match self {
            DefaultKind::Tables => "TABLES",
            DefaultKind::Sequences => "SEQUENCES",
            DefaultKind::Functions => "FUNCTIONS",
            DefaultKind::Types => "TYPES",
            DefaultKind::Schemas => "SCHEMAS",
        }
    }
}

/// Something privileges are held on. `db` is the database on SQL Server and
/// empty for the objects of the connected PostgreSQL database.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Securable {
    /// SQL Server server permissions.
    Server,
    Database(String),
    Schema {
        db: String,
        schema: String,
    },
    Object {
        db: String,
        schema: String,
        /// PostgreSQL routines carry their argument types: `f(integer)`.
        name: String,
        kind: Kind,
    },
    Column {
        db: String,
        schema: String,
        table: String,
        column: String,
    },
    /// Privileges given to objects `owner` creates later (PostgreSQL).
    Default {
        owner: String,
        /// Empty for every schema.
        schema: String,
        kind: DefaultKind,
    },
}

impl Securable {
    pub fn label(&self) -> String {
        let dot = |db: &str| if db.is_empty() { String::new() } else { format!("{db}.") };
        match self {
            Securable::Server => "the server".into(),
            Securable::Database(d) => format!("database {d}"),
            Securable::Schema { db, schema } => format!("schema {}{schema}", dot(db)),
            Securable::Object { db, schema, name, kind } => format!("{} {}{schema}.{name}", kind.label(), dot(db)),
            Securable::Column { db, schema, table, column } => format!("column {}{schema}.{table}.{column}", dot(db)),
            Securable::Default { owner, schema, kind } => {
                let place = if schema.is_empty() { "any schema".to_string() } else { format!("schema {schema}") };
                format!("{} created later by {owner} in {place}", kind.sql().to_ascii_lowercase())
            }
        }
    }
}

/// Privileges held on one securable.
pub type States = BTreeMap<String, State>;
pub type Permissions = BTreeMap<Securable, States>;

/// Without entries that hold nothing, so two sets compare.
pub fn pruned(p: &Permissions) -> Permissions {
    p.iter().filter(|(_, v)| !v.is_empty()).map(|(k, v)| (k.clone(), v.clone())).collect()
}

/// One statement to run, and how it is shown.
#[derive(Debug, Clone)]
pub struct Stmt {
    /// Database it must run in; `None` for the connected one.
    pub database: Option<String>,
    /// May contain a password.
    pub sql: Zeroizing<String>,
    pub shown: String,
}

impl Stmt {
    pub fn new(sql: impl Into<String>) -> Stmt {
        let sql = sql.into();
        Stmt { database: None, shown: sql.clone(), sql: Zeroizing::new(sql) }
    }
    pub fn in_db(database: &str, sql: impl Into<String>) -> Stmt {
        Stmt { database: Some(database.to_string()), ..Stmt::new(sql) }
    }
    /// A statement with a secret: `build` writes it once with the real value
    /// and once with the mask.
    pub fn secret(secret: &str, masked: &str, build: impl Fn(&str) -> String) -> Stmt {
        Stmt { database: None, sql: Zeroizing::new(build(secret)), shown: build(masked) }
    }
}

/// The statements as a readable script, naming the database where it changes.
pub fn preview(d: Dialect, statements: &[Stmt]) -> String {
    let mut out = String::new();
    let mut current: Option<&str> = None;
    for s in statements {
        if let Some(db) = s.database.as_deref().filter(|db| current != Some(db)) {
            match d {
                Dialect::SqlServer => out.push_str(&format!("USE {};\n", d.quote_ident(db))),
                _ => out.push_str(&format!("-- in database {}\n", crate::sql::comment_text(db))),
            }
            current = Some(db);
        }
        out.push_str(&s.shown);
        out.push_str(";\n");
    }
    out
}

pub(crate) async fn exec(conn: &mut Connection, sql: &str) -> std::result::Result<(), String> {
    let out = conn.execute_script(sql, &ExecOptions::default(), &CancelToken::new(), |_, _| {}).await;
    match out.into_iter().find_map(|o| o.error) {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// Run the statements in order, stopping at the first failure. On PostgreSQL
/// each run of statements in one database is a transaction, so a failed save
/// changes nothing there.
pub async fn run(session: &Session, statements: &[Stmt]) -> Result<()> {
    if session.profile().read_only {
        return Err(Error::invalid("This connection is read-only"));
    }
    let postgres = session.dialect() == Dialect::Postgres;
    let mut conn = session.conn().await?;
    let home = conn.current_database().await?.unwrap_or_default();
    let mut done = 0;
    for group in statements.chunk_by(|a, b| a.database == b.database) {
        let db = group[0].database.as_deref().filter(|d| *d != home);
        let mut other = match (db, session.as_postgres()) {
            (Some(db), Some(pg)) => Some(Connection::Postgres(pg.conn_to(db).await?)),
            _ => None,
        };
        let c = other.as_mut().unwrap_or(&mut conn);
        if postgres {
            exec(c, "BEGIN").await.map_err(Error::invalid)?;
        }
        for s in group {
            done += 1;
            let wrapped;
            let sql = match db {
                Some(db) if !postgres => {
                    wrapped = Zeroizing::new(mssql::in_database(db, &s.sql));
                    &wrapped
                }
                _ => &s.sql,
            };
            if let Err(e) = exec(c, sql).await {
                if postgres {
                    let _ = exec(c, "ROLLBACK").await;
                }
                return Err(Error::invalid(format!("Statement {done} of {}: {e}", statements.len())));
            }
        }
        if postgres {
            exec(c, "COMMIT").await.map_err(Error::invalid)?;
        }
    }
    Ok(())
}
