//! Transaction state of one session, followed from the statements it runs,
//! and the statements behind the Transaction menu.

use super::text::{pieces, words, Kind};
use crate::engine::Dialect;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Isolation {
    RepeatableRead,
    ReadCommitted,
    ReadUncommitted,
    Serializable,
}

impl Isolation {
    pub const ALL: [Isolation; 4] = [Self::RepeatableRead, Self::ReadCommitted, Self::ReadUncommitted, Self::Serializable];

    pub fn label(self) -> &'static str {
        match self {
            Self::RepeatableRead => "Repeatable read",
            Self::ReadCommitted => "Read committed",
            Self::ReadUncommitted => "Read uncommitted",
            Self::Serializable => "Serializable",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartMode {
    Plain,
    ConsistentSnapshot,
    ReadOnly,
    ReadWrite,
}

/// `AND CHAIN` / `RELEASE` options of COMMIT and ROLLBACK.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    Plain,
    Chain,
    NoChain,
    Release,
    NoRelease,
}

/// What the Transaction menu can ask for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TxnCommand {
    Autocommit(bool),
    Isolation(Isolation),
    Start(StartMode),
    Commit(End),
    Rollback(End),
    Savepoint(String),
    ReleaseSavepoint(String),
    RollbackTo(String),
}

impl TxnCommand {
    /// The statement for `dialect`; `None` when the engine has no such thing.
    pub fn sql(&self, d: Dialect) -> Option<String> {
        use Dialect::*;
        let name = |n: &str| d.quote_ident(n);
        let end = |e: &End| match (e, d) {
            (End::Plain, _) => Some(""),
            (End::Chain, MySql | Postgres) => Some(" AND CHAIN"),
            (End::NoChain, MySql | Postgres) => Some(" AND NO CHAIN"),
            (End::Release, MySql) => Some(" RELEASE"),
            (End::NoRelease, MySql) => Some(" NO RELEASE"),
            _ => None,
        };
        Some(match self {
            Self::Autocommit(on) => match d {
                MySql => format!("SET autocommit = {}", u8::from(*on)),
                SqlServer => format!("SET IMPLICIT_TRANSACTIONS {}", if *on { "OFF" } else { "ON" }),
                Oracle => format!("SET AUTOCOMMIT {}", if *on { "ON" } else { "OFF" }),
                Postgres | Sqlite => return None,
            },
            Self::Isolation(i) => {
                let level = i.label().to_ascii_uppercase();
                match d {
                    MySql => format!("SET SESSION TRANSACTION ISOLATION LEVEL {level}"),
                    Postgres => format!("SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL {level}"),
                    SqlServer => format!("SET TRANSACTION ISOLATION LEVEL {level}"),
                    Oracle if matches!(i, Isolation::ReadCommitted | Isolation::Serializable) => {
                        format!("ALTER SESSION SET ISOLATION_LEVEL = {}", level.replace(' ', "_"))
                            .replace("READ_COMMITTED", "READ COMMITTED")
                    }
                    Oracle | Sqlite => return None,
                }
            }
            Self::Start(m) => match (d, m) {
                (MySql, StartMode::Plain) => "START TRANSACTION".into(),
                (MySql, StartMode::ConsistentSnapshot) => "START TRANSACTION WITH CONSISTENT SNAPSHOT".into(),
                (MySql, StartMode::ReadOnly) => "START TRANSACTION READ ONLY".into(),
                (MySql, StartMode::ReadWrite) => "START TRANSACTION READ WRITE".into(),
                (Postgres, StartMode::Plain) => "BEGIN".into(),
                (Postgres, StartMode::ReadOnly) => "BEGIN READ ONLY".into(),
                (Postgres, StartMode::ReadWrite) => "BEGIN READ WRITE".into(),
                (SqlServer, StartMode::Plain) => "BEGIN TRANSACTION".into(),
                (Sqlite, StartMode::Plain) => "BEGIN".into(),
                (Oracle, StartMode::Plain | StartMode::ReadWrite) => "SET TRANSACTION READ WRITE".into(),
                (Oracle, StartMode::ReadOnly) => "SET TRANSACTION READ ONLY".into(),
                _ => return None,
            },
            Self::Commit(e) => format!("COMMIT{}", end(e)?),
            Self::Rollback(e) => format!("ROLLBACK{}", end(e)?),
            Self::Savepoint(n) => match d {
                SqlServer => format!("SAVE TRANSACTION {}", name(n)),
                _ => format!("SAVEPOINT {}", name(n)),
            },
            Self::ReleaseSavepoint(n) => match d {
                SqlServer | Oracle => return None,
                _ => format!("RELEASE SAVEPOINT {}", name(n)),
            },
            Self::RollbackTo(n) => match d {
                SqlServer => format!("ROLLBACK TRANSACTION {}", name(n)),
                _ => format!("ROLLBACK TO SAVEPOINT {}", name(n)),
            },
        })
    }
}

