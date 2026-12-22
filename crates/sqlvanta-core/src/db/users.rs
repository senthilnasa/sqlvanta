//! User accounts and privileges: MySQL / MariaDB users, PostgreSQL roles and
//! SQL Server logins, behind one model of objects and privilege names.
//!
//! Account names, passwords and privileges cannot be bound as parameters, so
//! they are written as escaped literals and quoted identifiers; privilege
//! names are restricted to the ones listed for the server and level.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::{CancelToken, Cell, ExecOptions, Flavor, ServerInfo};
use crate::engine::{Connection, Dialect};
use crate::{Error, Result};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    pub user: String,
    /// MySQL / MariaDB only.
    pub host: String,
}

/// Something privileges are given on. "Database" is the top level of the
/// object browser (a schema on PostgreSQL).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Object {
    Global,
    /// On MySQL this is the pattern as the server stores it (`my\_db`).
    Database(String),
    Table(String, String),
    Column(String, String, String),
    Routine {
        database: String,
        /// On PostgreSQL with its argument types: `f(integer)`.
        name: String,
        procedure: bool,
    },
}

/// Privileges held, per object. `GRANT OPTION` is listed like a privilege.
pub type Grants = BTreeMap<Object, BTreeSet<String>>;

pub const GRANT_OPTION: &str = "GRANT OPTION";

/// What user management can do on a server.
#[derive(Debug, Clone)]
pub struct Server {
    pub dialect: Dialect,
    pub flavor: Flavor,
    version: (u16, u16, u16),
    /// Global privileges (role attributes on PostgreSQL).
    global: Vec<String>,
    /// Authentication plugins (MySQL / MariaDB).
    pub plugins: Vec<String>,
}

impl Server {
    fn mysql(&self) -> bool {
        self.dialect == Dialect::MySql
    }
    fn maria(&self) -> bool {
        self.flavor == Flavor::MariaDb
    }
    /// Choosing the authentication plugin (MySQL 5.7+, MariaDB 10.4+).
    pub fn has_plugins(&self) -> bool {
        self.mysql() && self.version >= if self.maria() { (10, 4, 0) } else { (5, 7, 0) }
    }
    /// Per hour and connection limits of MySQL accounts.
    pub fn has_limits(&self) -> bool {
        self.mysql()
    }
    /// A plain connection limit (PostgreSQL).
    pub fn has_connection_limit(&self) -> bool {
        self.dialect == Dialect::Postgres
    }
    /// Lock or disable the account.
    pub fn has_lock(&self) -> bool {
        match self.dialect {
            Dialect::MySql => self.version >= if self.maria() { (10, 4, 2) } else { (5, 7, 6) },
            Dialect::SqlServer => true,
            _ => false,
        }
    }
    pub fn has_expire(&self) -> bool {
        self.mysql() && self.version >= if self.maria() { (10, 4, 3) } else { (5, 7, 4) }
    }
    pub fn has_hosts(&self) -> bool {
        self.mysql()
    }

    pub fn label(&self, a: &Account) -> String {
        if self.has_hosts() {
            format!("'{}'@'{}'", a.user, a.host)
        } else {
            a.user.clone()
        }
    }

    /// The account in a statement.
    fn name(&self, a: &Account) -> String {
        match self.dialect {
            Dialect::MySql => format!("{}@{}", self.dialect.quote_literal(&a.user), self.dialect.quote_literal(&a.host)),
            d => d.quote_ident(&a.user),
        }
    }
}

/// Run one statement or batch and return its first result as text.
pub(crate) async fn rows(conn: &mut Connection, sql: &str) -> Result<Vec<Vec<Option<String>>>> {
    let opts = ExecOptions { row_limit: 0, stop_on_error: true, read_only: false };
    let out = conn.execute_script(sql, &opts, &CancelToken::new(), |_, _| {}).await;
    let mut result = Vec::new();
    for o in out {
        if let Some(e) = o.error {
            return Err(Error::invalid(e));
        }
        if let Some(rs) = o.result_sets.into_iter().next() {
            result = rs.rows.into_iter().map(|r| r.into_iter().map(text).collect()).collect();
        }
    }
    Ok(result)
}

fn text(c: Cell) -> Option<String> {
    match c {
        Cell::Null => None,
        Cell::Bytes(b) => Some(String::from_utf8_lossy(&b).into_owned()),
        c => Some(c.display()),
    }
}

pub(crate) fn at(r: &[Option<String>], i: usize) -> String {
    r.get(i).cloned().flatten().unwrap_or_default()
}

pub(crate) fn truthy(s: &str) -> bool {
    matches!(s.to_ascii_lowercase().as_str(), "1" | "t" | "true" | "y")
}

const PG_ROLE_FLAGS: [(&str, &str, &str); 7] = [
    ("LOGIN", "rolcanlogin", "LOGIN"),
    ("SUPERUSER", "rolsuper", "SUPERUSER"),
    ("CREATE DATABASE", "rolcreatedb", "CREATEDB"),
    ("CREATE ROLE", "rolcreaterole", "CREATEROLE"),
    ("INHERIT", "rolinherit", "INHERIT"),
    ("REPLICATION", "rolreplication", "REPLICATION"),
    ("BYPASS RLS", "rolbypassrls", "BYPASSRLS"),
];

const MSSQL_SERVER: [&str; 11] = [
    "CONNECT SQL",
    "VIEW SERVER STATE",
    "VIEW ANY DATABASE",
    "VIEW ANY DEFINITION",
    "CREATE ANY DATABASE",
    "ALTER ANY DATABASE",
    "ALTER ANY LOGIN",
    "ALTER SERVER STATE",
    "ALTER TRACE",
    "SHUTDOWN",
    "CONTROL SERVER",
];

