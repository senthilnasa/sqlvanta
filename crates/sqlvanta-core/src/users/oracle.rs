//! Oracle users and roles: account settings, quotas, role grants and system,
//! object and column privileges. Reads the `DBA_*` views, so it needs the DBA
//! role or `SELECT_CATALOG_ROLE`; changing needs the matching rights.

use std::collections::{BTreeMap, BTreeSet};

use super::{Kind, Permissions, Securable, State, States, Stmt, MASK};
use crate::db::users::{at, rows};
use crate::engine::{Connection, Dialect};
use crate::{Error, Result};

/// The group every user belongs to.
pub const PUBLIC: &str = "PUBLIC";

fn q(name: &str) -> String {
    Dialect::Oracle.quote_ident(name)
}

fn lit(v: &str) -> String {
    Dialect::Oracle.quote_literal(v)
}

#[derive(Debug, Clone, Default)]
pub struct Server {
    pub major: u16,
    pub current_user: String,
    /// Schemas whose objects can be granted on.
    pub schemas: Vec<String>,
    /// Permanent tablespaces, for defaults and quotas.
    pub tablespaces: Vec<String>,
    pub temporary: Vec<String>,
    pub profiles: Vec<String>,
    pub system_privileges: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Principal {
    pub name: String,
    pub role: bool,
    /// Maintained by Oracle: not to be changed, cloned or dropped.
    pub builtin: bool,
}

/// How a role is held.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Grant {
    /// `WITH ADMIN OPTION`.
    pub admin: bool,
    /// Enabled when the user connects.
    pub default: bool,
}

impl Default for Grant {
    fn default() -> Self {
        Grant { admin: false, default: true }
    }
}

/// Everything about one user or role (or `PUBLIC`) that can be edited.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Account {
    pub name: String,
    pub role: bool,
    pub public: bool,
    pub builtin: bool,
    pub default_tablespace: String,
    pub temporary_tablespace: String,
    pub profile: String,
    pub locked: bool,
    pub expired: bool,
    /// Tablespace to `UNLIMITED` or a size such as `100M`.
    pub quotas: BTreeMap<String, String>,
    /// Roles this one has been granted.
    pub member_of: BTreeMap<String, Grant>,
    /// Who has been granted this role.
    pub members: BTreeMap<String, Grant>,
    pub perms: Permissions,
}

fn catalog_error(e: Error) -> Error {
    if e.to_string().contains("ORA-00942") || e.to_string().contains("ORA-01031") {
        Error::invalid("Managing users and roles needs the DBA role or SELECT_CATALOG_ROLE to read the DBA_* views")
    } else {
        e
    }
}

async fn read(conn: &mut Connection, sql: &str) -> Result<Vec<Vec<Option<String>>>> {
    rows(conn, sql).await.map_err(catalog_error)
}

async fn column(conn: &mut Connection, sql: &str) -> Result<Vec<String>> {
    Ok(read(conn, sql).await?.iter().map(|r| at(r, 0)).collect())
}

pub async fn server(conn: &mut Connection, major: u16) -> Result<Server> {
    let current = column(conn, "SELECT SYS_CONTEXT('USERENV', 'SESSION_USER') FROM dual").await?;
    let schemas = column(
        conn,
        "SELECT u.username FROM dba_users u WHERE u.oracle_maintained = 'N' OR u.username = SYS_CONTEXT('USERENV', 'SESSION_USER') \
         ORDER BY 1",
    )
    .await?;
    Ok(Server {
        major,
        current_user: current.into_iter().next().unwrap_or_default(),
        schemas,
        tablespaces: column(conn, "SELECT tablespace_name FROM dba_tablespaces WHERE contents = 'PERMANENT' ORDER BY 1").await?,
        temporary: column(conn, "SELECT tablespace_name FROM dba_tablespaces WHERE contents = 'TEMPORARY' ORDER BY 1").await?,
        profiles: column(conn, "SELECT DISTINCT profile FROM dba_profiles ORDER BY 1").await?,
        system_privileges: column(conn, "SELECT name FROM system_privilege_map ORDER BY 1").await?,
    })
}

