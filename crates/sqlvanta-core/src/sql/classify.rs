//! Lightweight statement classification used to decide how to execute a
//! statement and whether to ask the user for confirmation first.

use super::lex::{lex, Kind, Mode, Token};
use crate::engine::Dialect;

/// What kind of statement this is, by its leading keyword.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatementKind {
    /// SELECT, SHOW, DESCRIBE, EXPLAIN, WITH, VALUES, TABLE, CALL...
    /// Statements that may return a result set.
    Query,
    /// INSERT, UPDATE, DELETE, REPLACE, LOAD DATA...
    Dml,
    /// CREATE, ALTER, DROP, TRUNCATE, RENAME...
    Ddl,
    /// BEGIN, START TRANSACTION, COMMIT, ROLLBACK, SAVEPOINT...
    Transaction,
    /// USE, SET, GRANT, REVOKE, KILL, FLUSH, anything else.
    Other,
}

/// Why a statement is considered dangerous. Shown to the user in the
/// confirmation dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Danger {
    pub reason: String,
}

/// Remove leading whitespace and comments (but keep MySQL executable
/// comments `/*! ... */`, which are real SQL).
pub fn strip_leading_comments(sql: &str) -> &str {
    let mut s = sql;
    loop {
        let t = s.trim_start();
        if t.starts_with("--") {
            let next = t.as_bytes().get(2);
            if next.map(|b| b.is_ascii_whitespace()).unwrap_or(true) {
                s = t.find('\n').map(|p| &t[p + 1..]).unwrap_or("");
                continue;
            }
        }
        if t.starts_with('#') {
            s = t.find('\n').map(|p| &t[p + 1..]).unwrap_or("");
            continue;
        }
        if t.starts_with("/*") && !t.starts_with("/*!") {
            s = t.find("*/").map(|p| &t[p + 2..]).unwrap_or("");
            continue;
        }
        return t;
    }
}

/// Upper-cased leading keywords (up to `n`).
pub fn leading_keywords(sql: &str, n: usize) -> Vec<String> {
    let body = strip_leading_comments(sql);
    body.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|w| !w.is_empty())
        .take(n)
        .map(|w| w.to_ascii_uppercase())
        .collect()
}

/// Classify a single MySQL statement and flag dangerous ones.
pub fn classify(sql: &str) -> (StatementKind, Option<Danger>) {
    classify_for(sql, Dialect::MySql)
}

/// [`classify`], reading the statement as the server of `d` does.
pub fn classify_for(sql: &str, d: Dialect) -> (StatementKind, Option<Danger>) {
    let all = lex(sql, d, Mode::default());
    let t = executed(&all);
    let word = |i: usize| t.get(i).filter(|t| t.kind == Kind::Word).map_or("", |t| t.text.as_str());
    let first = word(0);
    let kind = match first {
        "SELECT" | "SHOW" | "DESCRIBE" | "DESC" | "EXPLAIN" | "WITH" | "VALUES" | "TABLE" | "CALL" | "ANALYZE" | "CHECK" | "CHECKSUM"
        | "OPTIMIZE" | "REPAIR" | "HELP" => StatementKind::Query,
        "INSERT" | "UPDATE" | "DELETE" | "REPLACE" | "LOAD" => StatementKind::Dml,
        "CREATE" | "ALTER" | "DROP" | "TRUNCATE" | "RENAME" => StatementKind::Ddl,
        "BEGIN" | "START" | "COMMIT" | "ROLLBACK" | "SAVEPOINT" | "RELEASE" | "XA" => StatementKind::Transaction,
        _ => StatementKind::Other,
    };

    let has = |kw: &str| t.iter().any(|t| t.is(kw));
    // A CTE that writes, on its own or ahead of the main statement.
    let cte = |verb: &str| first == "WITH" && t.windows(2).any(|w| (w[0].punct('(') || w[0].punct(')')) && w[1].is(verb));
    let danger = match first {
        "DROP" => Some(format!("DROP {} permanently removes the object and its data", word(1))),
        "TRUNCATE" => Some("TRUNCATE removes every row of the table".to_string()),
        "DELETE" if !has("WHERE") => Some("DELETE without a WHERE clause removes every row".to_string()),
        "UPDATE" if !has("WHERE") => Some("UPDATE without a WHERE clause changes every row".to_string()),
        "ALTER" if has("DROP") => Some("ALTER ... DROP removes columns, indexes or partitions".to_string()),
        _ if cte("DELETE") && !has("WHERE") => Some("DELETE without a WHERE clause removes every row".to_string()),
        _ if cte("UPDATE") && !has("WHERE") => Some("UPDATE without a WHERE clause changes every row".to_string()),
        _ => None,
    }
    .map(|reason| Danger { reason });

    (kind, danger)
}

