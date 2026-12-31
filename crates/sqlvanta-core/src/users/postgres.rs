//! PostgreSQL roles: attributes, membership, privileges, default privileges
//! and ownership.
//!
//! Database privileges and roles belong to the whole server; schemas and what
//! is in them to the connected database.

use std::collections::{BTreeMap, BTreeSet};

use super::{DefaultKind, Kind, Permissions, Securable, State, States, Stmt, MASK};
use crate::db::users::{at, rows, truthy};
use crate::engine::{Connection, Dialect};
use crate::{Error, Result};

/// The pseudo role every role belongs to.
pub const PUBLIC: &str = "PUBLIC";

fn q(name: &str) -> String {
    Dialect::Postgres.quote_ident(name)
}

fn lit(v: &str) -> String {
    Dialect::Postgres.quote_literal(v)
}

const USER_SCHEMAS: &str = "n.nspname NOT LIKE 'pg\\_%' AND n.nspname <> 'information_schema'";
/// Types one can be granted: not arrays, not the row types of tables.
const USER_TYPES: &str = "t.typtype IN ('b', 'd', 'e', 'r', 'c') AND t.typcategory <> 'A' \
     AND NOT EXISTS (SELECT 1 FROM pg_class c WHERE c.oid = t.typrelid AND c.relkind <> 'c')";

#[derive(Debug, Clone)]
pub struct Server {
    pub major: u16,
    /// The connected database.
    pub database: String,
    pub current_user: String,
    pub databases: Vec<String>,
    pub schemas: Vec<String>,
}