/// What the session is known to be doing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TxnState {
    pub autocommit: bool,
    /// A transaction is open (uncommitted work may exist).
    pub open: bool,
    pub isolation: Option<Isolation>,
    /// Oldest first.
    pub savepoints: Vec<String>,
    /// SQLite: the transaction was opened by the first savepoint.
    opened_by_savepoint: bool,
}

impl Default for TxnState {
    fn default() -> Self {
        Self { autocommit: true, open: false, isolation: None, savepoints: Vec::new(), opened_by_savepoint: false }
    }
}

/// Whether `sql` ends an open MySQL transaction by itself (DDL and friends).
pub fn implicit_commit(sql: &str, d: Dialect) -> bool {
    if d == Dialect::Oracle {
        // Every DDL statement commits; ALTER SESSION and ALTER SYSTEM are not DDL.
        let w = words(sql);
        let at = |i: usize| w.get(i).map(String::as_str).unwrap_or("");
        return match at(0) {
            "ALTER" => !matches!(at(1), "SESSION" | "SYSTEM"),
            "CREATE" | "DROP" | "TRUNCATE" | "RENAME" | "GRANT" | "REVOKE" | "COMMENT" | "ANALYZE" | "PURGE" | "FLASHBACK" => true,
            _ => false,
        };
    }
    if d != Dialect::MySql {
        return false;
    }
    let w = words(sql);
    let at = |i: usize| w.get(i).map(String::as_str).unwrap_or("");
    match at(0) {
        "CREATE" | "DROP" => at(1) != "TEMPORARY",
        "ALTER" | "TRUNCATE" | "RENAME" | "GRANT" | "REVOKE" | "OPTIMIZE" | "REPAIR" | "FLUSH" | "INSTALL" | "UNINSTALL" => true,
        "ANALYZE" => w.iter().take(3).any(|x| x == "TABLE"),
        "LOCK" => at(1) == "TABLES" || at(1) == "TABLE",
        "START" => at(1) == "TRANSACTION",
        "BEGIN" => true,
        _ => false,
    }
}