/// The tokens of the statement that runs: what follows `EXPLAIN ANALYZE` (or
/// MariaDB's `ANALYZE`), which execute what they measure.
fn executed(t: &[Token]) -> &[Token] {
    let first = |t: &[Token], words: &[&str]| t.first().is_some_and(|x| words.iter().any(|w| x.is(w)));
    if first(t, &["EXPLAIN", "DESCRIBE", "DESC"]) {
        let (analyze, rest) = explain_options(&t[1..]);
        if analyze {
            return rest;
        }
    } else if first(t, &["ANALYZE"]) && t.iter().skip(1).any(|x| x.is("SELECT") || x.is("UPDATE") || x.is("DELETE")) {
        return &t[1..];
    }
    t
}

/// Skip the options of `EXPLAIN`: whether they ask to run the statement, and
/// what follows them.
fn explain_options(mut t: &[Token]) -> (bool, &[Token]) {
    let mut analyze = false;
    while let Some(first) = t.first() {
        if first.punct('(') && !t.get(1).is_some_and(|x| x.punct('(') || starts_query(x)) {
            let end = t.iter().position(|x| x.punct(')')).unwrap_or(t.len() - 1);
            // A quoted option name may spell ANALYZE.
            analyze |= t[..end].iter().any(|x| x.is("ANALYZE") || x.is("ANALYSE") || x.kind == Kind::Name);
            t = &t[end + 1..];
        } else if first.is("ANALYZE") || first.is("ANALYSE") {
            analyze = true;
            t = &t[1..];
        } else if first.is("FORMAT") {
            let skip = if t.get(1).is_some_and(|x| x.punct('=')) { 3 } else { 2 };
            t = &t[skip.min(t.len())..];
        } else if ["VERBOSE", "EXTENDED", "PARTITIONS", "QUERY", "PLAN"].iter().any(|w| first.is(w)) {
            t = &t[1..];
        } else {
            break;
        }
    }
    (analyze, t)
}

fn starts_query(t: &Token) -> bool {
    t.is("SELECT") || t.is("WITH") || t.is("VALUES") || t.is("TABLE")
}

/// Run `check` on every way a server may read `sql`, and demand all of them.
/// Refuses what the lexer is unsure of and a second statement in the string.
fn every_reading(sql: &str, d: Dialect, check: impl Fn(&[Token]) -> bool) -> bool {
    let code = lex(sql, d, Mode::default());
    if !one_statement(&code) || !check(&code) {
        return false;
    }
    if d != Dialect::MySql {
        return true;
    }
    // A version comment the server skips; nothing left means nothing runs.
    let skipped = lex(sql, d, Mode { executable_comments: false, ..Mode::default() });
    // Under NO_BACKSLASH_ESCAPES a SET may end earlier than it seems to.
    let plain = lex(sql, d, Mode { backslash: false, ..Mode::default() });
    // Unterminated, that reading is a syntax error and nothing runs.
    let ends = !plain.iter().any(|t| t.kind == Kind::Unsure);
    (skipped.is_empty() || one_statement(&skipped) && check(&skipped))
        && (!code.first().is_some_and(|t| t.is("SET")) || !ends || one_statement(&plain) && check(&plain))
}

fn one_statement(t: &[Token]) -> bool {
    let after = t.iter().position(|t| t.punct(';')).unwrap_or(t.len());
    !t.iter().any(|t| t.kind == Kind::Unsure) && t[after..].iter().all(|t| t.punct(';'))
}

/// True for statements that never modify data or schema. Used by read-only
/// connections.
pub fn is_read_only(sql: &str, d: Dialect) -> bool {
    every_reading(sql, d, |t| reading(t, d))
}

