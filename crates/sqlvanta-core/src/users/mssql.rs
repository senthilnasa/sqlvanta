//! SQL Server logins (server scope) and database users and roles (database
//! scope), with `GRANT`, `WITH GRANT OPTION` and `DENY`.
//!
//! Servers that do not show server principals (Azure SQL Database) report
//! [`Access::Unavailable`]; database users and roles work there too.

use std::collections::{BTreeMap, BTreeSet};

use super::{Kind, Permissions, Securable, State, States, Stmt, MASK};
use crate::db::users::{at, rows, truthy};
use crate::engine::{Connection, Dialect};
use crate::{Error, Result};

fn q(name: &str) -> String {
    Dialect::SqlServer.quote_ident(name)
}

fn lit(v: &str) -> String {
    format!("N{}", Dialect::SqlServer.quote_literal(v))
}

/// Run a statement in another database, leaving the connection where it is.
pub(crate) fn in_database(db: &str, sql: &str) -> String {
    format!("EXEC {}.sys.sp_executesql {}", q(db), lit(sql))
}

/// How much of the server's logins the connected account can see.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    Full,
    /// Only some logins are listed (no `VIEW ANY DEFINITION`).
    Limited,
    /// No server principals at all (Azure SQL Database).
    Unavailable,
}

#[derive(Debug, Clone)]
pub struct DatabaseEntry {
    pub name: String,
    /// Takes users with their own password.
    pub contained: bool,
}

