//! MySQL / MariaDB user accounts and privileges. PostgreSQL roles and SQL
//! Server logins and users are in [`crate::users`].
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
    pub host: String,
}

/// Something privileges are given on.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Object {
    Global,
    /// On MySQL this is the pattern as the server stores it (`my\_db`).
    Database(String),
    Table(String, String),
    Column(String, String, String),
    Routine {
        database: String,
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
    pub flavor: Flavor,
    version: (u16, u16, u16),
    /// Global privileges.
    global: Vec<String>,
    /// Authentication plugins.
    pub plugins: Vec<String>,
}

impl Server {
    fn maria(&self) -> bool {
        self.flavor == Flavor::MariaDb
    }
    /// Choosing the authentication plugin (MySQL 5.7+, MariaDB 10.4+).
    pub fn has_plugins(&self) -> bool {
        self.version >= if self.maria() { (10, 4, 0) } else { (5, 7, 0) }
    }
    /// Lock the account.
    pub fn has_lock(&self) -> bool {
        self.version >= if self.maria() { (10, 4, 2) } else { (5, 7, 6) }
    }
    pub fn has_expire(&self) -> bool {
        self.version >= if self.maria() { (10, 4, 3) } else { (5, 7, 4) }
    }

    pub fn label(&self, a: &Account) -> String {
        format!("'{}'@'{}'", a.user, a.host)
    }

    /// The account in a statement.
    fn name(&self, a: &Account) -> String {
        format!("{}@{}", lit(&a.user), lit(&a.host))
    }
}

fn lit(v: &str) -> String {
    Dialect::MySql.quote_literal(v)
}