pub async fn list(conn: &mut Connection) -> Result<Vec<Principal>> {
    let sql = "SELECT username, 'N', oracle_maintained FROM dba_users UNION ALL \
               SELECT role, 'Y', oracle_maintained FROM dba_roles ORDER BY 2, 1";
    let r = read(conn, sql).await?;
    Ok(r.iter().map(|r| Principal { name: at(r, 0), role: at(r, 1) == "Y", builtin: at(r, 2) == "Y" }).collect())
}

/// What can be granted on in a schema.
pub async fn schema_objects(conn: &mut Connection, schema: &str) -> Result<Vec<(Kind, String)>> {
    let sql = format!(
        "SELECT object_type, object_name FROM all_objects WHERE owner = {} AND object_type IN ('TABLE', 'VIEW', \
         'MATERIALIZED VIEW', 'SEQUENCE', 'PROCEDURE', 'FUNCTION', 'PACKAGE', 'TYPE') AND object_name NOT LIKE 'BIN$%' \
         AND object_name NOT LIKE 'ISEQ$$%' AND object_name NOT LIKE 'SYS\\_%' ESCAPE '\\'",
        lit(schema)
    );
    let mut out: BTreeMap<String, Kind> = BTreeMap::new();
    for r in read(conn, &sql).await? {
        // A materialized view is listed as its table too.
        out.entry(at(&r, 1)).or_insert(kind_of(&at(&r, 0)));
    }
    let mut out: Vec<(Kind, String)> = out.into_iter().map(|(n, k)| (k, n)).collect();
    out.sort();
    Ok(out)
}

pub async fn columns(conn: &mut Connection, schema: &str, table: &str) -> Result<Vec<String>> {
    let sql =
        format!("SELECT column_name FROM all_tab_columns WHERE owner = {} AND table_name = {} ORDER BY column_id", lit(schema), lit(table));
    column(conn, &sql).await
}

fn kind_of(object_type: &str) -> Kind {
    match object_type {
        "VIEW" => Kind::View,
        "SEQUENCE" => Kind::Sequence,
        "FUNCTION" => Kind::Function,
        "PROCEDURE" => Kind::Procedure,
        "PACKAGE" => Kind::Package,
        "TYPE" => Kind::Type,
        _ => Kind::Table,
    }
}

fn add(perms: &mut Permissions, on: Securable, privilege: String, option: bool) {
    let state = if option { State::GrantOption } else { State::Grant };
    let entry = perms.entry(on).or_default().entry(privilege).or_insert(state);
    // Several grantors: the option of any of them counts.
    if option {
        *entry = State::GrantOption;
    }
}