impl Server {
    /// Membership has `INHERIT` and `SET` options of its own (16+).
    pub fn has_member_options(&self) -> bool {
        self.major >= 16
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleEntry {
    pub name: String,
    pub login: bool,
    /// Predefined roles (`pg_…`) can be granted but not changed.
    pub builtin: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attributes {
    pub login: bool,
    pub superuser: bool,
    pub createdb: bool,
    pub createrole: bool,
    pub inherit: bool,
    pub replication: bool,
    pub bypassrls: bool,
    /// -1 for no limit.
    pub connection_limit: i64,
    /// When the password stops working; empty for never.
    pub valid_until: String,
}

impl Default for Attributes {
    /// What `CREATE ROLE` gives, plus `LOGIN`.
    fn default() -> Self {
        Attributes {
            login: true,
            superuser: false,
            createdb: false,
            createrole: false,
            inherit: true,
            replication: false,
            bypassrls: false,
            connection_limit: -1,
            valid_until: String::new(),
        }
    }
}

impl Attributes {
    fn flags(&self) -> [(&'static str, bool); 7] {
        [
            ("LOGIN", self.login),
            ("SUPERUSER", self.superuser),
            ("CREATEDB", self.createdb),
            ("CREATEROLE", self.createrole),
            ("INHERIT", self.inherit),
            ("REPLICATION", self.replication),
            ("BYPASSRLS", self.bypassrls),
        ]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Membership {
    /// May grant the role to others.
    pub admin: bool,
    /// Has the role's privileges without `SET ROLE` (16+).
    pub inherit: bool,
    /// May `SET ROLE` to it (16+).
    pub set: bool,
}

impl Default for Membership {
    fn default() -> Self {
        Membership { admin: false, inherit: true, set: true }
    }
}

/// Everything about one role (or `PUBLIC`) that can be edited.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RoleState {
    pub name: String,
    pub public: bool,
    pub attributes: Attributes,
    /// Roles this one belongs to.
    pub member_of: BTreeMap<String, Membership>,
    /// Roles that belong to this one.
    pub members: BTreeMap<String, Membership>,
    pub perms: Permissions,
}

pub async fn server(conn: &mut Connection) -> Result<Server> {
    let r = rows(conn, "SELECT current_setting('server_version_num'), current_database()::text, current_user::text").await?;
    let r = r.first().ok_or_else(|| Error::Driver("empty server info".into()))?;
    let major = (at(r, 0).parse::<u32>().unwrap_or(0) / 10_000) as u16;
    let databases = rows(conn, "SELECT datname::text FROM pg_database WHERE NOT datistemplate AND datallowconn ORDER BY 1").await?;
    let schemas = rows(conn, &format!("SELECT n.nspname::text FROM pg_namespace n WHERE {USER_SCHEMAS} ORDER BY 1")).await?;
    Ok(Server {
        major,
        database: at(r, 1),
        current_user: at(r, 2),
        databases: databases.iter().map(|r| at(r, 0)).collect(),
        schemas: schemas.iter().map(|r| at(r, 0)).collect(),
    })
}

pub async fn list_roles(conn: &mut Connection) -> Result<Vec<RoleEntry>> {
    let sql = "SELECT rolname::text, rolcanlogin::text, (left(rolname, 3) = 'pg_')::text FROM pg_roles ORDER BY 3, 1";
    let r = rows(conn, sql).await?;
    Ok(r.iter().map(|r| RoleEntry { name: at(r, 0), login: truthy(&at(r, 1)), builtin: truthy(&at(r, 2)) }).collect())
}

/// Schema objects that can be granted on. Routines are named as a statement
/// writes them, `name(argument types)` with the name quoted where needed.
pub async fn schema_objects(conn: &mut Connection, schema: &str) -> Result<Vec<(Kind, String)>> {
    let s = lit(schema);
    let sql = format!(
        "SELECT CASE WHEN c.relkind = 'S' THEN 'S' WHEN c.relkind IN ('v', 'm') THEN 'V' ELSE 'T' END, c.relname::text \
         FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = {s} AND c.relkind IN ('r', 'p', 'f', 'v', 'm', 'S') \
         UNION ALL SELECT CASE WHEN p.prokind = 'p' THEN 'P' ELSE 'F' END, \
         quote_ident(p.proname) || '(' || pg_get_function_identity_arguments(p.oid) || ')' \
         FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace WHERE n.nspname = {s} \
         UNION ALL SELECT 'Y', t.typname::text FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace \
         WHERE n.nspname = {s} AND {USER_TYPES} ORDER BY 1, 2"
    );
    let mut out: Vec<(Kind, String)> = rows(conn, &sql).await?.iter().map(|r| (kind_of(&at(r, 0)), at(r, 1))).collect();
    out.sort();
    Ok(out)
}

pub async fn columns(conn: &mut Connection, schema: &str, table: &str) -> Result<Vec<String>> {
    let sql = format!(
        "SELECT a.attname::text FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid \
         JOIN pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = {} AND c.relname = {} \
         AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum",
        lit(schema),
        lit(table)
    );
    Ok(rows(conn, &sql).await?.iter().map(|r| at(r, 0)).collect())
}

fn kind_of(code: &str) -> Kind {
    match code {
        "V" => Kind::View,
        "S" => Kind::Sequence,
        "F" => Kind::Function,
        "P" => Kind::Procedure,
        "Y" => Kind::Type,
        _ => Kind::Table,
    }
}

fn add(perms: &mut Permissions, on: Securable, privilege: String, grantable: bool) {
    let state = if grantable { State::GrantOption } else { State::Grant };
    let entry = perms.entry(on).or_default().entry(privilege).or_insert(state);
    // Several grantors: the option of any of them counts.
    if grantable {
        *entry = State::GrantOption;
    }
}

/// Read a role as the server has it. `PUBLIC` reads what everyone holds.
pub async fn role(conn: &mut Connection, server: &Server, name: &str, public: bool) -> Result<RoleState> {
    let mut out = RoleState { name: name.to_string(), public, ..Default::default() };
    let mut oid = "0".to_string();
    if !public {
        let sql = format!(
            "SELECT oid::text, rolcanlogin::text, rolsuper::text, rolcreatedb::text, rolcreaterole::text, rolinherit::text, \
             rolreplication::text, rolbypassrls::text, rolconnlimit::text, COALESCE(rolvaliduntil::text, '') \
             FROM pg_roles WHERE rolname = {}",
            lit(name)
        );
        let found = rows(conn, &sql).await?;
        let r = found.first().ok_or_else(|| Error::invalid(format!("Role {name} does not exist")))?;
        oid = at(r, 0);
        let b = |i| truthy(&at(r, i));
        let until = at(r, 9);
        out.attributes = Attributes {
            login: b(1),
            superuser: b(2),
            createdb: b(3),
            createrole: b(4),
            inherit: b(5),
            replication: b(6),
            bypassrls: b(7),
            connection_limit: at(r, 8).parse().unwrap_or(-1),
            valid_until: if until == "infinity" { String::new() } else { until },
        };
        let options = if server.has_member_options() {
            "bool_or(m.admin_option)::text, bool_or(m.inherit_option)::text, bool_or(m.set_option)::text"
        } else {
            "bool_or(m.admin_option)::text, 'true', 'true'"
        };
        for (other, mine, map) in [("roleid", "member", &mut out.member_of), ("member", "roleid", &mut out.members)] {
            let sql = format!(
                "SELECT r.rolname::text, {options} FROM pg_auth_members m JOIN pg_roles r ON r.oid = m.{other} \
                 WHERE m.{mine} = {oid} GROUP BY r.rolname"
            );
            for r in rows(conn, &sql).await? {
                map.insert(at(&r, 0), Membership { admin: truthy(&at(&r, 1)), inherit: truthy(&at(&r, 2)), set: truthy(&at(&r, 3)) });
            }
        }
    }
    permissions(conn, &oid, &mut out.perms).await?;
    Ok(out)
}

/// The access control lists naming the role (oid 0 = `PUBLIC`). A missing
/// list means the built-in defaults, which `acldefault` spells out.
async fn permissions(conn: &mut Connection, oid: &str, out: &mut Permissions) -> Result<()> {
    let x = "x.privilege_type::text, x.is_grantable::text";
    let sql = format!(
        "SELECT 'D', d.datname::text, ''::text, ''::text, {x} FROM pg_database d, \
         aclexplode(COALESCE(d.datacl, acldefault('d', d.datdba))) x WHERE x.grantee = {oid} AND NOT d.datistemplate \
         UNION ALL SELECT 'N', n.nspname::text, '', '', {x} FROM pg_namespace n, \
         aclexplode(COALESCE(n.nspacl, acldefault('n', n.nspowner))) x WHERE x.grantee = {oid} AND {USER_SCHEMAS} \
         UNION ALL SELECT CASE WHEN c.relkind = 'S' THEN 'S' WHEN c.relkind IN ('v', 'm') THEN 'V' ELSE 'T' END, \
         n.nspname::text, c.relname::text, '', {x} FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace, \
         aclexplode(COALESCE(c.relacl, acldefault((CASE WHEN c.relkind = 'S' THEN 's' ELSE 'r' END)::\"char\", c.relowner))) x \
         WHERE x.grantee = {oid} AND c.relkind IN ('r', 'p', 'f', 'v', 'm', 'S') AND {USER_SCHEMAS} \
         UNION ALL SELECT 'C', n.nspname::text, c.relname::text, a.attname::text, {x} FROM pg_attribute a \
         JOIN pg_class c ON c.oid = a.attrelid JOIN pg_namespace n ON n.oid = c.relnamespace, aclexplode(a.attacl) x \
         WHERE x.grantee = {oid} AND NOT a.attisdropped AND {USER_SCHEMAS} \
         UNION ALL SELECT CASE WHEN p.prokind = 'p' THEN 'P' ELSE 'F' END, n.nspname::text, \
         quote_ident(p.proname) || '(' || pg_get_function_identity_arguments(p.oid) || ')', '', {x} \
         FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace, \
         aclexplode(COALESCE(p.proacl, acldefault('f', p.proowner))) x WHERE x.grantee = {oid} AND {USER_SCHEMAS} \
         UNION ALL SELECT 'Y', n.nspname::text, t.typname::text, '', {x} \
         FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace, \
         aclexplode(COALESCE(t.typacl, acldefault('T', t.typowner))) x \
         WHERE x.grantee = {oid} AND {USER_SCHEMAS} AND {USER_TYPES}"
    );
    for r in rows(conn, &sql).await? {
        let (code, first, name) = (at(&r, 0), at(&r, 1), at(&r, 2));
        let on = match code.as_str() {
            "D" => Securable::Database(first),
            "N" => Securable::Schema { db: String::new(), schema: first },
            "C" => Securable::Column { db: String::new(), schema: first, table: name, column: at(&r, 3) },
            k => Securable::Object { db: String::new(), schema: first, name, kind: kind_of(k) },
        };
        add(out, on, at(&r, 4), truthy(&at(&r, 5)));
    }
    let sql = format!(
        "SELECT pg_get_userbyid(d.defaclrole)::text, COALESCE(n.nspname::text, ''), d.defaclobjtype::text, {x} \
         FROM pg_default_acl d LEFT JOIN pg_namespace n ON n.oid = d.defaclnamespace, aclexplode(d.defaclacl) x \
         WHERE x.grantee = {oid}"
    );
    for r in rows(conn, &sql).await? {
        let kind = match at(&r, 2).as_str() {
            "r" => DefaultKind::Tables,
            "S" => DefaultKind::Sequences,
            "f" => DefaultKind::Functions,
            "T" => DefaultKind::Types,
            "n" => DefaultKind::Schemas,
            _ => continue,
        };
        add(out, Securable::Default { owner: at(&r, 0), schema: at(&r, 1), kind }, at(&r, 3), truthy(&at(&r, 4)));
    }
    Ok(())
}

/// The privileges that can be given on a securable.
pub fn privileges(server: &Server, on: &Securable) -> Vec<&'static str> {
    let tables = || {
        let mut v = vec!["SELECT", "INSERT", "UPDATE", "DELETE", "TRUNCATE", "REFERENCES", "TRIGGER"];
        if server.major >= 17 {
            v.push("MAINTAIN");
        }
        v
    };
    let sequences = vec!["USAGE", "SELECT", "UPDATE"];
    match on {
        Securable::Server => vec![],
        Securable::Database(_) => vec!["CONNECT", "CREATE", "TEMPORARY"],
        Securable::Schema { .. } => vec!["USAGE", "CREATE"],
        Securable::Column { .. } => vec!["SELECT", "INSERT", "UPDATE", "REFERENCES"],
        Securable::Object { kind, .. } => match kind {
            Kind::Table | Kind::View => tables(),
            Kind::Sequence => sequences,
            Kind::Function | Kind::TableFunction | Kind::Procedure | Kind::Package => vec!["EXECUTE"],
            Kind::Type => vec!["USAGE"],
        },
        Securable::Default { kind, .. } => match kind {
            DefaultKind::Tables => tables(),
            DefaultKind::Sequences => sequences,
            DefaultKind::Functions => vec!["EXECUTE"],
            DefaultKind::Types => vec!["USAGE"],
            DefaultKind::Schemas => vec!["USAGE", "CREATE"],
        },
    }
}

/// The ` ON ...` part of a GRANT.
fn target(on: &Securable) -> Result<String> {
    Ok(match on {
        Securable::Database(d) => format!("DATABASE {}", q(d)),
        Securable::Schema { schema, .. } => format!("SCHEMA {}", q(schema)),
        Securable::Column { schema, table, .. } => format!("TABLE {}.{}", q(schema), q(table)),
        Securable::Object { schema, name, kind, .. } => match kind {
            Kind::Table | Kind::View => format!("TABLE {}.{}", q(schema), q(name)),
            Kind::Sequence => format!("SEQUENCE {}.{}", q(schema), q(name)),
            Kind::Type => format!("TYPE {}.{}", q(schema), q(name)),
            Kind::Function | Kind::TableFunction | Kind::Procedure | Kind::Package => {
                // Quoted by the server already, so used as it is.
                if !is_signature(name) {
                    return Err(Error::invalid(format!("Unsupported routine signature: {name}")));
                }
                format!("ROUTINE {}.{name}", q(schema))
            }
        },
        Securable::Server | Securable::Default { .. } => return Err(Error::invalid(format!("Cannot grant on {}", on.label()))),
    })
}

/// Whether `s` is one identifier and its argument list, with nothing that
/// could end the statement or comment out the rest of it.
fn is_signature(s: &str) -> bool {
    let (mut quoted, mut depth, mut previous) = (false, 0usize, ' ');
    // Where the name ends, and whether the argument list has closed.
    let (mut open, mut closed) = (None, false);
    for (i, c) in s.char_indices() {
        if closed {
            return false;
        }
        if c == '"' {
            quoted = !quoted;
        } else if !quoted {
            match c {
                '(' => {
                    open.get_or_insert(i);
                    depth += 1;
                }
                ')' if depth > 0 => {
                    depth -= 1;
                    closed = depth == 0;
                }
                ')' | ';' | '\'' | '$' => return false,
                '-' if previous == '-' => return false,
                '*' if previous == '/' => return false,
                _ => {}
            }
        }
        previous = if quoted { ' ' } else { c };
    }
    let name = &s[..open.unwrap_or(0)];
    let one = match name.strip_prefix('"').and_then(|n| n.strip_suffix('"')) {
        Some(inner) => !inner.replace("\"\"", "").contains('"'),
        None => name.chars().all(|c| c.is_alphanumeric() || c == '_'),
    };
    closed && !name.is_empty() && one
}

fn grantee(r: &RoleState) -> String {
    if r.public {
        PUBLIC.to_string()
    } else {
        q(&r.name)
    }
}

/// One `GRANT`/`REVOKE` of `list` on a securable.
fn statement(on: &Securable, verb: &str, list: &str, role: &str, option: bool) -> Result<String> {
    let to = if verb.starts_with("GRANT") { "TO" } else { "FROM" };
    let option = if option { " WITH GRANT OPTION" } else { "" };
    Ok(match on {
        Securable::Default { owner, schema, kind } => {
            let place = if schema.is_empty() { String::new() } else { format!(" IN SCHEMA {}", q(schema)) };
            format!("ALTER DEFAULT PRIVILEGES FOR ROLE {}{place} {verb} {list} ON {} {to} {role}{option}", q(owner), kind.sql())
        }
        on => format!("{verb} {list} ON {} {to} {role}{option}", target(on)?),
    })
}

/// Only known privilege words reach a statement.
fn check(server: &Server, on: &Securable, new: &States, old: &States) -> Result<()> {
    let known = privileges(server, on);
    for (p, state) in new {
        if !known.contains(&p.as_str()) && !old.contains_key(p) {
            return Err(Error::invalid(format!("Unknown privilege '{p}' on {}", on.label())));
        }
        if *state == State::Deny {
            return Err(Error::invalid("PostgreSQL has no DENY"));
        }
    }
    Ok(())
}

fn joined<'a>(v: impl IntoIterator<Item = &'a String>) -> String {
    v.into_iter().map(String::as_str).collect::<Vec<_>>().join(", ")
}

/// Column privileges of one table: `privilege (col, col), ...`.
fn column_list(by_privilege: &BTreeMap<String, Vec<String>>) -> String {
    by_privilege.iter().map(|(p, cols)| format!("{p} ({})", cols.join(", "))).collect::<Vec<_>>().join(", ")
}

type Columns = BTreeMap<(String, String), BTreeMap<String, Vec<String>>>;

/// Revokes, then grants, that turn the privileges of `old` into `new`.
fn permission_changes(server: &Server, role: &RoleState, old: &Permissions, new: &Permissions) -> Result<Vec<Stmt>> {
    let empty = States::new();
    let who = grantee(role);
    let (mut revokes, mut grants) = (Vec::new(), Vec::new());
    let (mut col_revoke, mut col_option, mut col_grant, mut col_grant_with) =
        (Columns::new(), Columns::new(), Columns::new(), Columns::new());
    let all: BTreeSet<&Securable> = old.keys().chain(new.keys()).collect();
    for on in all {
        let before = old.get(on).unwrap_or(&empty);
        let after = new.get(on).unwrap_or(&empty);
        check(server, on, after, before)?;
        // What the server still holds after the statements on the table.
        let mut held = before.clone();
        if let Securable::Column { schema, table, .. } = on {
            // Revoking on the table takes the column privilege with it.
            let parent = |k: &&Securable| matches!(k, Securable::Object { schema: s, name, kind: Kind::Table | Kind::View, .. } if s == schema && name == table);
            if let Some(t) = old.keys().chain(new.keys()).find(parent) {
                let (b, a) = (old.get(t).unwrap_or(&empty), new.get(t).unwrap_or(&empty));
                for (p, state) in b {
                    match a.get(p) {
                        None => {
                            held.remove(p);
                        }
                        Some(State::Grant) if *state == State::GrantOption && held.contains_key(p) => {
                            held.insert(p.clone(), State::Grant);
                        }
                        _ => {}
                    }
                }
            }
        }
        let gone: Vec<&String> = held.keys().filter(|p| !after.contains_key(*p)).collect();
        let lost_option: Vec<&String> =
            held.iter().filter(|(p, s)| **s == State::GrantOption && after.get(*p) == Some(&State::Grant)).map(|(p, _)| p).collect();
        let plain: Vec<&String> = after.iter().filter(|(p, s)| **s == State::Grant && !held.contains_key(*p)).map(|(p, _)| p).collect();
        let with: Vec<&String> =
            after.iter().filter(|(p, s)| **s == State::GrantOption && held.get(*p) != Some(&State::GrantOption)).map(|(p, _)| p).collect();
        if let Securable::Column { schema, table, column, .. } = on {
            let key = (schema.clone(), table.clone());
            for (map, list) in
                [(&mut col_revoke, gone), (&mut col_option, lost_option), (&mut col_grant, plain), (&mut col_grant_with, with)]
            {
                for p in list {
                    map.entry(key.clone()).or_default().entry(p.clone()).or_default().push(q(column));
                }
            }
            continue;
        }
        if !gone.is_empty() {
            revokes.push(Stmt::new(statement(on, "REVOKE", &joined(gone), &who, false)?));
        }
        if !lost_option.is_empty() {
            revokes.push(Stmt::new(statement(on, "REVOKE GRANT OPTION FOR", &joined(lost_option), &who, false)?));
        }
        if !plain.is_empty() {
            grants.push(Stmt::new(statement(on, "GRANT", &joined(plain), &who, false)?));
        }
        if !with.is_empty() {
            grants.push(Stmt::new(statement(on, "GRANT", &joined(with), &who, true)?));
        }
    }
    for (map, verb, option) in [
        (col_revoke, "REVOKE", false),
        (col_option, "REVOKE GRANT OPTION FOR", false),
        (col_grant, "GRANT", false),
        (col_grant_with, "GRANT", true),
    ] {
        for ((schema, table), privs) in map {
            let on = Securable::Column { db: String::new(), schema, table, column: String::new() };
            let stmt = Stmt::new(statement(&on, verb, &column_list(&privs), &who, option)?);
            if verb == "GRANT" {
                grants.push(stmt);
            } else {
                revokes.push(stmt);
            }
        }
    }
    revokes.extend(grants);
    Ok(revokes)
}

/// `GRANT role TO member` and its options, for the difference of two sets.
fn membership_changes(
    server: &Server,
    old: &BTreeMap<String, Membership>,
    new: &BTreeMap<String, Membership>,
    pair: impl Fn(&str) -> (String, String),
    out: &mut Vec<Stmt>,
) {
    for name in old.keys().filter(|n| !new.contains_key(*n)) {
        let (role, member) = pair(name);
        out.push(Stmt::new(format!("REVOKE {role} FROM {member}")));
    }
    for (name, m) in new {
        let before = old.get(name);
        if before == Some(m) {
            continue;
        }
        let (role, member) = pair(name);
        if server.has_member_options() {
            let t = |b: bool| if b { "TRUE" } else { "FALSE" };
            // Always spelled out: the defaults depend on the member.
            let options = format!("ADMIN {}, INHERIT {}, SET {}", t(m.admin), t(m.inherit), t(m.set));
            out.push(Stmt::new(format!("GRANT {role} TO {member} WITH {options}")));
        } else if m.admin {
            out.push(Stmt::new(format!("GRANT {role} TO {member} WITH ADMIN OPTION")));
        } else if before.is_some() {
            out.push(Stmt::new(format!("REVOKE ADMIN OPTION FOR {role} FROM {member}")));
        } else {
            out.push(Stmt::new(format!("GRANT {role} TO {member}")));
        }
    }
}

fn check_name(name: &str) -> Result<()> {
    if name.trim().is_empty() {
        return Err(Error::invalid("A role name is required"));
    }
    if name.len() > 63 || name.contains('\0') {
        return Err(Error::invalid("A role name can be at most 63 bytes"));
    }
    Ok(())
}

/// The password as the server stores it, so the clear text is never sent.
fn verifier(password: &str) -> String {
    postgres_protocol::password::scram_sha_256(password.as_bytes())
}

/// ` PASSWORD '...'` of a role, masked in the preview.
fn password_stmt(head: String, password: &str, tail: &str) -> Stmt {
    Stmt::secret(&verifier(password), MASK, |v| format!("{head} PASSWORD {}{tail}", lit(v)))
}

/// Statements that turn role `old` into `new`. A changed name renames last.
pub fn changes(server: &Server, old: &RoleState, new: &RoleState, password: Option<&str>) -> Result<Vec<Stmt>> {
    let mut out = Vec::new();
    let who = grantee(old);
    if !old.public {
        check_name(&new.name)?;
        let (a, b) = (&old.attributes, &new.attributes);
        let mut words: Vec<String> = a
            .flags()
            .iter()
            .zip(b.flags())
            .filter(|(x, y)| x.1 != y.1)
            .map(|(_, (word, on))| if on { word.to_string() } else { format!("NO{word}") })
            .collect();
        if a.connection_limit != b.connection_limit {
            words.push(format!("CONNECTION LIMIT {}", b.connection_limit.max(-1)));
        }
        if a.valid_until != b.valid_until {
            let until = b.valid_until.trim();
            words.push(format!("VALID UNTIL {}", lit(if until.is_empty() { "infinity" } else { until })));
        }
        if !words.is_empty() {
            out.push(Stmt::new(format!("ALTER ROLE {who} WITH {}", words.join(" "))));
        }
        if let Some(p) = password {
            out.push(password_stmt(format!("ALTER ROLE {who} WITH"), p, ""));
        }
        membership_changes(server, &old.member_of, &new.member_of, |r| (q(r), who.clone()), &mut out);
        membership_changes(server, &old.members, &new.members, |m| (who.clone(), q(m)), &mut out);
    }
    out.extend(permission_changes(server, old, &old.perms, &new.perms)?);
    if !old.public && new.name != old.name {
        out.push(Stmt::new(format!("ALTER ROLE {who} RENAME TO {}", q(&new.name))));
    }
    Ok(out)
}

/// Create a role with everything `new` holds (also used to clone one).
pub fn create(server: &Server, new: &RoleState, password: Option<&str>) -> Result<Vec<Stmt>> {
    check_name(&new.name)?;
    let a = &new.attributes;
    let mut words: Vec<String> = a.flags().iter().map(|(w, on)| if *on { w.to_string() } else { format!("NO{w}") }).collect();
    if a.connection_limit >= 0 {
        words.push(format!("CONNECTION LIMIT {}", a.connection_limit));
    }
    let until = a.valid_until.trim();
    let tail = if until.is_empty() { String::new() } else { format!(" VALID UNTIL {}", lit(until)) };
    let head = format!("CREATE ROLE {} WITH {}", q(&new.name), words.join(" "));
    let mut out = vec![match password.filter(|p| !p.is_empty()) {
        Some(p) => password_stmt(head, p, &tail),
        None => Stmt::new(format!("{head}{tail}")),
    }];
    // The new role has the attributes now; the rest is added to it.
    let empty = RoleState { name: new.name.clone(), attributes: a.clone(), ..Default::default() };
    out.extend(changes(server, &empty, new, None)?);
    Ok(out)
}

/// What a role leaves behind in one database.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DatabaseDependency {
    pub database: String,
    /// Objects it owns there.
    pub owned: usize,
    /// Their descriptions, known for the connected database only.
    pub objects: Vec<String>,
    /// Privileges, policies and the like that name it.
    pub granted: usize,
}

/// Everything that stops `DROP ROLE`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Dependencies {
    pub databases: Vec<DatabaseDependency>,
    /// Whole databases it owns.
    pub owned_databases: Vec<String>,
}

impl Dependencies {
    pub fn owns_anything(&self) -> bool {
        !self.owned_databases.is_empty() || self.databases.iter().any(|d| d.owned > 0)
    }
}

pub async fn dependencies(conn: &mut Connection, name: &str) -> Result<Dependencies> {
    let role = lit(name);
    let sql = format!(
        "SELECT COALESCE(d.datname::text, ''), s.deptype::text, count(*)::text, \
         CASE WHEN d.datname = current_database() THEN \
         string_agg(pg_describe_object(s.classid, s.objid, s.objsubid), E'\\n') ELSE '' END \
         FROM pg_shdepend s LEFT JOIN pg_database d ON d.oid = s.dbid \
         JOIN pg_roles r ON r.oid = s.refobjid AND s.refclassid = 'pg_authid'::regclass \
         WHERE r.rolname = {role} GROUP BY d.datname, s.deptype ORDER BY 1, 2"
    );
    let mut by: BTreeMap<String, DatabaseDependency> = BTreeMap::new();
    for r in rows(conn, &sql).await? {
        let db = at(&r, 0);
        // Shared objects (databases, tablespaces) have no database.
        if db.is_empty() {
            continue;
        }
        let entry = by.entry(db.clone()).or_insert_with(|| DatabaseDependency { database: db, ..Default::default() });
        let count: usize = at(&r, 2).parse().unwrap_or(0);
        if at(&r, 1) == "o" {
            entry.owned += count;
            entry.objects = at(&r, 3).lines().map(str::to_string).collect();
            entry.objects.sort();
        } else {
            entry.granted += count;
        }
    }
    let sql = format!("SELECT d.datname::text FROM pg_database d JOIN pg_roles r ON r.oid = d.datdba WHERE r.rolname = {role} ORDER BY 1");
    let owned_databases = rows(conn, &sql).await?.iter().map(|r| at(r, 0)).collect();
    Ok(Dependencies { databases: by.into_values().collect(), owned_databases })
}

/// What happens to the objects of a dropped role.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Owned {
    /// Give them to another role.
    Reassign(String),
    /// Delete them.
    Drop,
}

