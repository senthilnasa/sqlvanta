//! User accounts and privileges (MySQL 5.7+ / MariaDB 10.2+).
//!
//! Account names and passwords cannot be bound as parameters in
//! `CREATE USER` / `GRANT`, so they are written as escaped literals;
//! privileges are restricted to a fixed list.

use mysql_async::prelude::*;
use mysql_async::Conn;
use serde::{Deserialize, Serialize};

use crate::sql::{quote_ident, quote_literal};
use crate::{Error, Result};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    pub user: String,
    pub host: String,
}

impl Account {
    pub fn sql(&self) -> String {
        format!("{}@{}", quote_literal(&self.user), quote_literal(&self.host))
    }
    pub fn label(&self) -> String {
        format!("'{}'@'{}'", self.user, self.host)
    }
}

/// Privileges offered in the UI, valid on both MySQL and MariaDB.
pub const PRIVILEGES: &[&str] = &[
    "ALL PRIVILEGES",
    "SELECT",
    "INSERT",
    "UPDATE",
    "DELETE",
    "CREATE",
    "DROP",
    "ALTER",
    "INDEX",
    "REFERENCES",
    "CREATE VIEW",
    "SHOW VIEW",
    "CREATE ROUTINE",
    "ALTER ROUTINE",
    "EXECUTE",
    "TRIGGER",
    "EVENT",
    "CREATE TEMPORARY TABLES",
    "LOCK TABLES",
    "PROCESS",
    "RELOAD",
    "SHOW DATABASES",
    "SUPER",
    "REPLICATION CLIENT",
    "REPLICATION SLAVE",
    "CREATE USER",
    "FILE",
    "GRANT OPTION",
];

/// Scope of a grant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum GrantScope {
    Global,
    Database(String),
    Table(String, String),
}

impl GrantScope {
    pub fn sql(&self) -> String {
        match self {
            GrantScope::Global => "*.*".into(),
            GrantScope::Database(d) => format!("{}.*", quote_ident(d)),
            GrantScope::Table(d, t) => format!("{}.{}", quote_ident(d), quote_ident(t)),
        }
    }
}

pub async fn list_accounts(conn: &mut Conn) -> Result<Vec<Account>> {
    let rows: Vec<(String, String)> = conn
        .query("SELECT User, Host FROM mysql.user ORDER BY User, Host")
        .await
        .map_err(|e| match Error::from(e) {
            Error::Server { code: 1142, .. } => Error::invalid(
                "You need SELECT privilege on mysql.user to manage users",
            ),
            other => other,
        })?;
    Ok(rows.into_iter().map(|(user, host)| Account { user, host }).collect())
}

pub async fn show_grants(conn: &mut Conn, a: &Account) -> Result<Vec<String>> {
    let rows: Vec<String> = conn.query(format!("SHOW GRANTS FOR {}", a.sql())).await?;
    Ok(rows)
}

fn check_privs(privs: &[String]) -> Result<()> {
    if privs.is_empty() {
        return Err(Error::invalid("Select at least one privilege"));
    }
    for p in privs {
        if !PRIVILEGES.contains(&p.as_str()) {
            return Err(Error::invalid(format!("Unknown privilege '{p}'")));
        }
    }
    Ok(())
}

pub fn create_user_sql(a: &Account, password: &str) -> Result<String> {
    if a.user.is_empty() {
        return Err(Error::invalid("User name is required"));
    }
    if a.host.is_empty() {
        return Err(Error::invalid("Host is required (use % for any host)"));
    }
    Ok(format!("CREATE USER {} IDENTIFIED BY {}", a.sql(), quote_literal(password)))
}

pub fn set_password_sql(a: &Account, password: &str) -> String {
    format!("ALTER USER {} IDENTIFIED BY {}", a.sql(), quote_literal(password))
}

pub fn drop_user_sql(a: &Account) -> String {
    format!("DROP USER {}", a.sql())
}

pub fn rename_user_sql(a: &Account, to: &Account) -> String {
    format!("RENAME USER {} TO {}", a.sql(), to.sql())
}

pub fn grant_sql(a: &Account, privs: &[String], scope: &GrantScope, with_grant: bool) -> Result<String> {
    check_privs(privs)?;
    let grant_opt = privs.iter().any(|p| p == "GRANT OPTION");
    let list: Vec<&str> = privs
        .iter()
        .filter(|p| p.as_str() != "GRANT OPTION")
        .map(String::as_str)
        .collect();
    if list.is_empty() {
        return Err(Error::invalid("Select at least one privilege besides GRANT OPTION"));
    }
    Ok(format!(
        "GRANT {} ON {} TO {}{}",
        list.join(", "),
        scope.sql(),
        a.sql(),
        if with_grant || grant_opt { " WITH GRANT OPTION" } else { "" }
    ))
}

pub fn revoke_sql(a: &Account, privs: &[String], scope: &GrantScope) -> Result<String> {
    check_privs(privs)?;
    Ok(format!("REVOKE {} ON {} FROM {}", privs.join(", "), scope.sql(), a.sql()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn acc() -> Account {
        Account {
            user: "app".into(),
            host: "%".into(),
        }
    }

    #[test]
    fn user_statements() {
        assert_eq!(
            create_user_sql(&acc(), "p'w").unwrap(),
            "CREATE USER 'app'@'%' IDENTIFIED BY 'p''w'"
        );
        assert_eq!(drop_user_sql(&acc()), "DROP USER 'app'@'%'");
    }

    #[test]
    fn grants() {
        let g = grant_sql(&acc(), &["SELECT".into(), "INSERT".into()], &GrantScope::Database("shop".into()), false).unwrap();
        assert_eq!(g, "GRANT SELECT, INSERT ON `shop`.* TO 'app'@'%'");
        assert!(grant_sql(&acc(), &["SELECT; DROP".into()], &GrantScope::Global, false).is_err());
        let r = revoke_sql(&acc(), &["ALL PRIVILEGES".into()], &GrantScope::Table("d".into(), "t".into())).unwrap();
        assert_eq!(r, "REVOKE ALL PRIVILEGES ON `d`.`t` FROM 'app'@'%'");
    }

    #[test]
    fn injection_in_account_name_is_escaped() {
        let a = Account {
            user: "x'@'%' IDENTIFIED BY 'y'; --".into(),
            host: "%".into(),
        };
        let s = drop_user_sql(&a);
        assert_eq!(s, "DROP USER 'x''@''%'' IDENTIFIED BY ''y''; --'@'%'");
    }
}