/// Read one user or role.
pub async fn state(conn: &mut Connection, name: &str) -> Result<Account> {
    let public = name == PUBLIC;
    let n = lit(name);
    let mut s = Account { name: name.to_string(), public, ..Default::default() };
    if !public {
        let user = read(
            conn,
            &format!(
                "SELECT default_tablespace, temporary_tablespace, profile, account_status, oracle_maintained FROM dba_users \
                 WHERE username = {n}"
            ),
        )
        .await?;
        match user.first() {
            Some(r) => {
                s.default_tablespace = at(r, 0);
                s.temporary_tablespace = at(r, 1);
                s.profile = at(r, 2);
                s.locked = at(r, 3).contains("LOCKED");
                s.expired = at(r, 3).starts_with("EXPIRED");
                s.builtin = at(r, 4) == "Y";
            }
            None => {
                let role = read(conn, &format!("SELECT oracle_maintained FROM dba_roles WHERE role = {n}")).await?;
                let Some(r) = role.first() else { return Err(Error::invalid(format!("{name} no longer exists"))) };
                s.role = true;
                s.builtin = at(r, 0) == "Y";
            }
        }
        for r in read(conn, &format!("SELECT tablespace_name, max_bytes FROM dba_ts_quotas WHERE username = {n}")).await? {
            let bytes: i64 = at(&r, 1).parse().unwrap_or(0);
            match bytes {
                -1 => {
                    s.quotas.insert(at(&r, 0), "UNLIMITED".into());
                }
                0 => {}
                b => {
                    s.quotas.insert(at(&r, 0), size_text(b));
                }
            }
        }
        for r in read(conn, &format!("SELECT granted_role, admin_option, default_role FROM dba_role_privs WHERE grantee = {n}")).await? {
            s.member_of.insert(at(&r, 0), Grant { admin: at(&r, 1) == "YES", default: at(&r, 2) == "YES" });
        }
        if s.role {
            for r in read(conn, &format!("SELECT grantee, admin_option, default_role FROM dba_role_privs WHERE granted_role = {n}")).await?
            {
                s.members.insert(at(&r, 0), Grant { admin: at(&r, 1) == "YES", default: at(&r, 2) == "YES" });
            }
        }
    }
    for r in read(conn, &format!("SELECT privilege, admin_option FROM dba_sys_privs WHERE grantee = {n}")).await? {
        add(&mut s.perms, Securable::Server, at(&r, 0), at(&r, 1) == "YES");
    }
    // PUBLIC holds thousands of grants on Oracle's own packages.
    let own = |owner: &str| {
        if public {
            format!(" AND {owner} IN (SELECT username FROM dba_users WHERE oracle_maintained = 'N')")
        } else {
            String::new()
        }
    };
    let objects = format!(
        "SELECT owner, table_name, privilege, grantable, type FROM dba_tab_privs WHERE grantee = {n} AND type IN \
         ('TABLE', 'VIEW', 'SEQUENCE', 'PROCEDURE', 'FUNCTION', 'PACKAGE', 'TYPE', 'MATERIALIZED VIEW'){}",
        own("owner")
    );
    for r in read(conn, &objects).await? {
        let on = Securable::Object { db: String::new(), schema: at(&r, 0), name: at(&r, 1), kind: kind_of(&at(&r, 4)) };
        add(&mut s.perms, on, at(&r, 2), at(&r, 3) == "YES");
    }
    let columns =
        format!("SELECT owner, table_name, column_name, privilege, grantable FROM dba_col_privs WHERE grantee = {n}{}", own("owner"));
    for r in read(conn, &columns).await? {
        let on = Securable::Column { db: String::new(), schema: at(&r, 0), table: at(&r, 1), column: at(&r, 2) };
        add(&mut s.perms, on, at(&r, 3), at(&r, 4) == "YES");
    }
    Ok(s)
}

/// The shortest exact way to write a quota.
fn size_text(bytes: i64) -> String {
    for (unit, size) in [("G", 1i64 << 30), ("M", 1 << 20), ("K", 1 << 10)] {
        if bytes % size == 0 {
            return format!("{}{unit}", bytes / size);
        }
    }
    bytes.to_string()
}

/// The privileges a securable takes.
pub fn privileges(server: &Server, on: &Securable) -> Vec<String> {
    let fixed: &[&str] = match on {
        Securable::Server => return server.system_privileges.clone(),
        Securable::Column { .. } => &["INSERT", "UPDATE", "REFERENCES"],
        Securable::Object { kind, .. } => match kind {
            Kind::Table => &[
                "SELECT",
                "INSERT",
                "UPDATE",
                "DELETE",
                "ALTER",
                "INDEX",
                "REFERENCES",
                "READ",
                "DEBUG",
                "FLASHBACK",
                "ON COMMIT REFRESH",
                "QUERY REWRITE",
            ],
            Kind::View => &["SELECT", "INSERT", "UPDATE", "DELETE", "REFERENCES", "READ", "DEBUG", "FLASHBACK", "MERGE VIEW", "UNDER"],
            Kind::Sequence => &["SELECT", "ALTER"],
            Kind::Type => &["EXECUTE", "DEBUG", "UNDER"],
            _ => &["EXECUTE", "DEBUG"],
        },
        _ => &[],
    };
    fixed.iter().map(|p| p.to_string()).collect()
}