/// Ask the server what it offers.
pub async fn server(conn: &mut Connection, info: &ServerInfo) -> Result<Server> {
    let dialect = conn.dialect();
    let mut s =
        Server { dialect, flavor: info.flavor, version: (info.major, info.minor, info.patch), global: Vec::new(), plugins: Vec::new() };
    match dialect {
        Dialect::MySql => {
            // Includes the dynamic privileges of the running server.
            for r in rows(conn, "SHOW PRIVILEGES").await? {
                let name = at(&r, 0).to_ascii_uppercase();
                if !matches!(name.as_str(), "USAGE" | "PROXY" | GRANT_OPTION) && !s.global.contains(&name) {
                    s.global.push(name);
                }
            }
            s.global.push(GRANT_OPTION.into());
            if s.has_plugins() {
                let q = "SELECT PLUGIN_NAME FROM information_schema.PLUGINS WHERE PLUGIN_TYPE = 'AUTHENTICATION' \
                         AND PLUGIN_STATUS = 'ACTIVE' ORDER BY 1";
                s.plugins = rows(conn, q).await?.iter().map(|r| at(r, 0)).collect();
            }
        }
        Dialect::Postgres => s.global = PG_ROLE_FLAGS.iter().map(|f| f.0.to_string()).collect(),
        Dialect::SqlServer => {
            s.global = MSSQL_SERVER.iter().map(|p| p.to_string()).collect();
            s.global.push(GRANT_OPTION.into());
        }
        Dialect::Sqlite => return Err(crate::engine::unsupported(crate::profile::EngineKind::Sqlite, "user management")),
    }
    Ok(s)
}