/// Drop a role. `DROP OWNED` also removes the privileges that name it, so it
/// runs in every database where the role left something.
pub fn drop_role(server: &Server, name: &str, deps: &Dependencies, owned: &Owned) -> Result<Vec<Stmt>> {
    let who = q(name);
    let mut out = Vec::new();
    let mut databases: Vec<&str> = deps.databases.iter().map(|d| d.database.as_str()).filter(|d| *d != server.database).collect();
    let here = deps.databases.iter().any(|d| d.database == server.database);
    // Privileges on databases and owned databases are handled from here too.
    if here || !deps.owned_databases.is_empty() || deps.databases.is_empty() {
        databases.push(&server.database);
    }
    if let Owned::Reassign(to) = owned {
        if to == name {
            return Err(Error::invalid("Objects cannot be given to the role being dropped"));
        }
    }
    for db in databases {
        match owned {
            Owned::Reassign(to) => out.push(Stmt::in_db(db, format!("REASSIGN OWNED BY {who} TO {}", q(to)))),
            // DROP OWNED leaves databases; hand them to the current user.
            Owned::Drop if db == server.database => {
                for d in &deps.owned_databases {
                    out.push(Stmt::in_db(db, format!("ALTER DATABASE {} OWNER TO {}", q(d), q(&server.current_user))));
                }
            }
            Owned::Drop => {}
        }
        out.push(Stmt::in_db(db, format!("DROP OWNED BY {who}")));
    }
    out.push(Stmt::in_db(&server.database, format!("DROP ROLE {who}")));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(major: u16) -> Server {
        Server { major, database: "d".into(), current_user: "me".into(), databases: vec![], schemas: vec![] }
    }

    fn states(v: &[(&str, State)]) -> States {
        v.iter().map(|(p, s)| (p.to_string(), *s)).collect()
    }

    fn table() -> Securable {
        Securable::Object { db: String::new(), schema: "s".into(), name: "t\"x".into(), kind: Kind::Table }
    }

    fn sql(v: Vec<Stmt>) -> Vec<String> {
        v.into_iter().map(|s| s.shown).collect()
    }

    #[test]
    fn password_is_a_masked_verifier() {
        let new = RoleState { name: "bob".into(), ..Default::default() };
        let v = create(&server(17), &new, Some("se'cret")).unwrap();
        assert!(v[0].sql.contains("PASSWORD 'SCRAM-SHA-256$4096:") && !v[0].sql.contains("se'cret"));
        assert_eq!(
            v[0].shown,
            "CREATE ROLE \"bob\" WITH LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE INHERIT NOREPLICATION NOBYPASSRLS PASSWORD '********'"
        );
    }

    #[test]
    fn only_the_difference_is_written() {
        let mut old = RoleState { name: "r".into(), ..Default::default() };
        old.perms.insert(table(), states(&[("SELECT", State::GrantOption), ("INSERT", State::Grant)]));
        let column = |c: &str| Securable::Column { db: String::new(), schema: "s".into(), table: "t\"x".into(), column: c.into() };
        old.perms.insert(column("a"), states(&[("INSERT", State::Grant)]));
        let mut new = old.clone();
        new.name = "r2".into();
        new.attributes.createdb = true;
        new.attributes.login = false;
        new.perms.insert(table(), states(&[("SELECT", State::Grant), ("UPDATE", State::GrantOption)]));
        new.member_of.insert("g".into(), Membership::default());
        new.members.insert("m".into(), Membership { admin: true, inherit: false, set: true });
        assert_eq!(
            sql(changes(&server(17), &old, &new, None).unwrap()),
            [
                "ALTER ROLE \"r\" WITH NOLOGIN CREATEDB",
                "GRANT \"g\" TO \"r\" WITH ADMIN FALSE, INHERIT TRUE, SET TRUE",
                "GRANT \"r\" TO \"m\" WITH ADMIN TRUE, INHERIT FALSE, SET TRUE",
                "REVOKE INSERT ON TABLE \"s\".\"t\"\"x\" FROM \"r\"",
                "REVOKE GRANT OPTION FOR SELECT ON TABLE \"s\".\"t\"\"x\" FROM \"r\"",
                "GRANT UPDATE ON TABLE \"s\".\"t\"\"x\" TO \"r\" WITH GRANT OPTION",
                // Revoking INSERT on the table took the column grant with it.
                "GRANT INSERT (\"a\") ON TABLE \"s\".\"t\"\"x\" TO \"r\"",
                "ALTER ROLE \"r\" RENAME TO \"r2\"",
            ]
        );
        assert!(changes(&server(17), &new, &new, None).unwrap().is_empty());
        let mut bad = old.clone();
        bad.perms.insert(table(), states(&[("SELECT; DROP TABLE x", State::Grant)]));
        assert!(changes(&server(17), &old, &bad, None).is_err());
    }

    #[test]
    fn routine_names_cannot_add_statements() {
        let on = |name: &str| Securable::Object { db: String::new(), schema: "s".into(), name: name.into(), kind: Kind::Function };
        // As `quote_ident` and the catalog spell them.
        for name in ["f()", "f(a integer, b text[])", "\"x();DROP TABLE t;--\"(x \"a)b\".t)", "\"q\"\"(\"(integer)"] {
            assert_eq!(target(&on(name)).unwrap(), format!("ROUTINE \"s\".{name}"));
        }
        for name in [
            "x();DROP TABLE t;--()",
            "f(); DROP TABLE t",
            "f() TO public --",
            "f(integer) TO public, g()",
            "f TO public, g()",
            "f(/*)",
            "f(--)",
            "f(')')",
            "\"a\" TO x, \"b\"()",
            "f",
        ] {
            assert!(target(&on(name)).is_err(), "{name}");
        }
    }

    #[test]
    fn defaults_public_and_old_membership_syntax() {
        let old = RoleState { name: PUBLIC.into(), public: true, ..Default::default() };
        let mut new = old.clone();
        let on = Securable::Default { owner: "o".into(), schema: "s".into(), kind: DefaultKind::Tables };
        new.perms.insert(on, states(&[("SELECT", State::Grant)]));
        assert_eq!(
            sql(changes(&server(17), &old, &new, None).unwrap()),
            ["ALTER DEFAULT PRIVILEGES FOR ROLE \"o\" IN SCHEMA \"s\" GRANT SELECT ON TABLES TO PUBLIC"]
        );
        let old = RoleState {
            name: "r".into(),
            member_of: [("g".to_string(), Membership { admin: true, ..Default::default() })].into(),
            ..Default::default()
        };
        let mut new = old.clone();
        new.member_of.insert("g".into(), Membership::default());
        assert_eq!(sql(changes(&server(15), &old, &new, None).unwrap()), ["REVOKE ADMIN OPTION FOR \"g\" FROM \"r\""]);
    }

    #[test]
    fn dropping_covers_every_database() {
        let deps = Dependencies {
            databases: vec![DatabaseDependency { database: "other".into(), owned: 1, ..Default::default() }],
            owned_databases: vec!["mine".into()],
        };
        let v = drop_role(&server(17), "r", &deps, &Owned::Drop).unwrap();
        let seen: Vec<_> = v.iter().map(|s| (s.database.as_deref().unwrap(), s.shown.as_str())).collect();
        assert_eq!(
            seen,
            [
                ("other", "DROP OWNED BY \"r\""),
                ("d", "ALTER DATABASE \"mine\" OWNER TO \"me\""),
                ("d", "DROP OWNED BY \"r\""),
                ("d", "DROP ROLE \"r\""),
            ]
        );
        assert!(drop_role(&server(17), "r", &deps, &Owned::Reassign("r".into())).is_err());
    }
}