/// [`is_read_only`] plus the statements that only touch the session:
/// transaction control, `SET` (not global, not switching read-only off),
/// `CHECK` / `ANALYZE TABLE`, `HANDLER` and MySQL's `DO`. For engines that
/// send one statement at a time.
pub fn is_allowed_read_only(sql: &str, d: Dialect) -> bool {
    every_reading(sql, d, |t| reading(t, d) || session_only(t, d))
}

fn without_parentheses(t: &[Token]) -> &[Token] {
    &t[t.iter().take_while(|t| t.punct('(')).count()..]
}

fn reading(t: &[Token], d: Dialect) -> bool {
    let t = without_parentheses(t);
    let Some(first) = t.first().filter(|t| t.kind == Kind::Word) else { return false };
    if calls_writer(t, d) {
        return false;
    }
    match first.text.as_str() {
        // EXPLAIN ANALYZE runs the statement; without it nothing runs.
        "EXPLAIN" | "DESCRIBE" | "DESC" => {
            let (analyze, rest) = explain_options(&t[1..]);
            !analyze || selects(rest, d)
        }
        // MariaDB's ANALYZE <statement> runs it.
        "ANALYZE" if d == Dialect::MySql => selects(explain_options(&t[1..]).1, d),
        // A CTE may belong to a writing statement.
        "WITH" => !writes_into(t, d) && !has_dml(t),
        "SHOW" | "HELP" | "USE" => !writes_into(t, d),
        "SELECT" | "VALUES" | "TABLE" => {
            // `(SELECT …) … (DELETE …)`
            let nested = t.windows(3).any(|w| w[0].punct('(') && is_dml(&w[1]) && !w[2].punct('('));
            !writes_into(t, d) && !nested
        }
        _ => false,
    }
}

/// A reading statement that starts like a query.
fn selects(t: &[Token], d: Dialect) -> bool {
    without_parentheses(t).first().is_some_and(starts_query) && reading(t, d)
}

fn is_dml(t: &Token) -> bool {
    ["INSERT", "UPDATE", "DELETE", "REPLACE", "MERGE"].iter().any(|w| t.is(w))
}

/// A writing verb anywhere, other than as a function or qualified name.
fn has_dml(t: &[Token]) -> bool {
    t.iter().enumerate().any(|(i, x)| {
        let function = (x.is("INSERT") || x.is("REPLACE")) && t.get(i + 1).is_some_and(|n| n.punct('('));
        let qualified = i > 0 && t[i - 1].punct('.');
        is_dml(x) && !function && !qualified
    })
}

/// `INTO` creates a table or writes a file; MySQL also fills variables.
fn writes_into(t: &[Token], d: Dialect) -> bool {
    t.iter()
        .enumerate()
        .any(|(i, x)| x.is("INTO") && (d != Dialect::MySql || t.get(i + 1).is_some_and(|n| n.is("OUTFILE") || n.is("DUMPFILE"))))
}

/// Functions that write although they are called from a query.
fn calls_writer(t: &[Token], d: Dialect) -> bool {
    let writers: &[&str] = match d {
        Dialect::Postgres => {
            &["SET_CONFIG", "DBLINK", "DBLINK_EXEC", "DBLINK_OPEN", "DBLINK_SEND_QUERY", "LO_EXPORT", "PG_TERMINATE_BACKEND"]
        }
        Dialect::MySql => &["NEXTVAL", "SETVAL"],
        _ => &[],
    };
    let named = |x: &Token| matches!(x.kind, Kind::Word | Kind::Name) && writers.contains(&x.text.as_str());
    t.windows(2).any(|w| named(&w[0]) && w[1].punct('('))
        // U&"…" can spell any of them.
        || d == Dialect::Postgres && unicode_name(t)
        // MariaDB and SQL Server move a sequence with NEXT VALUE FOR.
        || t.windows(3).any(|w| w[0].is("NEXT") && w[1].is("VALUE") && w[2].is("FOR"))
}

/// PostgreSQL's `U&"…"` identifier.
fn unicode_name(t: &[Token]) -> bool {
    t.windows(3).any(|w| w[0].is("U") && w[1].punct('&') && w[2].kind == Kind::Name)
}