fn check_name(name: &str) -> Result<()> {
    if name.is_empty() || name.len() > 128 || name.contains(['"', '\0']) {
        return Err(Error::invalid(format!("'{name}' is not a usable name")));
    }
    Ok(())
}

/// Privilege names are keywords written into the statement.
fn check_privilege(p: &str) -> Result<()> {
    if p.is_empty() || !p.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == ' ' || c == '_') {
        return Err(Error::invalid(format!("Unknown privilege '{p}'")));
    }
    Ok(())
}

fn check_password(p: &str) -> Result<()> {
    if p.contains(['"', '\0']) || p.len() > 1024 {
        return Err(Error::invalid("An Oracle password cannot contain a double quote and is at most 1024 bytes long"));
    }
    Ok(())
}

fn check_quota(v: &str) -> Result<String> {
    let v = v.trim().to_ascii_uppercase();
    let digits = v.strip_suffix(['K', 'M', 'G', 'T']).unwrap_or(&v);
    if v == "UNLIMITED" || (!digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit())) {
        Ok(v)
    } else {
        Err(Error::invalid(format!("A quota is UNLIMITED or a size such as 100M, not '{v}'")))
    }
}

/// `"name"`, but `PUBLIC` as the keyword it is.
fn grantee(name: &str) -> String {
    if name == PUBLIC {
        PUBLIC.to_string()
    } else {
        q(name)
    }
}

/// A statement with `IDENTIFIED BY`, the password masked in the preview.
fn password_stmt(head: String, password: &str, tail: &str) -> Result<Stmt> {
    check_password(password)?;
    Ok(Stmt::secret(password, MASK, |v| format!("{head} IDENTIFIED BY \"{v}\"{tail}")))
}

/// Tablespaces, quotas, profile and account state that differ.
fn account_words(old: &Account, new: &Account) -> Result<Vec<String>> {
    let mut words = Vec::new();
    for (was, is, word) in [
        (&old.default_tablespace, &new.default_tablespace, "DEFAULT TABLESPACE"),
        (&old.temporary_tablespace, &new.temporary_tablespace, "TEMPORARY TABLESPACE"),
        (&old.profile, &new.profile, "PROFILE"),
    ] {
        if was != is && !is.is_empty() {
            check_name(is)?;
            words.push(format!("{word} {}", q(is)));
        }
    }
    let spaces: BTreeSet<&String> = old.quotas.keys().chain(new.quotas.keys()).collect();
    for ts in spaces {
        let clean = |m: &BTreeMap<String, String>| m.get(ts).map(|v| v.trim().to_ascii_uppercase()).filter(|v| !v.is_empty() && v != "0");
        let (was, is) = (clean(&old.quotas), clean(&new.quotas));
        if was != is {
            check_name(ts)?;
            let size = match is {
                Some(v) => check_quota(&v)?,
                None => "0".into(),
            };
            words.push(format!("QUOTA {size} ON {}", q(ts)));
        }
    }
    Ok(words)
}

/// `GRANT role TO who` and the revokes for a map of role grants. `pair`
/// gives `(role, grantee)` of an entry.
fn role_grants(old: &BTreeMap<String, Grant>, new: &BTreeMap<String, Grant>, pair: impl Fn(&str) -> (String, String), out: &mut Vec<Stmt>) {
    for (name, was) in old {
        let keep = new.get(name);
        // Taking away only the admin option needs a fresh grant.
        if keep.is_none_or(|is| was.admin && !is.admin) {
            let (role, who) = pair(name);
            out.push(Stmt::new(format!("REVOKE {role} FROM {who}")));
        }
    }
    for (name, is) in new {
        let grant = match old.get(name) {
            None => true,
            Some(was) => was.admin != is.admin,
        };
        if grant {
            let (role, who) = pair(name);
            let option = if is.admin { " WITH ADMIN OPTION" } else { "" };
            out.push(Stmt::new(format!("GRANT {role} TO {who}{option}")));
        }
    }
}