/// The privileges that can be given on an object of this kind.
pub fn privileges(s: &Server, o: &Object) -> Vec<String> {
    let extra =
        |list: &mut Vec<&str>, names: &[&'static str]| list.extend(names.iter().filter(|n| s.global.iter().any(|g| g == *n)).copied());
    let mut v: Vec<&str> = match (s.dialect, o) {
        (_, Object::Global) => return s.global.clone(),
        (Dialect::MySql, Object::Database(_)) => {
            let mut v = vec!["SELECT", "INSERT", "UPDATE", "DELETE", "CREATE", "DROP", "ALTER", "INDEX", "REFERENCES"];
            v.extend(["CREATE VIEW", "SHOW VIEW", "CREATE ROUTINE", "ALTER ROUTINE", "EXECUTE", "EVENT", "TRIGGER"]);
            v.extend(["CREATE TEMPORARY TABLES", "LOCK TABLES"]);
            extra(&mut v, &["DELETE HISTORY", "SHOW CREATE ROUTINE"]);
            v.push(GRANT_OPTION);
            v
        }
        (Dialect::MySql, Object::Table(..)) => {
            let mut v = vec!["SELECT", "INSERT", "UPDATE", "DELETE", "CREATE", "DROP", "ALTER", "INDEX", "REFERENCES"];
            v.extend(["CREATE VIEW", "SHOW VIEW", "TRIGGER"]);
            extra(&mut v, &["DELETE HISTORY"]);
            v.push(GRANT_OPTION);
            v
        }
        (Dialect::MySql, Object::Column(..)) => vec!["SELECT", "INSERT", "UPDATE", "REFERENCES"],
        (Dialect::MySql, Object::Routine { .. }) => {
            let mut v = vec!["EXECUTE", "ALTER ROUTINE"];
            extra(&mut v, &["SHOW CREATE ROUTINE"]);
            v.push(GRANT_OPTION);
            v
        }
        (Dialect::Postgres, Object::Database(_)) => vec!["USAGE", "CREATE", GRANT_OPTION],
        (Dialect::Postgres, Object::Table(..)) => {
            vec!["SELECT", "INSERT", "UPDATE", "DELETE", "TRUNCATE", "REFERENCES", "TRIGGER", GRANT_OPTION]
        }
        (Dialect::Postgres, Object::Column(..)) => vec!["SELECT", "INSERT", "UPDATE", "REFERENCES"],
        (Dialect::Postgres, Object::Routine { .. }) => vec!["EXECUTE", GRANT_OPTION],
        (Dialect::SqlServer, Object::Database(_)) => {
            let mut v = vec!["CONNECT", "SELECT", "INSERT", "UPDATE", "DELETE", "EXECUTE", "REFERENCES", "ALTER"];
            v.extend(["CREATE TABLE", "CREATE VIEW", "CREATE PROCEDURE", "CREATE FUNCTION", "VIEW DEFINITION", "CONTROL"]);
            v.push(GRANT_OPTION);
            v
        }
        (Dialect::SqlServer, Object::Table(..)) => {
            vec!["SELECT", "INSERT", "UPDATE", "DELETE", "REFERENCES", "ALTER", "VIEW DEFINITION", "CONTROL", GRANT_OPTION]
        }
        (Dialect::SqlServer, Object::Column(..)) => vec!["SELECT", "UPDATE", "REFERENCES"],
        (Dialect::SqlServer, Object::Routine { .. }) => {
            vec!["EXECUTE", "ALTER", "REFERENCES", "VIEW DEFINITION", "CONTROL", GRANT_OPTION]
        }
        (Dialect::Sqlite, _) => vec![],
    };
    v.dedup();
    v.into_iter().map(str::to_string).collect()
}

pub async fn list_accounts(conn: &mut Connection) -> Result<Vec<Account>> {
    let sql = match conn.dialect() {
        Dialect::MySql => "SELECT User, Host FROM mysql.user ORDER BY User, Host",
        Dialect::Postgres => "SELECT rolname, '' FROM pg_roles WHERE left(rolname, 3) <> 'pg_' ORDER BY 1",
        Dialect::SqlServer => {
            "SELECT name, N'' FROM sys.server_principals WHERE type IN ('S', 'U', 'G') AND name NOT LIKE '##%' ORDER BY name"
        }
        Dialect::Sqlite => return Err(crate::engine::unsupported(crate::profile::EngineKind::Sqlite, "user management")),
    };
    Ok(rows(conn, sql).await?.iter().map(|r| Account { user: at(r, 0), host: at(r, 1) }).collect())
}

/// Routines of a database as `(name, is_procedure)`, named as in [`Object`].
pub async fn routines(conn: &mut Connection, db: &str) -> Result<Vec<(String, bool)>> {
    if conn.dialect() == Dialect::Postgres {
        let q = format!(
            "SELECT p.proname || '(' || pg_get_function_identity_arguments(p.oid) || ')', p.prokind = 'p' FROM pg_proc p \
             JOIN pg_namespace n ON n.oid = p.pronamespace WHERE n.nspname = {} ORDER BY 1",
            Dialect::Postgres.quote_literal(db)
        );
        return Ok(rows(conn, &q).await?.iter().map(|r| (at(r, 0), truthy(&at(r, 1)))).collect());
    }
    let o = conn.list_objects(db).await?;
    let mut v: Vec<(String, bool)> = o.procedures.into_iter().map(|r| (r.name, true)).collect();
    v.extend(o.functions.into_iter().map(|r| (r.name, false)));
    Ok(v)
}

// ---------------------------------------------------------------------------
// MySQL grants
// ---------------------------------------------------------------------------

/// `_` and `%` are wildcards in database grants; keep a real name literal.
pub fn escape_pattern(db: &str) -> String {
    db.replace('\\', "\\\\").replace('_', "\\_").replace('%', "\\%")
}

/// The database a stored pattern names, if it names exactly one.
pub fn unescape_pattern(p: &str) -> String {
    let mut out = String::new();
    let mut it = p.chars();
    while let Some(c) = it.next() {
        match c {
            '\\' => out.extend(it.next()),
            c => out.push(c),
        }
    }
    out
}

/// The key to use for a database's grants: the pattern already stored, or the
/// escaped name.
pub fn database_key(s: &Server, grants: &Grants, db: &str) -> String {
    if !s.mysql() {
        return db.to_string();
    }
    let stored = grants.keys().find_map(|o| match o {
        Object::Database(p) if unescape_pattern(p) == db => Some(p.clone()),
        _ => None,
    });
    stored.unwrap_or_else(|| escape_pattern(db))
}

/// Split a quoted or bare name from the start of `s`.
fn take_name(s: &str) -> Option<(String, &str)> {
    let first = s.chars().next()?;
    if first == '`' || first == '"' {
        let mut out = String::new();
        let mut it = s.char_indices().skip(1).peekable();
        while let Some((i, c)) = it.next() {
            if c != first {
                out.push(c);
            } else if it.peek().is_some_and(|n| n.1 == first) {
                out.push(first);
                it.next();
            } else {
                return Some((out, &s[i + 1..]));
            }
        }
        None
    } else {
        let end = s.find(['.', ' ']).unwrap_or(s.len());
        Some((s[..end].to_string(), &s[end..]))
    }
}

/// Read one `SHOW GRANTS` line into `out`. Lines that grant no privilege on an
/// object (roles, proxy, partial revokes) are ignored.
pub fn parse_grant(s: &Server, line: &str, out: &mut Grants) {
    let Some(rest) = line.strip_prefix("GRANT ") else { return };
    // Privileges, each with an optional column list, up to ` ON `.
    let mut privs: Vec<(String, Vec<String>)> = Vec::new();
    let mut rest = rest;
    loop {
        let end = rest.find([',', '(']).unwrap_or(rest.len());
        let on = rest.find(" ON ").unwrap_or(rest.len());
        let name = rest[..end.min(on)].trim().to_ascii_uppercase();
        if on < end {
            privs.push((name, Vec::new()));
            rest = &rest[on + 4..];
            break;
        }
        let mut columns = Vec::new();
        if rest[end..].starts_with('(') {
            rest = &rest[end + 1..];
            loop {
                let Some((c, r)) = take_name(rest.trim_start()) else { return };
                columns.push(c);
                rest = r.trim_start();
                match rest.strip_prefix(',') {
                    Some(r) => rest = r,
                    None => break,
                }
            }
            let Some(r) = rest.strip_prefix(')') else { return };
            rest = r.trim_start();
        } else {
            rest = &rest[end..];
        }
        privs.push((name, columns));
        if let Some(r) = rest.strip_prefix(',') {
            rest = r.trim_start();
        } else if let Some(r) = rest.trim_start().strip_prefix("ON ") {
            rest = r;
            break;
        } else {
            return;
        }
    }
    let mut routine = None;
    for (word, is_procedure) in [("PROCEDURE ", true), ("FUNCTION ", false)] {
        if let Some(r) = rest.strip_prefix(word) {
            routine = Some(is_procedure);
            rest = r;
        }
    }
    rest = rest.strip_prefix("TABLE ").unwrap_or(rest);
    let Some((db, r)) = take_name(rest) else { return };
    let Some(r) = r.strip_prefix('.') else { return };
    let Some((name, tail)) = take_name(r) else { return };
    if !tail.starts_with(" TO ") {
        return;
    }
    let object = match (db.as_str(), name.as_str(), routine) {
        (_, _, Some(procedure)) => Object::Routine { database: db.clone(), name, procedure },
        ("*", "*", _) => Object::Global,
        (_, "*", _) => Object::Database(db.clone()),
        _ => Object::Table(db.clone(), name),
    };
    let level = privileges(s, &object);
    for (p, columns) in privs {
        if !columns.is_empty() {
            if let Object::Table(d, t) = &object {
                for c in columns {
                    out.entry(Object::Column(d.clone(), t.clone(), c)).or_default().insert(p.clone());
                }
            }
        } else if p == "ALL PRIVILEGES" || p == "ALL" {
            out.entry(object.clone()).or_default().extend(level.iter().filter(|p| *p != GRANT_OPTION).cloned());
        } else if p != "USAGE" && p != "PROXY" && !p.is_empty() {
            out.entry(object.clone()).or_default().insert(p);
        }
    }
    if tail.contains("GRANT OPTION") {
        out.entry(object).or_default().insert(GRANT_OPTION.into());
    }
}

// ---------------------------------------------------------------------------
// Reading grants
// ---------------------------------------------------------------------------

/// SQL Server table names are `schema.table` outside `dbo`.
fn ms_name(schema: &str, name: &str) -> String {
    if schema.eq_ignore_ascii_case("dbo") && !name.contains('.') {
        name.to_string()
    } else {
        format!("{schema}.{name}")
    }
}

/// The privileges an account holds now.
pub async fn grants(conn: &mut Connection, s: &Server, a: &Account) -> Result<Grants> {
    let mut out = Grants::new();
    match s.dialect {
        Dialect::MySql => {
            for r in rows(conn, &format!("SHOW GRANTS FOR {}", s.name(a))).await? {
                parse_grant(s, &at(&r, 0), &mut out);
            }
            // SHOW GRANTS leaves column grants out under ALL PRIVILEGES.
            let grantee = s.dialect.quote_literal(&format!("'{}'@'{}'", a.user, a.host));
            let q = format!(
                "SELECT TABLE_SCHEMA, TABLE_NAME, COLUMN_NAME, PRIVILEGE_TYPE FROM information_schema.COLUMN_PRIVILEGES \
                 WHERE GRANTEE = {grantee}"
            );
            for r in rows(conn, &q).await? {
                let o = Object::Column(at(&r, 0), at(&r, 1), at(&r, 2));
                out.entry(o).or_default().insert(at(&r, 3).to_ascii_uppercase());
            }
        }
        Dialect::Postgres => pg_grants(conn, a, &mut out).await?,
        Dialect::SqlServer => ms_grants(conn, s, a, &mut out).await?,
        Dialect::Sqlite => {}
    }
    Ok(out)
}

fn add(out: &mut Grants, o: Object, privilege: &str, grantable: bool) {
    let set = out.entry(o).or_default();
    set.insert(privilege.to_string());
    if grantable {
        set.insert(GRANT_OPTION.to_string());
    }
}

async fn pg_grants(conn: &mut Connection, a: &Account, out: &mut Grants) -> Result<()> {
    let role = Dialect::Postgres.quote_literal(&a.user);
    let columns: Vec<&str> = PG_ROLE_FLAGS.iter().map(|f| f.1).collect();
    let flags = rows(conn, &format!("SELECT {} FROM pg_roles WHERE rolname = {role}", columns.join(", "))).await?;
    if let Some(r) = flags.first() {
        for (i, f) in PG_ROLE_FLAGS.iter().enumerate() {
            if truthy(&at(r, i)) {
                add(out, Object::Global, f.0, false);
            }
        }
    }
    let me = format!("(SELECT oid FROM pg_roles WHERE rolname = {role})");
    let user_schemas = "n.nspname NOT LIKE 'pg\\_%' AND n.nspname <> 'information_schema'";
    let q = format!(
        "SELECT 'S', n.nspname, '', '', x.privilege_type, x.is_grantable FROM pg_namespace n, aclexplode(n.nspacl) x \
         WHERE x.grantee = {me} AND {user_schemas} \
         UNION ALL SELECT 'T', n.nspname, c.relname, '', x.privilege_type, x.is_grantable FROM pg_class c \
         JOIN pg_namespace n ON n.oid = c.relnamespace, aclexplode(c.relacl) x \
         WHERE x.grantee = {me} AND {user_schemas} AND c.relkind IN ('r', 'v', 'm', 'p', 'f') \
         UNION ALL SELECT 'C', n.nspname, c.relname, a.attname, x.privilege_type, x.is_grantable FROM pg_attribute a \
         JOIN pg_class c ON c.oid = a.attrelid JOIN pg_namespace n ON n.oid = c.relnamespace, aclexplode(a.attacl) x \
         WHERE x.grantee = {me} AND {user_schemas} AND NOT a.attisdropped \
         UNION ALL SELECT CASE WHEN p.prokind = 'p' THEN 'P' ELSE 'F' END, n.nspname, \
         p.proname || '(' || pg_get_function_identity_arguments(p.oid) || ')', '', x.privilege_type, x.is_grantable \
         FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace, aclexplode(p.proacl) x \
         WHERE x.grantee = {me} AND {user_schemas}"
    );
    for r in rows(conn, &q).await? {
        let (db, name) = (at(&r, 1), at(&r, 2));
        let o = match at(&r, 0).as_str() {
            "S" => Object::Database(db),
            "T" => Object::Table(db, name),
            "C" => Object::Column(db, name, at(&r, 3)),
            k => Object::Routine { database: db, name, procedure: k == "P" },
        };
        let grantable = truthy(&at(&r, 5)) && !matches!(o, Object::Column(..));
        add(out, o, &at(&r, 4), grantable);
    }
    Ok(())
}

async fn ms_grants(conn: &mut Connection, s: &Server, a: &Account, out: &mut Grants) -> Result<()> {
    let login = format!("N{}", s.dialect.quote_literal(&a.user));
    let q = format!(
        "SELECT permission_name, state FROM sys.server_permissions \
         WHERE class = 100 AND state IN ('G', 'W') AND grantee_principal_id = SUSER_ID({login})"
    );
    for r in rows(conn, &q).await? {
        add(out, Object::Global, &at(&r, 0), at(&r, 1) == "W");
    }
    for db in conn.list_databases().await? {
        let d = s.dialect.quote_ident(&db.name);
        let q = format!(
            "SELECT p.class, p.permission_name, p.state, o.type, sch.name, o.name, c.name \
             FROM {d}.sys.database_permissions p \
             JOIN {d}.sys.database_principals u ON u.principal_id = p.grantee_principal_id \
             LEFT JOIN {d}.sys.objects o ON p.class = 1 AND o.object_id = p.major_id \
             LEFT JOIN {d}.sys.schemas sch ON sch.schema_id = o.schema_id \
             LEFT JOIN {d}.sys.columns c ON p.class = 1 AND c.object_id = p.major_id AND c.column_id = p.minor_id \
             WHERE u.sid = SUSER_SID({login}) AND p.state IN ('G', 'W') AND p.class IN (0, 1)"
        );
        // A database we may not look into has nothing to show.
        let Ok(found) = rows(conn, &q).await else { continue };
        for r in found {
            let database = db.name.clone();
            let (class, kind, schema, name, column) = (at(&r, 0), at(&r, 3), at(&r, 4), at(&r, 5), at(&r, 6));
            let o = match (class.as_str(), kind.trim()) {
                ("0", _) => Object::Database(database),
                (_, "U" | "V") if column.is_empty() => Object::Table(database, ms_name(&schema, &name)),
                (_, "U" | "V") => Object::Column(database, ms_name(&schema, &name), column),
                (_, "P" | "PC") => Object::Routine { database, name: ms_name(&schema, &name), procedure: true },
                (_, "FN" | "IF" | "TF" | "FS" | "FT" | "AF") => {
                    Object::Routine { database, name: ms_name(&schema, &name), procedure: false }
                }
                _ => continue,
            };
            let grantable = at(&r, 2) == "W" && !matches!(o, Object::Column(..));
            add(out, o, &at(&r, 1), grantable);
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Changing grants
// ---------------------------------------------------------------------------

/// The `ON ...` target of a statement.
fn target(s: &Server, o: &Object) -> Result<String> {
    let d = s.dialect;
    let q = |x: &str| d.quote_ident(x);
    let ms = |t: &str| {
        let (schema, name) = t.split_once('.').unwrap_or(("dbo", t));
        format!("OBJECT::{}.{}", q(schema), q(name))
    };
    Ok(match (d, o) {
        (Dialect::MySql, Object::Global) => "*.*".into(),
        (Dialect::MySql, Object::Database(p)) => format!("{}.*", q(p)),
        (Dialect::MySql, Object::Table(db, t) | Object::Column(db, t, _)) => format!("{}.{}", q(db), q(t)),
        (Dialect::MySql, Object::Routine { database, name, procedure }) => {
            format!("{} {}.{}", if *procedure { "PROCEDURE" } else { "FUNCTION" }, q(database), q(name))
        }
        (Dialect::Postgres, Object::Database(db)) => format!("SCHEMA {}", q(db)),
        (Dialect::Postgres, Object::Table(db, t) | Object::Column(db, t, _)) => format!("TABLE {}.{}", q(db), q(t)),
        (Dialect::Postgres, Object::Routine { database, name, .. }) => {
            // The argument types come from the server's catalog.
            let (f, args) = name.split_once('(').unwrap_or((name, ")"));
            if args.contains(';') {
                return Err(Error::invalid(format!("Unsupported routine signature: {name}")));
            }
            format!("ROUTINE {}.{}({args}", q(database), q(f))
        }
        (Dialect::SqlServer, Object::Table(_, t)) => ms(t),
        // The third field holds the quoted column list here.
        (Dialect::SqlServer, Object::Column(_, t, columns)) => format!("{} ({columns})", ms(t)),
        (Dialect::SqlServer, Object::Routine { name, .. }) => ms(name),
        _ => String::new(),
    })
}

/// GRANT or REVOKE statements for one object; `columns` holds the column
/// lists of column privileges.
fn statement(s: &Server, a: &Account, o: &Object, verb: &str, list: &str, with_option: bool) -> Result<String> {
    let grant = verb == "GRANT";
    let on = target(s, o)?;
    let on = if on.is_empty() { String::new() } else { format!(" ON {on}") };
    let to = if grant { "TO" } else { "FROM" };
    let option = if with_option && grant { " WITH GRANT OPTION" } else { "" };
    if s.dialect != Dialect::SqlServer {
        return Ok(format!("{verb} {list}{on} {to} {}{option}", s.name(a)));
    }
    // SQL Server: run where the permission lives, for the login's user there.
    let cascade = if grant { "" } else { " CASCADE" };
    let lit = |x: &str| format!("N{}", Dialect::SqlServer.quote_literal(x));
    let database = match o {
        Object::Global => None,
        Object::Database(d) | Object::Table(d, _) | Object::Column(d, _, _) | Object::Routine { database: d, .. } => Some(d),
    };
    let head = format!("{verb} {list}{on} {to} ");
    let tail = format!("{option}{cascade}");
    Ok(match database {
        None => format!("EXEC master.sys.sp_executesql {}", lit(&format!("{head}{}{tail}", s.name(a)))),
        Some(db) => {
            let login = lit(&a.user);
            let create = lit(&format!("CREATE USER {} FOR LOGIN {}", s.name(a), s.name(a)));
            let batch = format!(
                "DECLARE @u sysname = (SELECT name FROM sys.database_principals WHERE sid = SUSER_SID({login})); \
                 IF @u IS NULL BEGIN EXEC ({create}); SET @u = {login} END; \
                 DECLARE @s nvarchar(max) = {} + QUOTENAME(@u) + {}; EXEC (@s)",
                lit(&head),
                lit(&tail)
            );
            format!("EXEC {}.sys.sp_executesql {}", s.dialect.quote_ident(db), lit(&batch))
        }
    })
}

fn check(s: &Server, o: &Object, set: &BTreeSet<String>) -> Result<()> {
    let known = privileges(s, o);
    for p in set {
        // Privileges the server itself reported are fine too.
        if !known.contains(p) && (p.is_empty() || !p.chars().all(|c| c.is_ascii_uppercase() || c == '_' || c == ' ')) {
            return Err(Error::invalid(format!("Unknown privilege '{p}'")));
        }
    }
    Ok(())
}

/// Column privileges of one table, `privilege -> columns`.
type ByTable = BTreeMap<(String, String), BTreeMap<String, Vec<String>>>;

/// The statements that turn the privileges `old` into `new`, revokes first.
pub fn changes(s: &Server, a: &Account, old: &Grants, new: &Grants) -> Result<Vec<String>> {
    let empty = BTreeSet::new();
    let objects: BTreeSet<&Object> = old.keys().chain(new.keys()).collect();
    let (mut revokes, mut grants) = (Vec::new(), Vec::new());
    let (mut col_revoke, mut col_grant) = (ByTable::new(), ByTable::new());
    for o in objects {
        let before = old.get(o).unwrap_or(&empty);
        let after = new.get(o).unwrap_or(&empty);
        check(s, o, after)?;
        let added: Vec<&String> = after.difference(before).collect();
        let removed: Vec<&String> = before.difference(after).collect();
        if let Object::Column(db, t, c) = o {
            // Revoking on the table takes the column privilege with it (on
            // SQL Server granting does too), so it has to be written again.
            let table = Object::Table(db.clone(), t.clone());
            let (b, a2) = (old.get(&table).unwrap_or(&empty), new.get(&table).unwrap_or(&empty));
            let mut lost: BTreeSet<&String> = b.difference(a2).collect();
            if s.dialect == Dialect::SqlServer {
                lost.extend(a2.difference(b));
            }
            let kept: BTreeSet<&String> = before.iter().filter(|p| !lost.contains(p)).collect();
            let added: Vec<&String> = after.iter().filter(|p| !kept.contains(p)).collect();
            let removed: Vec<&String> = kept.iter().filter(|p| !after.contains(**p)).copied().collect();
            for (map, list) in [(&mut col_revoke, &removed), (&mut col_grant, &added)] {
                for p in list.iter().filter(|p| p.as_str() != GRANT_OPTION) {
                    map.entry((db.clone(), t.clone())).or_default().entry((*p).clone()).or_default().push(c.clone());
                }
            }
            continue;
        }
        // Role attributes of PostgreSQL are not GRANTed.
        if s.dialect == Dialect::Postgres && *o == Object::Global {
            let flags: Vec<String> = PG_ROLE_FLAGS
                .iter()
                .filter_map(|f| {
                    if added.iter().any(|p| *p == f.0) {
                        Some(f.2.to_string())
                    } else {
                        removed.iter().any(|p| *p == f.0).then(|| format!("NO{}", f.2))
                    }
                })
                .collect();
            if !flags.is_empty() {
                grants.push(format!("ALTER ROLE {} WITH {}", s.name(a), flags.join(" ")));
            }
            continue;
        }
        let join = |v: &[&String]| v.iter().filter(|p| p.as_str() != GRANT_OPTION).map(|p| p.as_str()).collect::<Vec<_>>().join(", ");
        let option_added = added.iter().any(|p| *p == GRANT_OPTION);
        let option_removed = removed.iter().any(|p| *p == GRANT_OPTION);
        let gone = join(&removed);
        if !gone.is_empty() {
            revokes.push(statement(s, a, o, "REVOKE", &gone, false)?);
        }
        let held: Vec<&String> = after.iter().collect();
        if option_removed {
            if s.mysql() {
                revokes.push(statement(s, a, o, "REVOKE", GRANT_OPTION, false)?);
            } else if !join(&held).is_empty() {
                revokes.push(statement(s, a, o, "REVOKE GRANT OPTION FOR", &join(&held), false)?);
            }
        }
        let mut list = join(&added);
        // Elsewhere the option belongs to each privilege: grant them again.
        if option_added && !s.mysql() {
            list = join(&held);
        }
        let with_option = after.contains(GRANT_OPTION);
        if list.is_empty() && option_added && s.mysql() {
            list = "USAGE".into();
        }
        if !list.is_empty() {
            grants.push(statement(s, a, o, "GRANT", &list, with_option && (option_added || !s.mysql()))?);
        }
    }
    for (map, verb, out) in [(col_revoke, "REVOKE", &mut revokes), (col_grant, "GRANT", &mut grants)] {
        for ((db, table), privs) in map {
            let list = privs.into_iter().map(|(p, cols)| {
                let cols: Vec<String> = cols.iter().map(|c| s.dialect.quote_ident(c)).collect();
                (p, cols.join(", "))
            });
            if s.dialect == Dialect::SqlServer {
                // T-SQL names the columns after the object, one privilege each.
                for (p, cols) in list {
                    let o = Object::Column(db.clone(), table.clone(), cols);
                    out.push(statement(s, a, &o, verb, &p, false)?);
                }
            } else {
                let list: Vec<String> = list.map(|(p, cols)| format!("{p} ({cols})")).collect();
                let o = Object::Column(db, table, String::new());
                out.push(statement(s, a, &o, verb, &list.join(", "), false)?);
            }
        }
    }
    revokes.extend(grants);
    Ok(revokes)
}

// ---------------------------------------------------------------------------
// Accounts
// ---------------------------------------------------------------------------

/// Settings of an account that can be edited.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settings {
    /// Authentication plugin; empty = server default.
    pub plugin: String,
    pub queries_per_hour: u64,
    pub updates_per_hour: u64,
    pub connections_per_hour: u64,
    /// Simultaneous connections (PostgreSQL: the connection limit, 0 = none).
    pub user_connections: u64,
    pub locked: bool,
    pub expired: bool,
}

pub async fn settings(conn: &mut Connection, s: &Server, a: &Account) -> Result<Settings> {
    let mut out = Settings::default();
    let d = s.dialect;
    match d {
        Dialect::MySql => {
            let q = format!(
                "SELECT plugin, max_questions, max_updates, max_connections, max_user_connections FROM mysql.user \
                 WHERE User = {} AND Host = {}",
                d.quote_literal(&a.user),
                d.quote_literal(&a.host)
            );
            if let Some(r) = rows(conn, &q).await?.first() {
                let n = |i| at(r, i).parse().unwrap_or(0);
                out.plugin = at(r, 0);
                (out.queries_per_hour, out.updates_per_hour, out.connections_per_hour, out.user_connections) = (n(1), n(2), n(3), n(4));
            }
            if s.has_lock() {
                let ddl = rows(conn, &format!("SHOW CREATE USER {}", s.name(a))).await?.first().map(|r| at(r, 0)).unwrap_or_default();
                out.locked = ddl.contains("ACCOUNT LOCK");
                let expire = ddl.split("PASSWORD EXPIRE").nth(1);
                out.expired = expire.is_some_and(|t| !["DEFAULT", "NEVER", "INTERVAL"].iter().any(|w| t.trim_start().starts_with(w)));
            }
        }
        Dialect::Postgres => {
            let q = format!("SELECT rolconnlimit FROM pg_roles WHERE rolname = {}", d.quote_literal(&a.user));
            if let Some(r) = rows(conn, &q).await?.first() {
                out.user_connections = at(r, 0).parse().unwrap_or(0);
            }
        }
        Dialect::SqlServer => {
            let q = format!("SELECT is_disabled FROM sys.server_principals WHERE name = N{}", d.quote_literal(&a.user));
            out.locked = rows(conn, &q).await?.first().is_some_and(|r| truthy(&at(r, 0)));
        }
        Dialect::Sqlite => {}
    }
    Ok(out)
}

fn validate(s: &Server, a: &Account) -> Result<()> {
    if a.user.is_empty() && !s.mysql() {
        return Err(Error::invalid("User name is required"));
    }
    if s.has_hosts() && a.host.is_empty() {
        return Err(Error::invalid("Host is required (use % for any host)"));
    }
    Ok(())
}

/// ` IDENTIFIED ...` of CREATE / ALTER USER. `password` of `None` keeps the
/// current one.
fn identified(s: &Server, plugin: &str, password: Option<&str>) -> Result<String> {
    if !plugin.is_empty() && !s.plugins.iter().any(|p| p == plugin) {
        return Err(Error::invalid(format!("Unknown authentication plugin '{plugin}'")));
    }
    let pw = password.map(|p| s.dialect.quote_literal(p));
    let plugin = if plugin.is_empty() { String::new() } else { s.dialect.quote_ident(plugin) };
    Ok(match (plugin.is_empty(), pw) {
        (true, None) => String::new(),
        (true, Some(pw)) => format!(" IDENTIFIED BY {pw}"),
        (false, None) if s.maria() => format!(" IDENTIFIED VIA {plugin}"),
        (false, None) => format!(" IDENTIFIED WITH {plugin}"),
        // MariaDB takes a password only for plugins that store one.
        (false, Some(pw)) if s.maria() => {
            if plugin.contains("native_password") || plugin.contains("old_password") || plugin.contains("ed25519") {
                format!(" IDENTIFIED VIA {plugin} USING PASSWORD({pw})")
            } else {
                format!(" IDENTIFIED VIA {plugin}")
            }
        }
        (false, Some(pw)) => format!(" IDENTIFIED WITH {plugin} BY {pw}"),
    })
}

/// Limit, lock and expiry clauses for what differs from `old`.
fn options(s: &Server, old: &Settings, new: &Settings) -> String {
    let mut out = String::new();
    let limits: Vec<String> = [
        ("MAX_QUERIES_PER_HOUR", old.queries_per_hour, new.queries_per_hour),
        ("MAX_UPDATES_PER_HOUR", old.updates_per_hour, new.updates_per_hour),
        ("MAX_CONNECTIONS_PER_HOUR", old.connections_per_hour, new.connections_per_hour),
        ("MAX_USER_CONNECTIONS", old.user_connections, new.user_connections),
    ]
    .iter()
    .filter(|l| l.1 != l.2)
    .map(|l| format!("{} {}", l.0, l.2))
    .collect();
    if s.has_limits() && !limits.is_empty() {
        out.push_str(&format!(" WITH {}", limits.join(" ")));
    }
    if s.mysql() && s.has_expire() && new.expired && !old.expired {
        out.push_str(" PASSWORD EXPIRE");
    }
    if s.mysql() && s.has_lock() && old.locked != new.locked {
        out.push_str(if new.locked { " ACCOUNT LOCK" } else { " ACCOUNT UNLOCK" });
    }
    out
}

pub fn create_sql(s: &Server, a: &Account, password: &str, new: &Settings) -> Result<Vec<String>> {
    validate(s, a)?;
    let name = s.name(a);
    Ok(match s.dialect {
        Dialect::MySql => {
            // A plugin without a stored password takes none.
            let pw = (!password.is_empty() || new.plugin.is_empty()).then_some(password);
            let old = Settings::default();
            vec![format!("CREATE USER {name}{}{}", identified(s, &new.plugin, pw)?, options(s, &old, new))]
        }
        Dialect::Postgres => {
            let mut sql = format!("CREATE ROLE {name} WITH LOGIN PASSWORD {}", s.dialect.quote_literal(password));
            if new.user_connections > 0 {
                sql.push_str(&format!(" CONNECTION LIMIT {}", new.user_connections));
            }
            vec![sql]
        }
        _ => {
            let mut v = vec![format!("CREATE LOGIN {name} WITH PASSWORD = N{}", s.dialect.quote_literal(password))];
            if new.locked {
                v.push(format!("ALTER LOGIN {name} DISABLE"));
            }
            v
        }
    })
}

/// Change the password, plugin, limits, lock and expiry of an account.
pub fn alter_sql(s: &Server, a: &Account, password: Option<&str>, old: &Settings, new: &Settings) -> Result<Vec<String>> {
    validate(s, a)?;
    let name = s.name(a);
    let mut out = Vec::new();
    match s.dialect {
        Dialect::MySql => {
            let plugin = if new.plugin != old.plugin || password.is_some() { new.plugin.as_str() } else { "" };
            let auth = identified(s, plugin, password)?;
            let opts = options(s, old, new);
            if !auth.is_empty() || !opts.is_empty() {
                out.push(format!("ALTER USER {name}{auth}{opts}"));
            }
        }
        Dialect::Postgres => {
            if let Some(p) = password {
                out.push(format!("ALTER ROLE {name} WITH PASSWORD {}", s.dialect.quote_literal(p)));
            }
            if old.user_connections != new.user_connections {
                let n = if new.user_connections == 0 { -1 } else { new.user_connections as i64 };
                out.push(format!("ALTER ROLE {name} WITH CONNECTION LIMIT {n}"));
            }
        }
        _ => {
            if let Some(p) = password {
                out.push(format!("ALTER LOGIN {name} WITH PASSWORD = N{}", s.dialect.quote_literal(p)));
            }
            if old.locked != new.locked {
                out.push(format!("ALTER LOGIN {name} {}", if new.locked { "DISABLE" } else { "ENABLE" }));
            }
        }
    }
    Ok(out)
}

pub fn rename_sql(s: &Server, a: &Account, to: &Account) -> Result<String> {
    validate(s, to)?;
    Ok(match s.dialect {
        Dialect::MySql => format!("RENAME USER {} TO {}", s.name(a), s.name(to)),
        Dialect::Postgres => format!("ALTER ROLE {} RENAME TO {}", s.name(a), s.name(to)),
        _ => format!("ALTER LOGIN {} WITH NAME = {}", s.name(a), s.name(to)),
    })
}

/// Delete an account. `held` is what it holds now: PostgreSQL refuses to drop
/// a role that still has privileges, and SQL Server keeps the database users.
pub fn drop_sql(s: &Server, a: &Account, held: &Grants) -> Result<Vec<String>> {
    let name = s.name(a);
    Ok(match s.dialect {
        Dialect::MySql => vec![format!("DROP USER {name}")],
        Dialect::Postgres => {
            let mut without = held.clone();
            without.retain(|o, _| *o == Object::Global);
            let mut v = changes(s, a, held, &without)?;
            v.push(format!("DROP ROLE {name}"));
            v
        }
        _ => {
            let lit = |x: &str| format!("N{}", s.dialect.quote_literal(x));
            let databases: BTreeSet<&String> = held
                .keys()
                .filter_map(|o| match o {
                    Object::Database(d) | Object::Table(d, _) | Object::Column(d, _, _) | Object::Routine { database: d, .. } => Some(d),
                    Object::Global => None,
                })
                .collect();
            let mut v: Vec<String> = databases
                .into_iter()
                .map(|db| {
                    let batch = format!(
                        "DECLARE @s nvarchar(max) = (SELECT N'DROP USER ' + QUOTENAME(name) FROM sys.database_principals \
                         WHERE sid = SUSER_SID({}) AND principal_id > 4); EXEC (@s)",
                        lit(&a.user)
                    );
                    format!("EXEC {}.sys.sp_executesql {}", s.dialect.quote_ident(db), lit(&batch))
                })
                .collect();
            v.push(format!("DROP LOGIN {name}"));
            v
        }
    })
}

/// Create `to` with the privileges `held` by another account.
pub fn clone_sql(s: &Server, to: &Account, password: &str, settings: &Settings, held: &Grants) -> Result<Vec<String>> {
    let mut v = create_sql(s, to, password, settings)?;
    v.extend(changes(s, to, &Grants::new(), held)?);
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(flavor: Flavor) -> Server {
        let dialect = match flavor {
            Flavor::Postgres => Dialect::Postgres,
            Flavor::SqlServer => Dialect::SqlServer,
            _ => Dialect::MySql,
        };
        Server {
            dialect,
            flavor,
            version: (11, 4, 0),
            global: ["SELECT", "INSERT", "RELOAD", "DELETE HISTORY", GRANT_OPTION].map(String::from).to_vec(),
            plugins: vec!["mysql_native_password".into(), "unix_socket".into()],
        }
    }

    fn acc() -> Account {
        Account { user: "o'brien".into(), host: "%".into() }
    }

    fn set(v: &[&str]) -> BTreeSet<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn show_grants_lines() {
        let s = server(Flavor::MariaDb);
        let mut g = Grants::new();
        for line in [
            "GRANT USAGE ON *.* TO `u`@`%` IDENTIFIED BY PASSWORD '*AB'",
            "GRANT RELOAD,BACKUP_ADMIN ON *.* TO `u`@`%`",
            r"GRANT ALL PRIVILEGES ON `my\_db`.* TO `u`@`%` WITH GRANT OPTION",
            "GRANT SELECT (`a`, `b``c`), INSERT (`a`), DELETE ON `d`.`t ON` TO `u`@`%`",
            "GRANT EXECUTE ON PROCEDURE `d`.`p` TO `u`@`%`",
            "GRANT `role`@`%` TO `u`@`%`",
            "GRANT PROXY ON ''@'%' TO `u`@`%`",
        ] {
            parse_grant(&s, line, &mut g);
        }
        assert_eq!(g[&Object::Global], set(&["RELOAD", "BACKUP_ADMIN"]));
        let db = &g[&Object::Database(r"my\_db".into())];
        assert!(db.contains("SELECT") && db.contains("DELETE HISTORY") && db.contains(GRANT_OPTION));
        assert_eq!(g[&Object::Column("d".into(), "t ON".into(), "a".into())], set(&["SELECT", "INSERT"]));
        assert_eq!(g[&Object::Column("d".into(), "t ON".into(), "b`c".into())], set(&["SELECT"]));
        assert_eq!(g[&Object::Table("d".into(), "t ON".into())], set(&["DELETE"]));
        assert_eq!(g[&Object::Routine { database: "d".into(), name: "p".into(), procedure: true }], set(&["EXECUTE"]));
        assert_eq!(g.len(), 6);
        assert_eq!(database_key(&s, &g, "my_db"), r"my\_db");
        assert_eq!(database_key(&s, &g, "o_x"), r"o\_x");
    }

    #[test]
    fn only_the_difference_is_written() {
        let s = server(Flavor::MySql);
        let t = Object::Table("d".into(), "t`x".into());
        let c = |n: &str| Object::Column("d".into(), "t".into(), n.into());
        let old = Grants::from([(t.clone(), set(&["SELECT", "INSERT", GRANT_OPTION])), (c("a"), set(&["SELECT"]))]);
        let new = Grants::from([(t.clone(), set(&["SELECT", "UPDATE"])), (c("a"), set(&["SELECT", "UPDATE"])), (c("b"), set(&["UPDATE"]))]);
        let v = changes(&s, &acc(), &old, &new).unwrap();
        assert_eq!(
            v,
            [
                "REVOKE INSERT ON `d`.`t``x` FROM 'o''brien'@'%'",
                "REVOKE GRANT OPTION ON `d`.`t``x` FROM 'o''brien'@'%'",
                "GRANT UPDATE ON `d`.`t``x` TO 'o''brien'@'%'",
                "GRANT UPDATE (`a`, `b`) ON `d`.`t` TO 'o''brien'@'%'",
            ]
        );
        assert!(changes(&s, &acc(), &new, &new).unwrap().is_empty());
        let only_option = Grants::from([(Object::Global, set(&[GRANT_OPTION]))]);
        assert_eq!(changes(&s, &acc(), &Grants::new(), &only_option).unwrap(), ["GRANT USAGE ON *.* TO 'o''brien'@'%' WITH GRANT OPTION"]);
        let bad = Grants::from([(Object::Global, set(&["SELECT; DROP"]))]);
        assert!(changes(&s, &acc(), &Grants::new(), &bad).is_err());
    }

    #[test]
    fn account_statements() {
        let s = server(Flavor::MariaDb);
        let new = Settings { plugin: "mysql_native_password".into(), queries_per_hour: 5, locked: true, ..Default::default() };
        assert_eq!(
            create_sql(&s, &acc(), "p'w", &new).unwrap(),
            ["CREATE USER 'o''brien'@'%' IDENTIFIED VIA `mysql_native_password` USING PASSWORD('p''w') \
              WITH MAX_QUERIES_PER_HOUR 5 ACCOUNT LOCK"]
        );
        assert!(alter_sql(&s, &acc(), None, &new, &new).unwrap().is_empty());
        let unlocked = Settings { locked: false, ..new.clone() };
        assert_eq!(alter_sql(&s, &acc(), None, &new, &unlocked).unwrap(), ["ALTER USER 'o''brien'@'%' ACCOUNT UNLOCK"]);
        let bad = Settings { plugin: "x".into(), ..Default::default() };
        assert!(create_sql(&s, &acc(), "p", &bad).is_err());
        assert!(create_sql(&s, &Account { user: "a".into(), host: "".into() }, "p", &Settings::default()).is_err());
    }
}