#[derive(Debug, Clone)]
pub struct Server {
    pub databases: Vec<DatabaseEntry>,
    pub logins: Access,
    pub azure: bool,
    pub server_roles: Vec<String>,
    server_permissions: Vec<String>,
    database_permissions: Vec<String>,
    schema_permissions: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LoginKind {
    #[default]
    Sql,
    Windows,
    External,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginEntry {
    pub name: String,
    pub kind: LoginKind,
    pub disabled: bool,
}

/// What a database user is tied to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UserKind {
    /// A login of the server.
    #[default]
    Login,
    Windows,
    /// Its own password (contained database).
    Contained,
    WithoutLogin,
    /// Microsoft Entra ID.
    External,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrincipalEntry {
    pub name: String,
    pub role: bool,
    /// Built in: can be granted or be a member, not changed otherwise.
    pub fixed: bool,
    /// A user whose login no longer exists.
    pub orphaned: bool,
}

/// A user or role in one database.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DbState {
    pub db: String,
    /// Empty when the login has no user here.
    pub name: String,
    pub role: bool,
    pub kind: UserKind,
    pub login: String,
    pub default_schema: String,
    /// Roles it belongs to.
    pub member_of: BTreeSet<String>,
    /// Members of a role.
    pub members: BTreeSet<String>,
    pub perms: Permissions,
    pub orphaned: bool,
    pub fixed: bool,
    pub owned_schemas: Vec<String>,
    pub owned_roles: Vec<String>,
    /// `(schema, name)` of objects owned apart from their schema.
    pub owned_objects: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginState {
    pub name: String,
    pub kind: LoginKind,
    pub disabled: bool,
    pub default_database: String,
    pub check_policy: bool,
    pub check_expiration: bool,
    /// Locked out after failed attempts (read only).
    pub locked: bool,
    pub server_roles: BTreeSet<String>,
    /// Server permissions.
    pub perms: Permissions,
    /// The user of the login in each database.
    pub databases: BTreeMap<String, DbState>,
}

impl Default for LoginState {
    fn default() -> Self {
        LoginState {
            name: String::new(),
            kind: LoginKind::Sql,
            disabled: false,
            default_database: "master".into(),
            check_policy: true,
            check_expiration: false,
            locked: false,
            server_roles: BTreeSet::new(),
            perms: [(Securable::Server, implicit("CONNECT SQL"))].into(),
            databases: BTreeMap::new(),
        }
    }
}

/// What a new login or user holds without being asked.
fn implicit(privilege: &str) -> States {
    [(privilege.to_string(), State::Grant)].into()
}

async fn words(conn: &mut Connection, sql: &str) -> Result<Vec<String>> {
    Ok(rows(conn, sql).await?.iter().map(|r| at(r, 0)).collect())
}

pub async fn server(conn: &mut Connection) -> Result<Server> {
    let r = rows(conn, "SELECT CAST(SERVERPROPERTY('EngineEdition') AS int), DB_NAME()").await?;
    let r = r.first().ok_or_else(|| Error::Driver("empty server info".into()))?;
    let azure = matches!(at(r, 0).as_str(), "5" | "6" | "11");
    let current = at(r, 1);
    let mut logins = Access::Unavailable;
    if !azure && rows(conn, "SELECT TOP (1) name FROM sys.server_principals").await.is_ok() {
        let sql = "SELECT CASE WHEN HAS_PERMS_BY_NAME(NULL, NULL, 'VIEW ANY DEFINITION') = 1 \
                   OR HAS_PERMS_BY_NAME(NULL, NULL, 'ALTER ANY LOGIN') = 1 THEN 1 ELSE 0 END";
        logins = if words(conn, sql).await?.first().is_some_and(|v| truthy(v)) { Access::Full } else { Access::Limited };
    }
    // Azure SQL Database reaches no other database from here.
    let only = if azure { " AND name = DB_NAME()" } else { "" };
    let sql =
        format!("SELECT name, CAST(containment AS int) FROM sys.databases WHERE HAS_DBACCESS(name) = 1 AND state = 0{only} ORDER BY name");
    let mut databases: Vec<DatabaseEntry> =
        rows(conn, &sql).await?.iter().map(|r| DatabaseEntry { name: at(r, 0), contained: at(r, 1) != "0" || azure }).collect();
    if databases.is_empty() {
        databases.push(DatabaseEntry { name: current, contained: azure });
    }
    let server_roles = match logins {
        Access::Unavailable => Vec::new(),
        _ => words(conn, "SELECT name FROM sys.server_principals WHERE type = 'R' AND name <> 'public' ORDER BY name").await?,
    };
    let mut lists = Vec::new();
    for class in ["SERVER", "DATABASE", "SCHEMA"] {
        let sql = format!("SELECT permission_name FROM sys.fn_builtin_permissions('{class}') ORDER BY permission_name");
        lists.push(words(conn, &sql).await.unwrap_or_default());
    }
    let schema_permissions = lists.pop().unwrap_or_default();
    let database_permissions = lists.pop().unwrap_or_default();
    let server_permissions = lists.pop().unwrap_or_default();
    Ok(Server { databases, logins, azure, server_roles, server_permissions, database_permissions, schema_permissions })
}

pub async fn list_logins(conn: &mut Connection) -> Result<Vec<LoginEntry>> {
    let sql = "SELECT name, type, CAST(is_disabled AS int) FROM sys.server_principals \
               WHERE type IN ('S', 'U', 'G', 'E', 'X') AND name NOT LIKE '##%' ORDER BY name";
    let r = rows(conn, sql).await?;
    Ok(r.iter().map(|r| LoginEntry { name: at(r, 0), kind: login_kind(&at(r, 1)), disabled: truthy(&at(r, 2)) }).collect())
}

fn login_kind(t: &str) -> LoginKind {
    match t.trim() {
        "U" | "G" => LoginKind::Windows,
        "E" | "X" => LoginKind::External,
        _ => LoginKind::Sql,
    }
}

/// A user whose login is missing. Without the whole login list nobody is
/// called orphaned.
fn orphan_condition(server: &Server, d: &str) -> String {
    if server.logins != Access::Full {
        return "0".into();
    }
    // In a contained database Windows users need no login.
    format!(
        "CASE WHEN (u.authentication_type = 1 OR (u.authentication_type = 3 AND \
         (SELECT containment FROM sys.databases WHERE name = {}) = 0)) AND u.principal_id > 4 AND u.type <> 'G' \
         AND NOT EXISTS (SELECT 1 FROM sys.server_principals sp WHERE sp.sid = u.sid) THEN 1 ELSE 0 END",
        lit(d)
    )
}

/// Users and roles of a database, `public` and `guest` included.
pub async fn list_principals(conn: &mut Connection, server: &Server, db: &str) -> Result<Vec<PrincipalEntry>> {
    let d = q(db);
    let sql = format!(
        "SELECT u.name, u.type, CAST(u.is_fixed_role AS int), u.principal_id, {} FROM {d}.sys.database_principals u \
         WHERE u.type IN ('S', 'U', 'G', 'E', 'X', 'R') AND u.name NOT IN (N'sys', N'INFORMATION_SCHEMA') \
         ORDER BY CASE WHEN u.type = 'R' THEN 1 ELSE 0 END, u.name",
        orphan_condition(server, db)
    );
    let r = rows(conn, &sql).await?;
    Ok(r.iter()
        .map(|r| {
            let id: i64 = at(r, 3).parse().unwrap_or(0);
            PrincipalEntry {
                name: at(r, 0),
                role: at(r, 1).trim() == "R",
                // public, dbo and guest.
                fixed: truthy(&at(r, 2)) || id <= 2,
                orphaned: truthy(&at(r, 4)),
            }
        })
        .collect())
}

pub async fn schemas(conn: &mut Connection, db: &str) -> Result<Vec<String>> {
    let sql = format!(
        "SELECT name FROM {}.sys.schemas WHERE name NOT IN (N'sys', N'INFORMATION_SCHEMA', N'guest') \
         AND name NOT LIKE N'db[_]%' ORDER BY name",
        q(db)
    );
    words(conn, &sql).await
}

/// Tables, views and routines of one schema.
pub async fn schema_objects(conn: &mut Connection, db: &str, schema: &str) -> Result<Vec<(Kind, String)>> {
    let d = q(db);
    let sql = format!(
        "SELECT o.type, o.name FROM {d}.sys.objects o JOIN {d}.sys.schemas s ON s.schema_id = o.schema_id \
         WHERE s.name = {} AND o.is_ms_shipped = 0 AND o.type IN ('U', 'V', 'P', 'PC', 'FN', 'FS', 'AF', 'IF', 'TF', 'FT')",
        lit(schema)
    );
    let mut out: Vec<(Kind, String)> = rows(conn, &sql).await?.iter().filter_map(|r| Some((kind_of(&at(r, 0))?, at(r, 1)))).collect();
    out.sort();
    Ok(out)
}

fn kind_of(t: &str) -> Option<Kind> {
    Some(match t.trim() {
        "U" => Kind::Table,
        "V" => Kind::View,
        "P" | "PC" => Kind::Procedure,
        "FN" | "FS" | "AF" => Kind::Function,
        "IF" | "TF" | "FT" => Kind::TableFunction,
        _ => return None,
    })
}

pub async fn columns(conn: &mut Connection, db: &str, schema: &str, table: &str) -> Result<Vec<String>> {
    let d = q(db);
    let sql = format!(
        "SELECT c.name FROM {d}.sys.columns c JOIN {d}.sys.objects o ON o.object_id = c.object_id \
         JOIN {d}.sys.schemas s ON s.schema_id = o.schema_id WHERE s.name = {} AND o.name = {} ORDER BY c.column_id",
        lit(schema),
        lit(table)
    );
    words(conn, &sql).await
}

fn state_of(code: &str) -> Option<State> {
    match code.trim() {
        "G" => Some(State::Grant),
        "W" => Some(State::GrantOption),
        "D" => Some(State::Deny),
        _ => None,
    }
}

/// Read a user or role by name, or `None` when the database has none.
pub async fn principal(conn: &mut Connection, server: &Server, db: &str, name: &str) -> Result<Option<DbState>> {
    let d = q(db);
    let sql = format!(
        "SELECT u.principal_id, u.type, COALESCE(u.default_schema_name, N''), u.authentication_type, \
         COALESCE(SUSER_SNAME(u.sid), N''), {}, CAST(u.is_fixed_role AS int), u.name \
         FROM {d}.sys.database_principals u WHERE u.name = {}",
        orphan_condition(server, db),
        lit(name)
    );
    let found = rows(conn, &sql).await?;
    let Some(r) = found.first() else { return Ok(None) };
    let id: i64 = at(r, 0).parse().unwrap_or(-1);
    let role = at(r, 1).trim() == "R";
    let kind = match at(r, 3).as_str() {
        "0" => UserKind::WithoutLogin,
        "2" => UserKind::Contained,
        "3" => UserKind::Windows,
        "4" => UserKind::External,
        _ => UserKind::Login,
    };
    let orphaned = !role && truthy(&at(r, 5));
    let login = match kind {
        UserKind::Login | UserKind::Windows if !orphaned && !role => at(r, 4),
        _ => String::new(),
    };
    let mut out = DbState {
        db: db.to_string(),
        name: at(r, 7),
        role,
        kind,
        login,
        default_schema: at(r, 2),
        orphaned,
        fixed: truthy(&at(r, 6)) || id <= 2,
        ..Default::default()
    };
    for (other, mine, set) in
        [("role_principal_id", "member_principal_id", &mut out.member_of), ("member_principal_id", "role_principal_id", &mut out.members)]
    {
        let sql = format!(
            "SELECT p.name FROM {d}.sys.database_role_members m \
             JOIN {d}.sys.database_principals p ON p.principal_id = m.{other} WHERE m.{mine} = {id}"
        );
        set.extend(words(conn, &sql).await?);
    }
    out.owned_schemas = words(conn, &format!("SELECT name FROM {d}.sys.schemas WHERE principal_id = {id} AND schema_id <> {id}")).await?;
    if id == 1 {
        out.owned_schemas.clear();
    }
    let sql =
        format!("SELECT name FROM {d}.sys.database_principals WHERE type = 'R' AND owning_principal_id = {id} AND principal_id <> {id}");
    out.owned_roles = words(conn, &sql).await?;
    let sql = format!(
        "SELECT s.name, o.name FROM {d}.sys.objects o JOIN {d}.sys.schemas s ON s.schema_id = o.schema_id WHERE o.principal_id = {id}"
    );
    out.owned_objects = rows(conn, &sql).await?.iter().map(|r| (at(r, 0), at(r, 1))).collect();

    let sql = format!(
        "SELECT p.class, p.permission_name, p.state, o.type, COALESCE(s.name, sc.name), o.name, c.name \
         FROM {d}.sys.database_permissions p \
         LEFT JOIN {d}.sys.objects o ON p.class = 1 AND o.object_id = p.major_id \
         LEFT JOIN {d}.sys.schemas s ON s.schema_id = o.schema_id \
         LEFT JOIN {d}.sys.schemas sc ON p.class = 3 AND sc.schema_id = p.major_id \
         LEFT JOIN {d}.sys.columns c ON p.class = 1 AND c.object_id = p.major_id AND c.column_id = p.minor_id \
         WHERE p.grantee_principal_id = {id} AND p.class IN (0, 1, 3)"
    );
    for r in rows(conn, &sql).await? {
        let Some(state) = state_of(&at(&r, 2)) else { continue };
        let (class, schema, object, column) = (at(&r, 0), at(&r, 4), at(&r, 5), at(&r, 6));
        let db = db.to_string();
        let on = match class.as_str() {
            "0" => Securable::Database(db),
            "3" => Securable::Schema { db, schema },
            _ => match kind_of(&at(&r, 3)) {
                Some(_) if !column.is_empty() => Securable::Column { db, schema, table: object, column },
                Some(kind) => Securable::Object { db, schema, name: object, kind },
                None => continue,
            },
        };
        out.perms.entry(on).or_default().insert(at(&r, 1).trim().to_string(), state);
    }
    Ok(Some(out))
}

/// The user of a login in one database, blank when it has none.
async fn mapping(conn: &mut Connection, server: &Server, db: &str, login: &str, kind: LoginKind) -> Result<DbState> {
    let sql = format!("SELECT name FROM {}.sys.database_principals WHERE sid = SUSER_SID({})", q(db), lit(login));
    if let Some(name) = words(conn, &sql).await?.first() {
        // dbo can do everything and cannot be changed: nothing more to read.
        if name == "dbo" {
            return Ok(DbState { db: db.to_string(), name: name.clone(), login: login.to_string(), fixed: true, ..Default::default() });
        }
        if let Some(mut found) = principal(conn, server, db, name).await? {
            found.login = login.to_string();
            return Ok(found);
        }
    }
    let kind = match kind {
        LoginKind::Sql => UserKind::Login,
        LoginKind::Windows => UserKind::Windows,
        LoginKind::External => UserKind::External,
    };
    Ok(DbState { db: db.to_string(), kind, login: login.to_string(), ..Default::default() })
}

pub async fn login(conn: &mut Connection, server: &Server, name: &str) -> Result<LoginState> {
    let sql = format!(
        "SELECT p.type, CAST(p.is_disabled AS int), COALESCE(p.default_database_name, N''), \
         CAST(COALESCE(l.is_policy_checked, 0) AS int), CAST(COALESCE(l.is_expiration_checked, 0) AS int), \
         COALESCE(CAST(LOGINPROPERTY(p.name, 'IsLocked') AS int), 0), p.principal_id \
         FROM sys.server_principals p LEFT JOIN sys.sql_logins l ON l.principal_id = p.principal_id WHERE p.name = {}",
        lit(name)
    );
    let found = rows(conn, &sql).await?;
    let r = found.first().ok_or_else(|| Error::invalid(format!("Login {name} does not exist")))?;
    let kind = login_kind(&at(r, 0));
    let id: i64 = at(r, 6).parse().unwrap_or(-1);
    let mut out = LoginState {
        name: name.to_string(),
        kind,
        disabled: truthy(&at(r, 1)),
        default_database: at(r, 2),
        check_policy: truthy(&at(r, 3)),
        check_expiration: truthy(&at(r, 4)),
        locked: truthy(&at(r, 5)),
        server_roles: BTreeSet::new(),
        perms: Permissions::new(),
        databases: BTreeMap::new(),
    };
    let sql = format!(
        "SELECT r.name FROM sys.server_role_members m JOIN sys.server_principals r ON r.principal_id = m.role_principal_id \
         WHERE m.member_principal_id = {id}"
    );
    out.server_roles = words(conn, &sql).await?.into_iter().collect();
    let sql = format!("SELECT permission_name, state FROM sys.server_permissions WHERE class = 100 AND grantee_principal_id = {id}");
    for r in rows(conn, &sql).await? {
        if let Some(state) = state_of(&at(&r, 1)) {
            out.perms.entry(Securable::Server).or_default().insert(at(&r, 0).trim().to_string(), state);
        }
    }
    for db in &server.databases {
        // A database we may not look into has nothing to show.
        if let Ok(user) = mapping(conn, server, &db.name, name, kind).await {
            out.databases.insert(db.name.clone(), user);
        }
    }
    Ok(out)
}

/// Databases owned by a login; they stop `DROP LOGIN`.
pub async fn owned_databases(conn: &mut Connection, login: &str) -> Result<Vec<String>> {
    words(conn, &format!("SELECT name FROM sys.databases WHERE owner_sid = SUSER_SID({}) ORDER BY name", lit(login))).await
}

const TABLE: [&str; 10] =
    ["SELECT", "INSERT", "UPDATE", "DELETE", "REFERENCES", "ALTER", "CONTROL", "TAKE OWNERSHIP", "VIEW CHANGE TRACKING", "VIEW DEFINITION"];
const VIEW: [&str; 9] = ["SELECT", "INSERT", "UPDATE", "DELETE", "REFERENCES", "ALTER", "CONTROL", "TAKE OWNERSHIP", "VIEW DEFINITION"];
const PROCEDURE: [&str; 5] = ["EXECUTE", "ALTER", "CONTROL", "TAKE OWNERSHIP", "VIEW DEFINITION"];
const FUNCTION: [&str; 6] = ["EXECUTE", "REFERENCES", "ALTER", "CONTROL", "TAKE OWNERSHIP", "VIEW DEFINITION"];
const TABLE_FUNCTION: [&str; 6] = ["SELECT", "REFERENCES", "ALTER", "CONTROL", "TAKE OWNERSHIP", "VIEW DEFINITION"];
const COLUMN: [&str; 3] = ["SELECT", "UPDATE", "REFERENCES"];

/// The permissions that can be set on a securable.
pub fn privileges(server: &Server, on: &Securable) -> Vec<String> {
    let fixed: &[&str] = match on {
        Securable::Server => return server.server_permissions.clone(),
        Securable::Database(_) => return server.database_permissions.clone(),
        Securable::Schema { .. } => return server.schema_permissions.clone(),
        Securable::Column { .. } => &COLUMN,
        Securable::Object { kind, .. } => match kind {
            Kind::Table => &TABLE,
            Kind::View => &VIEW,
            Kind::Procedure => &PROCEDURE,
            Kind::Function => &FUNCTION,
            Kind::TableFunction => &TABLE_FUNCTION,
            Kind::Sequence | Kind::Type | Kind::Package => &[],
        },
        Securable::Default { .. } => &[],
    };
    fixed.iter().map(|s| s.to_string()).collect()
}

/// Only known permission words reach a statement.
fn check(server: &Server, on: &Securable, new: &States, old: &States) -> Result<()> {
    let known = privileges(server, on);
    for p in new.keys() {
        if !known.contains(p) && !old.contains_key(p) {
            return Err(Error::invalid(format!("Unknown permission '{p}' on {}", on.label())));
        }
    }
    Ok(())
}

/// ` ON ...` of a statement.
fn target(on: &Securable, columns: &str) -> String {
    let object = |s: &str, n: &str| format!(" ON OBJECT::{}.{}", q(s), q(n));
    match on {
        Securable::Schema { schema, .. } => format!(" ON SCHEMA::{}", q(schema)),
        Securable::Object { schema, name, .. } => object(schema, name),
        Securable::Column { schema, table, .. } => format!("{} ({columns})", object(schema, table)),
        _ => String::new(),
    }
}

/// How one permission gets from `old` to `new`: the statement's verb and tail.
fn step(old: Option<State>, new: Option<State>) -> (&'static str, &'static str) {
    let cascade = if old == Some(State::GrantOption) { " CASCADE" } else { "" };
    match new {
        None => ("REVOKE", cascade),
        Some(State::Deny) => ("DENY", cascade),
        Some(State::GrantOption) => ("GRANT", " WITH GRANT OPTION"),
        Some(State::Grant) if old == Some(State::GrantOption) => ("REVOKE GRANT OPTION FOR", " CASCADE"),
        Some(State::Grant) => ("GRANT", ""),
    }
}

/// Statements grouped by `(verb, tail, securable)`, permissions joined.
#[derive(Default)]
struct Batch(BTreeMap<(&'static str, &'static str, Securable, String), Vec<String>>);

impl Batch {
    fn add(&mut self, old: Option<State>, new: Option<State>, on: &Securable, column: &str, privilege: &str) {
        let (verb, tail) = step(old, new);
        self.0.entry((verb, tail, on.clone(), column.to_string())).or_default().push(privilege.to_string());
    }

    fn statements(self, who: &str, wrap: impl Fn(String) -> Stmt) -> Vec<Stmt> {
        self.0
            .into_iter()
            .map(|((verb, tail, on, columns), list)| {
                let to = if verb.starts_with("REVOKE") { "FROM" } else { "TO" };
                wrap(format!("{verb} {}{} {to} {}{tail}", list.join(", "), target(&on, &columns), q(who)))
            })
            .collect()
    }
}

/// Revokes, then grants and denies, that turn `old` into `new`.
fn permission_changes(server: &Server, who: &str, db: &str, old: &Permissions, new: &Permissions) -> Result<Vec<Stmt>> {
    let empty = States::new();
    let wrap = |sql: String| Stmt::in_db(db, sql);
    let (mut revokes, mut grants, mut col_revokes, mut col_grants) = <(Batch, Batch, Batch, Batch)>::default();
    let all: BTreeSet<&Securable> = old.keys().chain(new.keys()).collect();
    // Columns of one table are listed together: `(a, b)`.
    type Key = (Securable, String, Option<State>, Option<State>);
    let mut columns: BTreeMap<Key, Vec<String>> = BTreeMap::new();
    for on in all {
        let before = old.get(on).unwrap_or(&empty);
        let after = new.get(on).unwrap_or(&empty);
        check(server, on, after, before)?;
        let privileges: BTreeSet<&String> = before.keys().chain(after.keys()).collect();
        for p in privileges {
            let (b, a) = (before.get(p).copied(), after.get(p).copied());
            if let Securable::Column { db, schema, table, column } = on {
                // Changing the whole table rewrites its columns, so write
                // them again afterwards.
                let parent = |m: &Permissions| {
                    m.iter().find_map(|(k, v)| match k {
                        Securable::Object { schema: s, name, .. } if s == schema && name == table => v.get(p).copied(),
                        _ => None,
                    })
                };
                let table_changed = parent(old) != parent(new);
                if a == b && !(table_changed && a.is_some()) {
                    continue;
                }
                let whole = Securable::Column { db: db.clone(), schema: schema.clone(), table: table.clone(), column: String::new() };
                let b = if table_changed && a.is_some() { None } else { b };
                columns.entry((whole, p.clone(), b, a)).or_default().push(q(column));
            } else if a != b {
                let batch =
                    if a.is_none() || (a == Some(State::Grant) && b == Some(State::GrantOption)) { &mut revokes } else { &mut grants };
                batch.add(b, a, on, "", p);
            }
        }
    }
    for ((on, p, b, a), cols) in columns {
        let batch =
            if a.is_none() || (a == Some(State::Grant) && b == Some(State::GrantOption)) { &mut col_revokes } else { &mut col_grants };
        batch.add(b, a, &on, &cols.join(", "), &p);
    }
    let mut out = col_revokes.statements(who, wrap);
    out.extend(revokes.statements(who, wrap));
    out.extend(grants.statements(who, wrap));
    out.extend(col_grants.statements(who, wrap));
    Ok(out)
}

fn check_name(name: &str) -> Result<()> {
    if name.trim().is_empty() {
        return Err(Error::invalid("A name is required"));
    }
    if name.chars().count() > 128 || name.contains('\0') {
        return Err(Error::invalid("A name can be at most 128 characters"));
    }
    Ok(())
}

/// Statements that turn a user or role from `old` into `new`. A blank `old`
/// name creates it, a blank `new` name drops it.
pub fn principal_changes(server: &Server, old: &DbState, new: &DbState, password: Option<&str>) -> Result<Vec<Stmt>> {
    let db = &old.db;
    let mut out = Vec::new();
    if new.name.is_empty() {
        return Ok(if old.name.is_empty() { out } else { drop_principal(old) });
    }
    check_name(&new.name)?;
    let creating = old.name.is_empty();
    let who = if creating { new.name.clone() } else { old.name.clone() };
    let schema = new.default_schema.trim();
    let mut before = old.clone();
    if creating {
        let mut with = Vec::new();
        if !schema.is_empty() && !new.role && new.kind != UserKind::External {
            with.push(format!("DEFAULT_SCHEMA = {}", q(schema)));
        }
        let with_tail = |first: Option<String>| {
            let list: Vec<String> = first.into_iter().chain(with.clone()).collect();
            if list.is_empty() {
                String::new()
            } else {
                format!(" WITH {}", list.join(", "))
            }
        };
        let name = q(&new.name);
        out.push(if new.role {
            Stmt::in_db(db, format!("CREATE ROLE {name}"))
        } else {
            match new.kind {
                UserKind::Contained => {
                    let p = password.filter(|p| !p.is_empty()).ok_or_else(|| Error::invalid("A contained user needs a password"))?;
                    let tail = |p: &str| with_tail(Some(format!("PASSWORD = {}", lit(p))));
                    let mut s = Stmt::secret(p, MASK, |p| format!("CREATE USER {name}{}", tail(p)));
                    s.database = Some(db.clone());
                    s
                }
                UserKind::WithoutLogin => Stmt::in_db(db, format!("CREATE USER {name} WITHOUT LOGIN{}", with_tail(None))),
                UserKind::External => Stmt::in_db(db, format!("CREATE USER {name} FROM EXTERNAL PROVIDER")),
                UserKind::Login | UserKind::Windows => {
                    check_name(&new.login)?;
                    Stmt::in_db(db, format!("CREATE USER {name} FOR LOGIN {}{}", q(&new.login), with_tail(None)))
                }
            }
        });
        before = DbState { db: db.clone(), name: new.name.clone(), role: new.role, ..Default::default() };
        if !new.role {
            before.perms.insert(Securable::Database(db.clone()), implicit("CONNECT"));
        }
    } else {
        if !new.role && schema != old.default_schema && !schema.is_empty() {
            out.push(Stmt::in_db(db, format!("ALTER USER {} WITH DEFAULT_SCHEMA = {}", q(&who), q(schema))));
        }
        if let Some(p) = password.filter(|_| old.kind == UserKind::Contained) {
            let mut s = Stmt::secret(p, MASK, |p| format!("ALTER USER {} WITH PASSWORD = {}", q(&who), lit(p)));
            s.database = Some(db.clone());
            out.push(s);
        }
    }
    let member = |role: &str, member: &str, add: bool| {
        let verb = if add { "ADD" } else { "DROP" };
        Stmt::in_db(db, format!("ALTER ROLE {} {verb} MEMBER {}", q(role), q(member)))
    };
    out.extend(before.member_of.difference(&new.member_of).map(|r| member(r, &who, false)));
    out.extend(new.member_of.difference(&before.member_of).map(|r| member(r, &who, true)));
    out.extend(before.members.difference(&new.members).map(|m| member(&who, m, false)));
    out.extend(new.members.difference(&before.members).map(|m| member(&who, m, true)));
    out.extend(permission_changes(server, &who, db, &before.perms, &new.perms)?);
    if !creating && new.name != old.name {
        let kind = if old.role { "ROLE" } else { "USER" };
        out.push(Stmt::in_db(db, format!("ALTER {kind} {} WITH NAME = {}", q(&old.name), q(&new.name))));
    }
    Ok(out)
}

/// Drop a user or role. What it owns goes to `dbo` first, and what it passed
/// on is revoked, or the server refuses.
pub fn drop_principal(state: &DbState) -> Vec<Stmt> {
    let db = &state.db;
    let name = q(&state.name);
    let mut out: Vec<Stmt> = Vec::new();
    for (on, states) in &state.perms {
        let list: Vec<&str> = states.iter().filter(|s| *s.1 == State::GrantOption).map(|s| s.0.as_str()).collect();
        if let Securable::Column { column, .. } = on {
            if !list.is_empty() {
                out.push(Stmt::in_db(db, format!("REVOKE {}{} FROM {name} CASCADE", list.join(", "), target(on, &q(column)))));
            }
        } else if !list.is_empty() {
            out.push(Stmt::in_db(db, format!("REVOKE {}{} FROM {name} CASCADE", list.join(", "), target(on, ""))));
        }
    }
    for s in &state.owned_schemas {
        out.push(Stmt::in_db(db, format!("ALTER AUTHORIZATION ON SCHEMA::{} TO [dbo]", q(s))));
    }
    for r in &state.owned_roles {
        out.push(Stmt::in_db(db, format!("ALTER AUTHORIZATION ON ROLE::{} TO [dbo]", q(r))));
    }
    for (s, o) in &state.owned_objects {
        out.push(Stmt::in_db(db, format!("ALTER AUTHORIZATION ON OBJECT::{}.{} TO SCHEMA OWNER", q(s), q(o))));
    }
    if state.role {
        out.extend(state.members.iter().map(|m| Stmt::in_db(db, format!("ALTER ROLE {name} DROP MEMBER {}", q(m)))));
    }
    out.push(Stmt::in_db(db, format!("DROP {} {name}", if state.role { "ROLE" } else { "USER" })));
    out
}

/// Point a database user (usually an orphaned one) at a login.
pub fn remap(state: &DbState, login: &str) -> Result<Vec<Stmt>> {
    check_name(login)?;
    Ok(vec![Stmt::in_db(&state.db, format!("ALTER USER {} WITH LOGIN = {}", q(&state.name), q(login)))])
}

fn on_off(b: bool) -> &'static str {
    if b {
        "ON"
    } else {
        "OFF"
    }
}

/// Server roles and permissions, then the users in the databases.
fn login_rest(server: &Server, old: &LoginState, new: &LoginState, who: &str) -> Result<Vec<Stmt>> {
    let mut out = Vec::new();
    for (roles, verb) in [(old.server_roles.difference(&new.server_roles), "DROP"), (new.server_roles.difference(&old.server_roles), "ADD")]
    {
        out.extend(roles.map(|r| Stmt::new(format!("ALTER SERVER ROLE {} {verb} MEMBER {}", q(r), q(who)))));
    }
    // Server permissions can only be given from master.
    out.extend(permission_changes(server, who, "master", &old.perms, &new.perms)?);
    let blank = |db: &str| DbState { db: db.to_string(), ..Default::default() };
    for (db, user) in &new.databases {
        let before = old.databases.get(db).cloned().unwrap_or_else(|| blank(db));
        // dbo cannot be changed.
        if before.fixed {
            continue;
        }
        out.extend(principal_changes(server, &before, user, None)?);
    }
    Ok(out)
}

/// Statements that turn login `old` into `new`. A changed name renames last.
pub fn login_changes(server: &Server, old: &LoginState, new: &LoginState, password: Option<&str>, must_change: bool) -> Result<Vec<Stmt>> {
    check_name(&new.name)?;
    let name = q(&old.name);
    let mut out = Vec::new();
    let mut with = Vec::new();
    if new.default_database != old.default_database && !new.default_database.is_empty() {
        with.push(format!("DEFAULT_DATABASE = {}", q(&new.default_database)));
    }
    if old.kind == LoginKind::Sql {
        if new.check_policy != old.check_policy {
            with.push(format!("CHECK_POLICY = {}", on_off(new.check_policy)));
        }
        if new.check_expiration != old.check_expiration {
            with.push(format!("CHECK_EXPIRATION = {}", on_off(new.check_expiration)));
        }
    }
    if !with.is_empty() {
        out.push(Stmt::new(format!("ALTER LOGIN {name} WITH {}", with.join(", "))));
    }
    if let Some(p) = password {
        if must_change && !(new.check_policy && new.check_expiration) {
            return Err(Error::invalid("\"Must change password\" needs the password policy and expiration checks"));
        }
        let tail = if must_change { " MUST_CHANGE" } else { "" };
        out.push(Stmt::secret(p, MASK, |p| format!("ALTER LOGIN {name} WITH PASSWORD = {}{tail}", lit(p))));
    }
    if new.disabled != old.disabled {
        out.push(Stmt::new(format!("ALTER LOGIN {name} {}", if new.disabled { "DISABLE" } else { "ENABLE" })));
    }
    out.extend(login_rest(server, old, new, &old.name)?);
    if new.name != old.name {
        out.push(Stmt::new(format!("ALTER LOGIN {name} WITH NAME = {}", q(&new.name))));
    }
    Ok(out)
}

/// Create a login with everything `new` holds (also used to clone one).
pub fn create_login(server: &Server, new: &LoginState, password: Option<&str>, must_change: bool) -> Result<Vec<Stmt>> {
    check_name(&new.name)?;
    let name = q(&new.name);
    let database = if new.default_database.is_empty() { "master" } else { &new.default_database };
    let database = q(database);
    let first = match new.kind {
        LoginKind::Sql => {
            let p = password.filter(|p| !p.is_empty()).ok_or_else(|| Error::invalid("A password is required"))?;
            if new.check_expiration && !new.check_policy {
                return Err(Error::invalid("Password expiration needs the password policy"));
            }
            if must_change && !new.check_expiration {
                return Err(Error::invalid("\"Must change password\" needs the password policy and expiration checks"));
            }
            let tail = if must_change { " MUST_CHANGE" } else { "" };
            let (policy, expiry) = (on_off(new.check_policy), on_off(new.check_expiration));
            Stmt::secret(p, MASK, |p| {
                format!(
                    "CREATE LOGIN {name} WITH PASSWORD = {}{tail}, DEFAULT_DATABASE = {database}, \
                     CHECK_POLICY = {policy}, CHECK_EXPIRATION = {expiry}",
                    lit(p)
                )
            })
        }
        LoginKind::Windows => Stmt::new(format!("CREATE LOGIN {name} FROM WINDOWS WITH DEFAULT_DATABASE = {database}")),
        LoginKind::External => Stmt::new(format!("CREATE LOGIN {name} FROM EXTERNAL PROVIDER")),
    };
    let mut out = vec![first];
    if new.disabled {
        out.push(Stmt::new(format!("ALTER LOGIN {name} DISABLE")));
    }
    let empty = LoginState { name: new.name.clone(), kind: new.kind, ..Default::default() };
    out.extend(login_rest(server, &empty, new, &new.name)?);
    Ok(out)
}

/// A copy of `old` to create as `name`: the same roles and permissions, and a
/// user named after the login in each database where the original has one.
pub fn clone_login(old: &LoginState, name: &str) -> LoginState {
    let mut new = old.clone();
    new.name = name.to_string();
    new.databases.retain(|_, u| !u.name.is_empty() && !u.fixed);
    for u in new.databases.values_mut() {
        u.name = name.to_string();
        u.login = name.to_string();
    }
    new
}

/// Drop a login: hand over the databases it owns, remove its users, then it.
pub fn drop_login(state: &LoginState, owned_databases: &[String], drop_users: bool) -> Vec<Stmt> {
    let mut out: Vec<Stmt> =
        owned_databases.iter().map(|d| Stmt::new(format!("ALTER AUTHORIZATION ON DATABASE::{} TO [sa]", q(d)))).collect();
    if drop_users {
        for user in state.databases.values().filter(|u| !u.name.is_empty() && !u.fixed) {
            out.extend(drop_principal(user));
        }
    }
    out.push(Stmt::new(format!("DROP LOGIN {}", q(&state.name))));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server() -> Server {
        let list = |v: &[&str]| v.iter().map(|s| s.to_string()).collect();
        Server {
            databases: vec![],
            logins: Access::Full,
            azure: false,
            server_roles: vec![],
            server_permissions: list(&["CONNECT SQL", "VIEW SERVER STATE"]),
            database_permissions: list(&["CONNECT", "SELECT", "CREATE TABLE"]),
            schema_permissions: list(&["SELECT", "EXECUTE"]),
        }
    }

    fn states(v: &[(&str, State)]) -> States {
        v.iter().map(|(p, s)| (p.to_string(), *s)).collect()
    }

    fn seen(v: &[Stmt]) -> Vec<(&str, &str)> {
        v.iter().map(|s| (s.database.as_deref().unwrap_or("-"), s.shown.as_str())).collect()
    }

    #[test]
    fn grant_deny_and_revoke() {
        let table = Securable::Object { db: "d".into(), schema: "dbo".into(), name: "t]".into(), kind: Kind::Table };
        let column = |c: &str| Securable::Column { db: "d".into(), schema: "dbo".into(), table: "t]".into(), column: c.into() };
        let mut old = DbState { db: "d".into(), name: "u".into(), ..Default::default() };
        old.perms.insert(table.clone(), states(&[("SELECT", State::GrantOption), ("DELETE", State::Deny)]));
        old.perms.insert(column("a"), states(&[("UPDATE", State::Grant)]));
        let mut new = old.clone();
        new.perms.insert(table, states(&[("SELECT", State::Deny), ("INSERT", State::GrantOption), ("UPDATE", State::Grant)]));
        new.perms.insert(column("b"), states(&[("UPDATE", State::Grant)]));
        let v = principal_changes(&server(), &old, &new, None).unwrap();
        assert_eq!(
            seen(&v),
            [
                ("d", "REVOKE DELETE ON OBJECT::[dbo].[t]]] FROM [u]"),
                ("d", "DENY SELECT ON OBJECT::[dbo].[t]]] TO [u] CASCADE"),
                ("d", "GRANT UPDATE ON OBJECT::[dbo].[t]]] TO [u]"),
                ("d", "GRANT INSERT ON OBJECT::[dbo].[t]]] TO [u] WITH GRANT OPTION"),
                // Granting UPDATE on the table drops column grants.
                ("d", "GRANT UPDATE ON OBJECT::[dbo].[t]]] ([a], [b]) TO [u]"),
            ]
        );
        assert!(principal_changes(&server(), &new, &new, None).unwrap().is_empty());
        let mut bad = old.clone();
        bad.perms.insert(Securable::Database("d".into()), states(&[("SELECT TO x", State::Grant)]));
        assert!(principal_changes(&server(), &old, &bad, None).is_err());
    }

    #[test]
    fn a_new_login_with_a_user() {
        let mut new = LoginState { name: "o'b".into(), default_database: "d".into(), ..Default::default() };
        new.server_roles.insert("dbcreator".into());
        new.perms.clear();
        let user = DbState { db: "d".into(), name: "o'b".into(), login: "o'b".into(), default_schema: "s".into(), ..Default::default() };
        new.databases.insert("d".into(), user);
        let v = create_login(&server(), &new, Some("p'w"), false).unwrap();
        assert!(v[0].sql.contains("PASSWORD = N'p''w'"));
        assert_eq!(
            seen(&v),
            [
                ("-", "CREATE LOGIN [o'b] WITH PASSWORD = N'********', DEFAULT_DATABASE = [d], CHECK_POLICY = ON, CHECK_EXPIRATION = OFF"),
                ("-", "ALTER SERVER ROLE [dbcreator] ADD MEMBER [o'b]"),
                ("master", "REVOKE CONNECT SQL FROM [o'b]"),
                ("d", "CREATE USER [o'b] FOR LOGIN [o'b] WITH DEFAULT_SCHEMA = [s]"),
                // The new user has CONNECT already; it was not ticked.
                ("d", "REVOKE CONNECT FROM [o'b]"),
            ]
        );
    }

    #[test]
    fn windows_logins_and_drops() {
        let new = LoginState { name: "CORP\\ann".into(), kind: LoginKind::Windows, ..Default::default() };
        let v = create_login(&server(), &new, None, false).unwrap();
        assert_eq!(seen(&v), [("-", "CREATE LOGIN [CORP\\ann] FROM WINDOWS WITH DEFAULT_DATABASE = [master]")]);
        let user = DbState {
            db: "d".into(),
            name: "r".into(),
            role: true,
            members: ["m".to_string()].into(),
            owned_schemas: vec!["s".into()],
            ..Default::default()
        };
        assert_eq!(
            seen(&drop_principal(&user)),
            [("d", "ALTER AUTHORIZATION ON SCHEMA::[s] TO [dbo]"), ("d", "ALTER ROLE [r] DROP MEMBER [m]"), ("d", "DROP ROLE [r]")]
        );
        assert_eq!(super::super::preview(Dialect::SqlServer, &drop_principal(&user)).lines().next(), Some("USE [d];"));
    }
}