/// `ALTER USER ... DEFAULT ROLE` when the set of default roles is not what
/// granting and revoking leaves.
fn default_roles(old: &Account, new: &Account) -> Option<Stmt> {
    let off: Vec<&String> = new.member_of.iter().filter(|(_, g)| !g.default).map(|(n, _)| n).collect();
    let was: Vec<&String> = old.member_of.iter().filter(|(n, g)| !g.default && new.member_of.contains_key(*n)).map(|(n, _)| n).collect();
    // A role granted again (for the admin option) comes back as default.
    let regranted = new.member_of.iter().any(|(n, g)| !g.default && old.member_of.get(n).is_none_or(|o| o.admin != g.admin));
    if off == was && !regranted {
        return None;
    }
    let what = if off.is_empty() {
        "ALL".to_string()
    } else if off.len() == new.member_of.len() {
        "NONE".to_string()
    } else {
        format!("ALL EXCEPT {}", off.iter().map(|n| q(n)).collect::<Vec<_>>().join(", "))
    };
    Some(Stmt::new(format!("ALTER USER {} DEFAULT ROLE {what}", q(&old.name))))
}

fn object_name(on: &Securable) -> Result<String> {
    match on {
        Securable::Object { schema, name, .. } => Ok(Dialect::Oracle.qualified(schema, name)),
        Securable::Column { schema, table, .. } => Ok(Dialect::Oracle.qualified(schema, table)),
        other => Err(Error::invalid(format!("Oracle cannot grant on {}", other.label()))),
    }
}

/// System privileges.
fn system_grants(old: &States, new: &States, who: &str, out: &mut Vec<Stmt>) -> Result<()> {
    for (p, was) in old {
        if new.get(p).is_none_or(|is| *was == State::GrantOption && *is != State::GrantOption) {
            check_privilege(p)?;
            out.push(Stmt::new(format!("REVOKE {p} FROM {who}")));
        }
    }
    for (p, is) in new {
        if old.get(p) != Some(is) {
            check_privilege(p)?;
            let option = if *is == State::GrantOption { " WITH ADMIN OPTION" } else { "" };
            out.push(Stmt::new(format!("GRANT {p} TO {who}{option}")));
        }
    }
    Ok(())
}

/// Object and column privileges. A column privilege cannot be revoked alone:
/// the privilege is revoked on the table and what remains is granted again.
fn object_grants(old: &Permissions, new: &Permissions, who: &str, out: &mut Vec<Stmt>) -> Result<()> {
    // Everything held per table (or other object) and privilege; `None` is
    // the whole object.
    type Held = BTreeMap<(String, String), BTreeMap<Option<String>, State>>;
    let gather = |perms: &Permissions| -> Result<Held> {
        let mut held = Held::new();
        for (on, states) in perms {
            let column = match on {
                Securable::Column { column, .. } => Some(column.clone()),
                Securable::Object { .. } => None,
                _ => continue,
            };
            let object = object_name(on)?;
            for (p, s) in states {
                check_privilege(p)?;
                held.entry((object.clone(), p.clone())).or_default().insert(column.clone(), *s);
            }
        }
        Ok(held)
    };
    let (was, is) = (gather(old)?, gather(new)?);
    let empty = BTreeMap::new();
    let keys: BTreeSet<&(String, String)> = was.keys().chain(is.keys()).collect();
    let grant = |out: &mut Vec<Stmt>, object: &str, p: &str, column: &Option<String>, s: State| {
        let list = column.as_ref().map(|c| format!(" ({})", q(c))).unwrap_or_default();
        let option = if s == State::GrantOption { " WITH GRANT OPTION" } else { "" };
        out.push(Stmt::new(format!("GRANT {p}{list} ON {object} TO {who}{option}")));
    };
    for key @ (object, p) in keys {
        let (a, b) = (was.get(key).unwrap_or(&empty), is.get(key).unwrap_or(&empty));
        let lost = a.iter().any(|(c, s)| b.get(c).is_none_or(|n| *s == State::GrantOption && *n != State::GrantOption));
        if lost {
            out.push(Stmt::new(format!("REVOKE {p} ON {object} FROM {who}")));
        }
        for (column, s) in b {
            if lost || a.get(column) != Some(s) {
                grant(out, object, p, column, *s);
            }
        }
    }
    Ok(())
}