impl TxnState {
    /// The session is gone: nothing is open and settings are the defaults.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    fn close(&mut self) {
        self.open = false;
        self.savepoints.clear();
        self.opened_by_savepoint = false;
    }

    fn begin(&mut self) {
        self.close();
        self.open = true;
    }

    fn position(&self, name: &str) -> Option<usize> {
        self.savepoints.iter().position(|s| s.eq_ignore_ascii_case(name))
    }

    /// Follow one statement. `error` is the server's message when it failed.
    pub fn apply(&mut self, sql: &str, d: Dialect, error: Option<&str>) {
        // A failing DDL statement still commits first; a deadlock rolls back.
        if implicit_commit(sql, d) {
            self.close();
        }
        if let Some(e) = error {
            if e.contains("Deadlock found") || e.contains("connection was lost") {
                self.close();
            }
            return;
        }
        let w = words(sql);
        let at = |i: usize| w.get(i).map(String::as_str).unwrap_or("");
        // The last name of the statement, quotes removed.
        let name = || {
            pieces(sql)
                .iter()
                .rev()
                .find(|p| matches!(p.kind, Kind::Word | Kind::Quoted))
                .map(|p| p.text(sql).trim_matches(['`', '"', '[', ']']).to_string())
                .unwrap_or_default()
        };
        let chained = || w.windows(2).any(|x| x[0] == "AND" && x[1] == "CHAIN");
        match at(0) {
            // A PL/SQL block, not a transaction.
            "BEGIN" if d == Dialect::Oracle => {}
            "BEGIN" => {
                let txn = d != Dialect::SqlServer || matches!(at(1), "TRAN" | "TRANSACTION" | "DISTRIBUTED");
                if txn {
                    self.begin();
                }
            }
            "START" if at(1) == "TRANSACTION" => self.begin(),
            "COMMIT" => {
                let chain = chained();
                self.close();
                self.open = chain;
            }
            "END" if matches!(d, Dialect::Postgres | Dialect::Sqlite) => self.close(),
            "ABORT" if d == Dialect::Postgres => self.close(),
            "ROLLBACK" => {
                let to = w.iter().any(|x| x == "TO") || d == Dialect::SqlServer && w.len() > 2 && self.position(&name()).is_some();
                if to {
                    if let Some(i) = self.position(&name()) {
                        self.savepoints.truncate(i + 1);
                    }
                } else {
                    let chain = chained();
                    self.close();
                    self.open = chain;
                }
            }
            "SAVEPOINT" => self.add_savepoint(name(), d),
            "SAVE" if d == Dialect::SqlServer && matches!(at(1), "TRAN" | "TRANSACTION") => self.add_savepoint(name(), d),
            "RELEASE" => {
                if let Some(i) = self.position(&name()) {
                    self.savepoints.truncate(i);
                    if i == 0 && self.opened_by_savepoint {
                        self.close();
                    }
                }
            }
            "SET" => self.apply_set(&w, d),
            first => {
                let data = matches!(first, "INSERT" | "UPDATE" | "DELETE" | "REPLACE" | "LOAD" | "MERGE")
                    || matches!(first, "SELECT" | "WITH") && w.iter().any(|x| x == "FROM");
                if data && !self.autocommit {
                    self.open = true;
                }
            }
        }
    }

    fn add_savepoint(&mut self, name: String, d: Dialect) {
        if d == Dialect::Sqlite && !self.open {
            self.open = true;
            self.opened_by_savepoint = true;
        }
        // In Oracle a savepoint starts the transaction.
        if d == Dialect::Oracle {
            self.open = true;
        }
        // Outside a transaction MySQL forgets the savepoint at once.
        if self.open || !self.autocommit {
            if let Some(i) = self.position(&name) {
                self.savepoints.remove(i);
            }
            self.savepoints.push(name);
        }
    }

    fn apply_set(&mut self, w: &[String], d: Dialect) {
        let has = |x: &str| w.iter().any(|y| y == x);
        if d == Dialect::Oracle {
            if has("TRANSACTION") && w.get(1).map(String::as_str) == Some("TRANSACTION") {
                self.begin();
                return;
            }
            if has("AUTOCOMMIT") {
                self.autocommit = has("ON");
                if self.autocommit {
                    self.close();
                }
                return;
            }
        }
        if d == Dialect::SqlServer && has("IMPLICIT_TRANSACTIONS") {
            self.autocommit = has("OFF");
            return;
        }
        if d == Dialect::MySql {
            let global = w.iter().any(|x| x == "GLOBAL" || x.starts_with("@@GLOBAL"));
            let var = w.iter().position(|x| x == "AUTOCOMMIT" || x.ends_with("@AUTOCOMMIT"));
            let var =
                var.or_else(|| w.windows(3).position(|x| x[0].starts_with("@@") && x[1] == "." && x[2] == "AUTOCOMMIT").map(|i| i + 2));
            if let Some(i) = var.filter(|_| !global) {
                let value = w[i + 1..].iter().find(|x| *x != "=" && *x != ":").map(String::as_str).unwrap_or("");
                match value {
                    "1" | "ON" | "TRUE" => {
                        if !self.autocommit {
                            self.close();
                        }
                        self.autocommit = true;
                    }
                    "0" | "OFF" | "FALSE" => self.autocommit = false,
                    _ => {}
                }
            }
        }
        if has("ISOLATION") && has("LEVEL") {
            // Without SESSION, MySQL applies it to the next transaction only.
            let lasting = d != Dialect::MySql || has("SESSION") || has("@@SESSION");
            if lasting && !has("GLOBAL") {
                self.isolation = if has("SERIALIZABLE") {
                    Some(Isolation::Serializable)
                } else if has("UNCOMMITTED") {
                    Some(Isolation::ReadUncommitted)
                } else if has("COMMITTED") {
                    Some(Isolation::ReadCommitted)
                } else {
                    Some(Isolation::RepeatableRead)
                };
            }
        }
    }

    /// Statements of a script that would commit a transaction on their own,
    /// counting transactions the script itself opens.
    pub fn commit_risks<'a>(&self, statements: impl IntoIterator<Item = &'a str>, d: Dialect) -> Vec<&'a str> {
        let mut state = self.clone();
        let mut out = Vec::new();
        for s in statements {
            let starts = matches!(words(s).first().map(String::as_str), Some("BEGIN" | "START"));
            if state.open && !starts && implicit_commit(s, d) {
                out.push(s);
            }
            state.apply(s, d, None);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Dialect::*;

    fn run(d: Dialect, stmts: &[&str]) -> TxnState {
        let mut t = TxnState::default();
        for s in stmts {
            t.apply(s, d, None);
        }
        t
    }

    #[test]
    fn follows_typed_statements() {
        assert!(run(MySql, &["start transaction", "insert into t values (1)"]).open);
        assert!(!run(MySql, &["begin", "commit"]).open);
        assert!(run(MySql, &["begin", "commit and chain"]).open);
        assert!(!run(MySql, &["begin", "commit and no chain release"]).open);
        assert!(!run(MySql, &["begin", "create table x (a int)"]).open);
        assert!(run(MySql, &["begin", "create temporary table x (a int)"]).open);
        assert!(run(Postgres, &["begin", "create table x (a int)"]).open);
        assert!(!run(SqlServer, &["BEGIN SELECT 1 END"]).open);
        assert!(run(SqlServer, &["BEGIN TRAN"]).open);
    }

    #[test]
    fn autocommit_off() {
        let t = run(MySql, &["SET autocommit = 0"]);
        assert!(!t.autocommit && !t.open);
        assert!(run(MySql, &["set @@session.autocommit=0", "update t set a=1"]).open);
        let t = run(MySql, &["set autocommit=0", "delete from t where 1", "set autocommit=1"]);
        assert!(t.autocommit && !t.open);
        assert!(run(MySql, &["set global autocommit=0"]).autocommit);
        assert!(run(SqlServer, &["SET IMPLICIT_TRANSACTIONS ON", "insert into t values (1)"]).open);
    }

    #[test]
    fn savepoints() {
        let t = run(MySql, &["begin", "savepoint a", "savepoint `b`", "savepoint c", "rollback to savepoint b"]);
        assert_eq!(t.savepoints, ["a", "b"]);
        assert!(t.open);
        assert_eq!(run(MySql, &["begin", "savepoint a", "savepoint b", "release savepoint a"]).savepoints, Vec::<String>::new());
        assert!(run(MySql, &["savepoint a"]).savepoints.is_empty());
        assert!(!run(Sqlite, &["savepoint a", "release a"]).open);
        assert_eq!(run(SqlServer, &["begin tran", "save tran s1", "rollback tran s1"]).savepoints, ["s1"]);
    }

    #[test]
    fn failures_and_isolation() {
        let mut t = run(MySql, &["begin"]);
        t.apply("select nope", MySql, Some("Unknown column"));
        assert!(t.open);
        t.apply("update t set a=1", MySql, Some("Deadlock found when trying to get lock"));
        assert!(!t.open);
        assert_eq!(run(MySql, &["set session transaction isolation level read committed"]).isolation, Some(Isolation::ReadCommitted));
        assert_eq!(run(MySql, &["set transaction isolation level serializable"]).isolation, None);
    }

    #[test]
    fn warns_about_commits() {
        let t = run(MySql, &["begin"]);
        assert_eq!(t.commit_risks(["insert into t values (1)", "drop table t"], MySql), ["drop table t"]);
        assert_eq!(TxnState::default().commit_risks(["begin", "truncate t"], MySql), ["truncate t"]);
        assert!(TxnState::default().commit_risks(["truncate t"], MySql).is_empty());
        assert!(t.commit_risks(["drop table t"], Postgres).is_empty());
    }

    #[test]
    fn menu_statements() {
        assert_eq!(TxnCommand::Commit(End::Chain).sql(MySql).unwrap(), "COMMIT AND CHAIN");
        assert_eq!(TxnCommand::Rollback(End::Release).sql(Postgres), None);
        assert_eq!(TxnCommand::Savepoint("a`b".into()).sql(MySql).unwrap(), "SAVEPOINT `a``b`");
        assert_eq!(TxnCommand::Autocommit(true).sql(Sqlite), None);
    }
}