fn ident(v: &str) -> String {
    Dialect::MySql.quote_ident(v)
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

/// Ask the server what it offers.
pub async fn server(conn: &mut Connection, info: &ServerInfo) -> Result<Server> {
    if conn.dialect() != Dialect::MySql {
        return Err(Error::invalid("This is the MySQL / MariaDB user manager"));
    }
    let mut s = Server { flavor: info.flavor, version: (info.major, info.minor, info.patch), global: Vec::new(), plugins: Vec::new() };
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
    Ok(s)
}

/// The privileges that can be given on an object of this kind.
pub fn privileges(s: &Server, o: &Object) -> Vec<String> {
    let extra =
        |list: &mut Vec<&str>, names: &[&'static str]| list.extend(names.iter().filter(|n| s.global.iter().any(|g| g == *n)).copied());
    let mut v: Vec<&str> = match o {
        Object::Global => return s.global.clone(),
        Object::Database(_) => {
            let mut v = vec!["SELECT", "INSERT", "UPDATE", "DELETE", "CREATE", "DROP", "ALTER", "INDEX", "REFERENCES"];
            v.extend(["CREATE VIEW", "SHOW VIEW", "CREATE ROUTINE", "ALTER ROUTINE", "EXECUTE", "EVENT", "TRIGGER"]);
            v.extend(["CREATE TEMPORARY TABLES", "LOCK TABLES"]);
            extra(&mut v, &["DELETE HISTORY", "SHOW CREATE ROUTINE"]);
            v.push(GRANT_OPTION);
            v
        }
        Object::Table(..) => {
            let mut v = vec!["SELECT", "INSERT", "UPDATE", "DELETE", "CREATE", "DROP", "ALTER", "INDEX", "REFERENCES"];
            v.extend(["CREATE VIEW", "SHOW VIEW", "TRIGGER"]);
            extra(&mut v, &["DELETE HISTORY"]);
            v.push(GRANT_OPTION);
            v
        }
        Object::Column(..) => vec!["SELECT", "INSERT", "UPDATE", "REFERENCES"],
        Object::Routine { .. } => {
            let mut v = vec!["EXECUTE", "ALTER ROUTINE"];
            extra(&mut v, &["SHOW CREATE ROUTINE"]);
            v.push(GRANT_OPTION);
            v
        }
    };
    v.dedup();
    v.into_iter().map(str::to_string).collect()
}

pub async fn list_accounts(conn: &mut Connection) -> Result<Vec<Account>> {
    let sql = "SELECT User, Host FROM mysql.user ORDER BY User, Host";
    Ok(rows(conn, sql).await?.iter().map(|r| Account { user: at(r, 0), host: at(r, 1) }).collect())
}

/// Routines of a database as `(name, is_procedure)`.
pub async fn routines(conn: &mut Connection, db: &str) -> Result<Vec<(String, bool)>> {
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
pub fn database_key(grants: &Grants, db: &str) -> String {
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

/// The privileges an account holds now.
pub async fn grants(conn: &mut Connection, s: &Server, a: &Account) -> Result<Grants> {
    let mut out = Grants::new();
    for r in rows(conn, &format!("SHOW GRANTS FOR {}", s.name(a))).await? {
        parse_grant(s, &at(&r, 0), &mut out);
    }
    // SHOW GRANTS leaves column grants out under ALL PRIVILEGES.
    let grantee = lit(&format!("'{}'@'{}'", a.user, a.host));
    let q = format!(
        "SELECT TABLE_SCHEMA, TABLE_NAME, COLUMN_NAME, PRIVILEGE_TYPE FROM information_schema.COLUMN_PRIVILEGES \
         WHERE GRANTEE = {grantee}"
    );
    for r in rows(conn, &q).await? {
        let o = Object::Column(at(&r, 0), at(&r, 1), at(&r, 2));
        out.entry(o).or_default().insert(at(&r, 3).to_ascii_uppercase());
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Changing grants
// ---------------------------------------------------------------------------

/// The `ON ...` target of a statement.
fn target(o: &Object) -> String {
    match o {
        Object::Global => "*.*".into(),
        Object::Database(p) => format!("{}.*", ident(p)),
        Object::Table(db, t) | Object::Column(db, t, _) => format!("{}.{}", ident(db), ident(t)),
        Object::Routine { database, name, procedure } => {
            format!("{} {}.{}", if *procedure { "PROCEDURE" } else { "FUNCTION" }, ident(database), ident(name))
        }
    }
}

/// GRANT or REVOKE statements for one object; `columns` holds the column
/// lists of column privileges.
fn statement(s: &Server, a: &Account, o: &Object, verb: &str, list: &str, with_option: bool) -> String {
    let grant = verb == "GRANT";
    let to = if grant { "TO" } else { "FROM" };
    let option = if with_option && grant { " WITH GRANT OPTION" } else { "" };
    format!("{verb} {list} ON {} {to} {}{option}", target(o), s.name(a))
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
            // Revoking on the table takes the column privilege with it, so it
            // has to be written again.
            let table = Object::Table(db.clone(), t.clone());
            let (b, a2) = (old.get(&table).unwrap_or(&empty), new.get(&table).unwrap_or(&empty));
            let lost: BTreeSet<&String> = b.difference(a2).collect();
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
        let join = |v: &[&String]| v.iter().filter(|p| p.as_str() != GRANT_OPTION).map(|p| p.as_str()).collect::<Vec<_>>().join(", ");
        let option_added = added.iter().any(|p| *p == GRANT_OPTION);
        let option_removed = removed.iter().any(|p| *p == GRANT_OPTION);
        let gone = join(&removed);
        if !gone.is_empty() {
            revokes.push(statement(s, a, o, "REVOKE", &gone, false));
        }
        if option_removed {
            revokes.push(statement(s, a, o, "REVOKE", GRANT_OPTION, false));
        }
        let mut list = join(&added);
        let with_option = after.contains(GRANT_OPTION);
        if list.is_empty() && option_added {
            list = "USAGE".into();
        }
        if !list.is_empty() {
            grants.push(statement(s, a, o, "GRANT", &list, with_option && option_added));
        }
    }
    for (map, verb, out) in [(col_revoke, "REVOKE", &mut revokes), (col_grant, "GRANT", &mut grants)] {
        for ((db, table), privs) in map {
            let list: Vec<String> = privs
                .into_iter()
                .map(|(p, cols)| format!("{p} ({})", cols.iter().map(|c| ident(c)).collect::<Vec<_>>().join(", ")))
                .collect();
            let o = Object::Column(db, table, String::new());
            out.push(statement(s, a, &o, verb, &list.join(", "), false));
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
    /// Simultaneous connections.
    pub user_connections: u64,
    pub locked: bool,
    pub expired: bool,
}

pub async fn settings(conn: &mut Connection, s: &Server, a: &Account) -> Result<Settings> {
    let mut out = Settings::default();
    let q = format!(
        "SELECT plugin, max_questions, max_updates, max_connections, max_user_connections FROM mysql.user \
         WHERE User = {} AND Host = {}",
        lit(&a.user),
        lit(&a.host)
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
    Ok(out)
}

fn validate(a: &Account) -> Result<()> {
    if a.host.is_empty() {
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
    let pw = password.map(lit);
    let plugin = if plugin.is_empty() { String::new() } else { ident(plugin) };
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
    if !limits.is_empty() {
        out.push_str(&format!(" WITH {}", limits.join(" ")));
    }
    if s.has_expire() && new.expired && !old.expired {
        out.push_str(" PASSWORD EXPIRE");
    }
    if s.has_lock() && old.locked != new.locked {
        out.push_str(if new.locked { " ACCOUNT LOCK" } else { " ACCOUNT UNLOCK" });
    }
    out
}

pub fn create_sql(s: &Server, a: &Account, password: &str, new: &Settings) -> Result<Vec<String>> {
    validate(a)?;
    let name = s.name(a);
    // A plugin without a stored password takes none.
    let pw = (!password.is_empty() || new.plugin.is_empty()).then_some(password);
    let old = Settings::default();
    Ok(vec![format!("CREATE USER {name}{}{}", identified(s, &new.plugin, pw)?, options(s, &old, new))])
}

/// Change the password, plugin, limits, lock and expiry of an account.
pub fn alter_sql(s: &Server, a: &Account, password: Option<&str>, old: &Settings, new: &Settings) -> Result<Vec<String>> {
    validate(a)?;
    let plugin = if new.plugin != old.plugin || password.is_some() { new.plugin.as_str() } else { "" };
    let auth = identified(s, plugin, password)?;
    let opts = options(s, old, new);
    let changed = !auth.is_empty() || !opts.is_empty();
    Ok(changed.then(|| format!("ALTER USER {}{auth}{opts}", s.name(a))).into_iter().collect())
}

pub fn rename_sql(s: &Server, a: &Account, to: &Account) -> Result<String> {
    validate(to)?;
    Ok(format!("RENAME USER {} TO {}", s.name(a), s.name(to)))
}

pub fn drop_sql(s: &Server, a: &Account) -> String {
    format!("DROP USER {}", s.name(a))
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
        Server {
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
        assert_eq!(database_key(&g, "my_db"), r"my\_db");
        assert_eq!(database_key(&g, "o_x"), r"o\_x");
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