/// Statements that turn `old` into `new`. Names cannot be changed in Oracle.
pub fn changes(old: &Account, new: &Account, password: Option<&str>) -> Result<Vec<Stmt>> {
    if old.name != new.name {
        return Err(Error::invalid("Oracle cannot rename users or roles"));
    }
    if !old.public {
        check_name(&old.name)?;
    }
    let who = grantee(&old.name);
    let mut out = Vec::new();
    if old.role {
        if let Some(p) = password {
            out.push(password_stmt(format!("ALTER ROLE {who}"), p, "")?);
        }
    } else if !old.public {
        let mut words = account_words(old, new)?;
        if new.expired && !old.expired {
            words.push("PASSWORD EXPIRE".into());
        }
        if old.expired && !new.expired && password.is_none() {
            return Err(Error::invalid("An expired password can only be replaced: give a new password"));
        }
        if old.locked != new.locked {
            words.push(if new.locked { "ACCOUNT LOCK".into() } else { "ACCOUNT UNLOCK".into() });
        }
        let tail: String = words.iter().map(|w| format!(" {w}")).collect();
        match password {
            Some(p) => out.push(password_stmt(format!("ALTER USER {who}"), p, &tail)?),
            None if !words.is_empty() => out.push(Stmt::new(format!("ALTER USER {who}{tail}"))),
            None => {}
        }
    }
    role_grants(&old.member_of, &new.member_of, |r| (q(r), who.clone()), &mut out);
    role_grants(&old.members, &new.members, |m| (who.clone(), grantee(m)), &mut out);
    let none = States::new();
    let system = |s: &Account| s.perms.get(&Securable::Server).cloned().unwrap_or_else(|| none.clone());
    system_grants(&system(old), &system(new), &who, &mut out)?;
    object_grants(&old.perms, &new.perms, &who, &mut out)?;
    if !old.role && !old.public {
        out.extend(default_roles(old, new));
    }
    Ok(out)
}

/// Create a user or role with everything `new` holds (also used to clone one).
pub fn create(new: &Account, password: Option<&str>) -> Result<Vec<Stmt>> {
    check_name(&new.name)?;
    let password = password.filter(|p| !p.is_empty());
    let name = q(&new.name);
    let blank = Account { name: new.name.clone(), role: new.role, ..Default::default() };
    let first = if new.role {
        let head = format!("CREATE ROLE {name}");
        match password {
            Some(p) => password_stmt(head, p, "")?,
            None => Stmt::new(head),
        }
    } else {
        let Some(p) = password else { return Err(Error::invalid("A new user needs a password")) };
        let mut words = account_words(&blank, new)?;
        if new.expired {
            words.push("PASSWORD EXPIRE".into());
        }
        if new.locked {
            words.push("ACCOUNT LOCK".into());
        }
        let tail: String = words.iter().map(|w| format!(" {w}")).collect();
        password_stmt(format!("CREATE USER {name}"), p, &tail)?
    };
    let mut out = vec![first];
    // The new account has its settings; grants are added to it.
    let made = Account {
        default_tablespace: new.default_tablespace.clone(),
        temporary_tablespace: new.temporary_tablespace.clone(),
        profile: new.profile.clone(),
        quotas: new.quotas.clone(),
        locked: new.locked,
        expired: new.expired,
        ..blank
    };
    out.extend(changes(&made, new, None)?);
    Ok(out)
}