fn session_only(t: &[Token], d: Dialect) -> bool {
    let at = |i: usize| t.get(i).filter(|t| t.kind == Kind::Word).map_or("", |t| t.text.as_str());
    let read_write = t.windows(2).any(|w| w[0].is("READ") && w[1].is("WRITE"));
    let mysql = d == Dialect::MySql;
    match at(0) {
        // Not MariaDB's BEGIN NOT ATOMIC, which is a block of statements.
        "BEGIN" => {
            let option = ["WORK", "TRANSACTION", "ISOLATION", "READ", "DEFERRABLE", "DEFERRED", "IMMEDIATE", "EXCLUSIVE"];
            !read_write && (t.iter().skip(1).all(|x| x.punct(';')) || option.contains(&at(1)) || at(1) == "NOT" && at(2) == "DEFERRABLE")
        }
        "START" => !read_write && at(1) == "TRANSACTION",
        // `COMMIT PREPARED` finishes someone's earlier writes.
        "COMMIT" | "ROLLBACK" | "SAVEPOINT" | "RELEASE" => at(1) != "PREPARED",
        "SET" => !read_write && harmless_set(t, d),
        "CHECK" => mysql && at(1) == "TABLE",
        "CHECKSUM" => mysql,
        "ANALYZE" => mysql && matches!(at(1), "TABLE" | "LOCAL" | "NO_WRITE_TO_BINLOG"),
        "HANDLER" => mysql,
        "DO" => mysql && !t.iter().any(|x| x.is("INTO")) && !calls_writer(t, d),
        _ => false,
    }
}

/// The settings that switch read-only off.
const READ_ONLY_SETTINGS: [&str; 6] =
    ["TRANSACTION_READ_ONLY", "DEFAULT_TRANSACTION_READ_ONLY", "TX_READ_ONLY", "READ_ONLY", "SUPER_READ_ONLY", "INNODB_READ_ONLY"];

/// A `SET` that stays in the session and leaves read-only on.
fn harmless_set(t: &[Token], d: Dialect) -> bool {
    let banned = |x: &Token| {
        let name = matches!(x.kind, Kind::Word | Kind::Name) || d == Dialect::MySql && x.double;
        let s = x.text.as_str();
        name && (matches!(s, "GLOBAL" | "PASSWORD" | "STATEMENT" | "SET_CONFIG")
            || s.starts_with("@@GLOBAL")
            || s.starts_with("PERSIST")
            || s.starts_with("@@PERSIST")
            || READ_ONLY_SETTINGS.contains(&s.trim_start_matches('@')))
    };
    !t.iter().any(banned)
        && !t.windows(2).any(|w| w[0].is("DEFAULT") && w[1].is("ROLE"))
        && !(d == Dialect::Postgres && unicode_name(t))
        && !calls_writer(t, d)
}

/// Upper-cased keywords and punctuation of an Oracle statement.
pub(crate) fn oracle_words(sql: &str) -> Vec<String> {
    let t = lex(sql, Dialect::Oracle, Mode::default());
    // An unterminated piece could hide anything.
    if t.iter().any(|t| t.kind == Kind::Unsure) {
        return Vec::new();
    }
    t.into_iter().filter(|t| matches!(t.kind, Kind::Word | Kind::Punct)).map(|t| t.text).collect()
}

/// [`is_read_only`] for a whole T-SQL batch, where statements need no `;`
/// between them: no word that changes anything may appear anywhere.
pub fn is_batch_read_only(sql: &str) -> bool {
    const WRITES: [&str; 37] = [
        "INSERT",
        "UPDATE",
        "DELETE",
        "MERGE",
        "TRUNCATE",
        "CREATE",
        "ALTER",
        "DROP",
        "INTO",
        "EXEC",
        "EXECUTE",
        "GRANT",
        "REVOKE",
        "DENY",
        "BACKUP",
        "RESTORE",
        "BULK",
        "DBCC",
        "KILL",
        "SHUTDOWN",
        "RECONFIGURE",
        "ENABLE",
        "DISABLE",
        "WRITETEXT",
        "UPDATETEXT",
        "OPENROWSET",
        "OPENQUERY",
        "OPENDATASOURCE",
        // These would end the transaction the batch is rolled back in.
        "COMMIT",
        "ROLLBACK",
        "SET",
        "SEND",
        "RECEIVE",
        "SETUSER",
        "CHECKPOINT",
        "ADD",
        "SP_EXECUTESQL",
    ];
    let t = lex(sql, Dialect::SqlServer, Mode::default());
    let t = without_parentheses(&t);
    let first = ["SELECT", "WITH", "USE", "VALUES"].iter().any(|w| t.first().is_some_and(|t| t.is(w)));
    first
        && !calls_writer(t, Dialect::SqlServer)
        && !t.iter().any(|t| t.kind == Kind::Unsure || t.kind == Kind::Word && WRITES.contains(&t.text.as_str()))
}