/// What a user owns, by object type. Dropping it then needs `CASCADE`.
pub async fn owned(conn: &mut Connection, name: &str) -> Result<Vec<(String, u64)>> {
    let sql = format!("SELECT object_type, COUNT(*) FROM dba_objects WHERE owner = {} GROUP BY object_type ORDER BY 1", lit(name));
    Ok(read(conn, &sql).await?.iter().map(|r| (at(r, 0), at(r, 1).parse().unwrap_or(0))).collect())
}

pub fn drop_principal(state: &Account, cascade: bool) -> Result<Vec<Stmt>> {
    check_name(&state.name)?;
    let what = if state.role { "ROLE" } else { "USER" };
    let cascade = if cascade && !state.role { " CASCADE" } else { "" };
    Ok(vec![Stmt::new(format!("DROP {what} {}{cascade}", q(&state.name)))])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sql(s: &[Stmt]) -> Vec<String> {
        s.iter().map(|s| s.shown.clone()).collect()
    }

    fn column(name: &str) -> Securable {
        Securable::Column { db: String::new(), schema: "S".into(), table: "T".into(), column: name.into() }
    }

    #[test]
    fn passwords_are_masked_and_checked() {
        let new = Account { name: "bob".into(), ..Default::default() };
        let made = create(&new, Some("s3cret;'x")).unwrap();
        assert_eq!(made[0].shown, "CREATE USER \"bob\" IDENTIFIED BY \"********\"");
        assert_eq!(made[0].sql.as_str(), "CREATE USER \"bob\" IDENTIFIED BY \"s3cret;'x\"");
        assert!(create(&new, Some("a\"b")).is_err());
        assert!(create(&new, None).is_err());
    }

    #[test]
    fn revoking_a_column_regrants_the_others() {
        let mut old = Account { name: "U".into(), ..Default::default() };
        for c in ["A", "B"] {
            old.perms.insert(column(c), States::from([("UPDATE".into(), State::Grant)]));
        }
        let mut new = old.clone();
        new.perms.remove(&column("A"));
        assert_eq!(
            sql(&changes(&old, &new, None).unwrap()),
            ["REVOKE UPDATE ON \"S\".\"T\" FROM \"U\"", "GRANT UPDATE (\"B\") ON \"S\".\"T\" TO \"U\""]
        );
    }

    #[test]
    fn admin_option_default_roles_quotas_and_locks() {
        let mut old = Account { name: "U".into(), ..Default::default() };
        old.member_of.insert("R1".into(), Grant { admin: true, default: true });
        old.member_of.insert("R2".into(), Grant::default());
        old.quotas.insert("USERS".into(), "UNLIMITED".into());
        let mut new = old.clone();
        new.member_of.get_mut("R1").unwrap().admin = false;
        new.member_of.get_mut("R2").unwrap().default = false;
        new.quotas.clear();
        new.locked = true;
        new.perms.insert(Securable::Server, States::from([("CREATE SESSION".into(), State::GrantOption)]));
        assert_eq!(
            sql(&changes(&old, &new, None).unwrap()),
            [
                "ALTER USER \"U\" QUOTA 0 ON \"USERS\" ACCOUNT LOCK",
                "REVOKE \"R1\" FROM \"U\"",
                "GRANT \"R1\" TO \"U\"",
                "GRANT CREATE SESSION TO \"U\" WITH ADMIN OPTION",
                "ALTER USER \"U\" DEFAULT ROLE ALL EXCEPT \"R2\"",
            ]
        );
        new.quotas.insert("USERS".into(), "1 TB".into());
        assert!(changes(&old, &new, None).is_err());
        assert_eq!(size_text(100 << 20), "100M");
    }
}