/// Whether asking the server for the plan of `sql` cannot run anything: one
/// query or data change, with no `ANALYZE` or other words ahead of it.
pub fn is_plan_only(sql: &str, d: Dialect) -> bool {
    let check = |t: &[Token]| {
        let inner = without_parentheses(t);
        let Some(first) = inner.first() else { return false };
        // `(analyze) delete …` would read as options of EXPLAIN.
        starts_query(first) || inner.len() == t.len() && is_dml(first)
    };
    match d {
        // SHOWPLAN never executes, however many statements the batch has.
        Dialect::SqlServer => check(&lex(sql, d, Mode::default())),
        _ => every_reading(sql, d, check),
    }
}

/// The only statement of `script`, without its semicolon, when it is a query
/// that may be run again to measure it.
pub fn single_query(script: &str, d: Dialect) -> Option<String> {
    let list = d.split_statements(script);
    let [one] = list.as_slice() else { return None };
    let t = lex(&one.sql, d, Mode::default());
    let starts = without_parentheses(&t).first().is_some_and(|t| t.is("SELECT") || t.is("WITH"));
    let reads = match d {
        Dialect::SqlServer => is_batch_read_only(&one.sql),
        _ => is_read_only(&one.sql, d),
    };
    (starts && reads && !t.iter().any(|t| t.is("INTO"))).then(|| one.sql.trim().trim_end_matches(';').to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use Dialect::{MySql, Postgres};

    #[test]
    fn kinds() {
        assert_eq!(classify("select 1").0, StatementKind::Query);
        assert_eq!(classify("  -- c\n SHOW TABLES").0, StatementKind::Query);
        assert_eq!(classify("/* x */ insert into t values (1)").0, StatementKind::Dml);
        assert_eq!(classify("create table t (a int)").0, StatementKind::Ddl);
        assert_eq!(classify("START TRANSACTION").0, StatementKind::Transaction);
        assert_eq!(classify("set @a = 1").0, StatementKind::Other);
    }

    #[test]
    fn dangers() {
        assert!(classify("drop table t").1.is_some());
        assert!(classify("truncate t").1.is_some());
        assert!(classify("delete from t").1.is_some());
        assert!(classify("delete from t where id = 1").1.is_none());
        assert!(classify("update t set a = 'where'").1.is_some());
        assert!(classify("update t set a = 1 where id = 2").1.is_none());
        assert!(classify("alter table t drop column c").1.is_some());
        assert!(classify("alter table t add column c int").1.is_none());
        assert!(classify("select * from t").1.is_none());
    }

    #[test]
    fn read_only() {
        assert!(is_read_only("select 1", MySql));
        assert!(!is_read_only("update t set a=1", MySql));
        assert!(!is_read_only("select * from t into outfile '/tmp/x'", MySql));
        assert!(!is_read_only("explain analyze delete from t", MySql));
        assert!(!is_read_only("with a as (select 1) delete from t", MySql));
        assert!(is_read_only("explain analyze select 1", MySql));
    }

    #[test]
    fn read_only_batches() {
        assert!(is_batch_read_only("select a, 'delete' from t -- drop it"));
        assert!(is_batch_read_only("select [delete], 'it''s; drop' from #tmp /* /* x */ drop */"));
        for q in [
            "select 1; delete from t",
            "select 1 delete from t",
            "select * into x from t",
            "select 1\nexec p",
            "select * from #t delete from t",
            "select 'a\\' delete from t --'",
            "select 1 /* /* */ */ drop table t",
            "update t set a = 1",
        ] {
            assert!(!is_batch_read_only(q), "{q}");
        }
    }

    #[test]
    fn read_only_session_statements() {
        for q in [
            "SET SESSION sql_mode = ''",
            "set @x = 1",
            "set names utf8mb4",
            "START TRANSACTION",
            "rollback",
            "CHECK TABLE t",
            "analyze table t",
            "HANDLER t OPEN",
            "DO SLEEP(0)",
        ] {
            assert!(is_allowed_read_only(q, MySql), "{q}");
        }
        for q in [
            "SET GLOBAL max_connections = 1",
            "set @@global.read_only = 0",
            "SET SESSION TRANSACTION READ WRITE",
            "set transaction_read_only = 0",
            "SET PASSWORD = 'x'",
            "START TRANSACTION READ WRITE",
            "start replica",
            "ANALYZE DELETE FROM t",
            "OPTIMIZE TABLE t",
            "FLUSH TABLES",
            "CALL p()",
            "insert into t values (1)",
        ] {
            assert!(!is_allowed_read_only(q, MySql), "{q}");
        }
        assert!(!is_allowed_read_only("DO $$ begin end $$", Postgres));
    }

    #[test]
    fn bypasses_are_refused() {
        for q in [
            "select * into stolen from t",
            "with a as (select 1 # 1), d as (delete from t returning 1) select count(*) from d",
            r"with x as (select 'a\'), d as (delete from t returning 1) select count(*), 'b\' from d",
            "select 1 --\r; delete from t",
            "with d as (delete from t returning 1)select 1",
            "(with d as (delete from t returning 1) select * from d)",
            "select set_config('default_transaction_read_only', 'off', false)",
            "select \"set_config\"('a', 'b', false)",
            "select U&\"set\\005Fconfig\"('a', 'b', false)",
            "select dblink_exec('dbname=x', 'delete from t')",
            "explain (analyze) delete from t",
            "explain (\"analyze\") delete from t",
            "explain analyse delete from t",
            "explain analyze create table x as select 1",
            "explain analyze execute p",
            "commit prepared 'x'",
            "set default_transaction_read_only = off",
            "set \"transaction_read_only\" to off",
            "set session characteristics as transaction read write",
            "reset default_transaction_read_only",
            "select $$a$$; delete from t",
            "select E'a'\n'\\''; delete from t --'",
            "select 'unterminated",
            "copy t to program 'x'",
        ] {
            assert!(!is_allowed_read_only(q, Postgres), "{q}");
        }
        for q in [
            "SELECT 1; SET SESSION TRANSACTION READ WRITE; DELETE FROM t WHERE a=1",
            "BEGIN NOT ATOMIC SET SESSION transaction_read_only=0; DELETE FROM t; END",
            "SET SESSION TRANSACTION /*!READ WRITE*/",
            "SET SESSION TRANSACTION /*M!100100 READ WRITE*/",
            "set session `transaction_read_only` = 0",
            "set @@session.`tx_read_only` = 0",
            "set \"transaction_read_only\" = 0",
            "set statement max_statement_time=1 for delete from t",
            r"set @a = 'x\', transaction_read_only = 0 -- '",
            "/*!99999 ' */ delete from t -- '",
            "/*!99999 select */ delete from t",
            "select 1 /*! ; delete from t */",
            "select * from t into /*!OUTFILE*/ 'x'",
            "select nextval(s)",
            "select next value for s",
            "analyze delete from t",
            "analyze format=json update t set a = 1",
            "explain for connection 1; delete from t",
        ] {
            assert!(!is_allowed_read_only(q, MySql), "{q}");
        }
        for q in [
            "select 1delete from t where a=1",
            "select 1 --\r delete from t where a=2",
            "select 1.e5delete from t",
            "select 1edelete from t",
            "select 1.e+delete from t",
            "select .5delete from t",
            "select $1delete from t",
            "select £delete from t",
            "select 1\u{3000}delete from t",
            "select 1 commit delete from t",
            "select 1 rollback",
            "select 1 set implicit_transactions on",
            "select 1; sp_executesql N'delete from t'",
            "select next value for s",
        ] {
            assert!(!is_batch_read_only(q), "{q}");
        }
    }

    #[test]
    fn ordinary_queries_are_allowed() {
        for q in [
            "with a as (select 1) select * from a",
            "with recursive r(n) as (select 1 union all select n + 1 from r where n < 3) select sum(n) over (order by n) from r",
            "select 'a;b', \"c;d\" -- x;y\nfrom t;",
            "(select 1) union (select 2)",
            "select replace(a, 'x', 'y'), count(*) from t group by 1",
            "with a as (select insert('abc', 1, 1, 'x') as v) select replace(v, 'x', 'y') from a",
            "select \"delete\", `update` from t",
            "show create table t",
            "show full processlist",
            "describe t",
            "explain format=json select * from t",
            "explain delete from t",
            "analyze format=json select * from t",
            "SELECT /*!40100 STRAIGHT_JOIN */ /*! SQL_NO_CACHE */ 1",
            "/*!40101 SET NAMES utf8 */",
            "select /*+ MAX_EXECUTION_TIME(10) */ 1",
            "select a into @x from t",
            "select 'it\\'s', 1e5, 0x1F, 1.5e-3",
            "set @x := (select max(a) from t)",
        ] {
            assert!(is_allowed_read_only(q, MySql), "{q}");
        }
        for q in [
            "select 'a\\', 'b'",
            "select $tag$ ; delete $tag$, E'it\\'s', 1 # 2",
            "select * from t where a = $1",
            "explain (analyze, buffers, format json) select * from t",
            "explain analyze with a as (select 1) select * from a",
            "explain update t set a = 1",
            "table t",
            "values (1), (2)",
            "show search_path",
            "set search_path to public",
            "begin",
            "begin isolation level repeatable read",
            "rollback to savepoint a",
        ] {
            assert!(is_allowed_read_only(q, Postgres), "{q}");
        }
        for q in [
            "with a as (select 1 as n) select n, row_number() over (order by n) from a",
            "select [set], \"commit\" from #t -- delete\r\n where a = 'rollback; drop'",
            "(select 1) union (select 2)",
            "use master; select * from sys.tables",
        ] {
            assert!(is_batch_read_only(q), "{q}");
        }
    }

    #[test]
    fn plans_and_profiles_run_nothing() {
        for q in ["select 1", "update t set a = 1", "with d as (delete from t returning *) select * from d", "((select 1))"] {
            assert!(is_plan_only(q, Postgres), "{q}");
        }
        for q in ["analyze delete from t", "(analyze) delete from t", "select 'a\\'; delete from t; --'", "drop table t"] {
            assert!(!is_plan_only(q, Postgres), "{q}");
        }
        assert_eq!(single_query("-- c\nselect 1;", Postgres).as_deref().map(|s| s.ends_with("select 1")), Some(true));
        for q in [
            "with d as (delete from t returning *) select * from d",
            "select 'a\\'; delete from t; --'",
            "select 1; select 2",
            "select 1 into x",
            "select set_config('a', 'b', false)",
            "update t set a = 1",
        ] {
            assert!(single_query(q, Postgres).is_none(), "{q}");
        }
    }

    #[test]
    fn executable_comments_are_classified_as_code() {
        for q in ["/*!40000 DROP DATABASE d */", "/*M!100100 TRUNCATE t */", "/*! DELETE FROM t */"] {
            assert!(classify(q).1.is_some(), "{q}");
        }
        assert_eq!(classify("/*!40000 ALTER TABLE t DISABLE KEYS */").0, StatementKind::Ddl);
    }

    #[test]
    fn dangers_follow_the_dialect() {
        assert!(classify_for("explain analyze delete from t", Postgres).1.is_some());
        assert!(classify_for("explain (analyze) truncate t", Postgres).1.is_some());
        assert!(classify_for("explain delete from t", Postgres).1.is_none());
        assert!(classify_for("with d as (delete from t returning *) select * from d", Postgres).1.is_some());
        assert!(classify_for("with d as (delete from t where a = 1 returning *) select * from d", Postgres).1.is_none());
        assert!(classify_for(r"update t set a = 'x\' where id = 1", Postgres).1.is_none());
        assert!(classify_for("select * from t for update", MySql).1.is_none());
        assert!(classify_for("with a as (select 1) select * from a for update", MySql).1.is_none());
    }
}
