//! Lightweight statement classification used to decide how to execute a
//! statement and whether to ask the user for confirmation first.

use super::text::words;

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

/// Classify a single statement and flag dangerous ones.
pub fn classify(sql: &str) -> (StatementKind, Option<Danger>) {
    let kws = leading_keywords(sql, 3);
    let first = kws.first().map(String::as_str).unwrap_or("");
    let kind = match first {
        "SELECT" | "SHOW" | "DESCRIBE" | "DESC" | "EXPLAIN" | "WITH" | "VALUES" | "TABLE" | "CALL" | "ANALYZE" | "CHECK" | "CHECKSUM"
        | "OPTIMIZE" | "REPAIR" | "HELP" => StatementKind::Query,
        "INSERT" | "UPDATE" | "DELETE" | "REPLACE" | "LOAD" => StatementKind::Dml,
        "CREATE" | "ALTER" | "DROP" | "TRUNCATE" | "RENAME" => StatementKind::Ddl,
        "BEGIN" | "START" | "COMMIT" | "ROLLBACK" | "SAVEPOINT" | "RELEASE" | "XA" => StatementKind::Transaction,
        _ => StatementKind::Other,
    };

    let upper = strip_leading_comments(sql).to_ascii_uppercase();
    let danger = match first {
        "DROP" => Some(format!("DROP {} permanently removes the object and its data", kws.get(1).cloned().unwrap_or_default())),
        "TRUNCATE" => Some("TRUNCATE removes every row of the table".to_string()),
        "DELETE" if !has_top_level_keyword(&upper, "WHERE") => Some("DELETE without a WHERE clause removes every row".to_string()),
        "UPDATE" if !has_top_level_keyword(&upper, "WHERE") => Some("UPDATE without a WHERE clause changes every row".to_string()),
        "ALTER" if has_top_level_keyword(&upper, "DROP") => Some("ALTER ... DROP removes columns, indexes or partitions".to_string()),
        _ => None,
    }
    .map(|reason| Danger { reason });

    (kind, danger)
}

/// Whether `kw` appears as a whole word outside quotes and comments.
fn has_top_level_keyword(upper_sql: &str, kw: &str) -> bool {
    let b = upper_sql.as_bytes();
    let k = kw.as_bytes();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            q @ (b'\'' | b'"' | b'`') => {
                i += 1;
                while i < b.len() {
                    if b[i] == b'\\' && q != b'`' {
                        i += 2;
                        continue;
                    }
                    if b[i] == q {
                        break;
                    }
                    i += 1;
                }
                i += 1;
            }
            _ => {
                if b[i..].starts_with(k) {
                    let before_ok = i == 0 || !is_word(b[i - 1]);
                    let after_ok = b.get(i + k.len()).map(|c| !is_word(*c)).unwrap_or(true);
                    if before_ok && after_ok {
                        return true;
                    }
                }
                i += 1;
            }
        }
    }
    false
}

fn is_word(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

/// True for statements that never modify data or schema. Used by read-only
/// connections.
pub fn is_read_only(sql: &str) -> bool {
    let w = words(sql);
    let has = |x: &str| w.iter().any(|y| y == x);
    let writes = || ["INSERT", "UPDATE", "DELETE", "REPLACE", "MERGE"].iter().any(|k| has(k));
    let outfile = w.windows(2).any(|x| x[0] == "INTO" && (x[1] == "OUTFILE" || x[1] == "DUMPFILE"));
    match w.first().map(String::as_str) {
        // EXPLAIN ANALYZE runs the statement.
        Some("EXPLAIN" | "DESCRIBE" | "DESC") => !has("ANALYZE") || has("SELECT") && !writes(),
        // A CTE may belong to a writing statement.
        Some("WITH") => !writes() && !outfile,
        Some("SELECT" | "SHOW" | "VALUES" | "TABLE" | "HELP" | "USE") => !outfile,
        _ => false,
    }
}

/// [`is_read_only`] plus the statements that only touch the session:
/// transaction control, `SET` (not global, not switching read-only off),
/// `CHECK` / `ANALYZE TABLE`, `HANDLER` and MySQL's `DO`. For engines that
/// send one statement at a time.
pub fn is_allowed_read_only(sql: &str, mysql: bool) -> bool {
    if is_read_only(sql) {
        return true;
    }
    let w = words(sql);
    let at = |i: usize| w.get(i).map(String::as_str).unwrap_or("");
    let read_write = w.windows(2).any(|x| x[0] == "READ" && x[1] == "WRITE");
    match at(0) {
        "BEGIN" | "START" => !read_write && (at(0) == "BEGIN" || at(1) == "TRANSACTION"),
        "COMMIT" | "ROLLBACK" | "SAVEPOINT" | "RELEASE" => true,
        "SET" => {
            !read_write
                && !w.iter().any(|x| {
                    x == "GLOBAL" || x.starts_with("@@GLOBAL") || x.starts_with("PERSIST") || x.ends_with("READ_ONLY") || x == "PASSWORD"
                })
                && !w.windows(2).any(|x| x[0] == "DEFAULT" && x[1] == "ROLE")
        }
        "CHECK" => at(1) == "TABLE",
        "CHECKSUM" => true,
        // MariaDB's ANALYZE <statement> runs it.
        "ANALYZE" => matches!(at(1), "TABLE" | "LOCAL" | "NO_WRITE_TO_BINLOG") || at(1) == "SELECT",
        "HANDLER" => mysql,
        "DO" => mysql && !w.windows(2).any(|x| x[0] == "INTO"),
        _ => false,
    }
}

/// Upper-case words of T-SQL outside strings, quoted names and comments.
/// Unlike MySQL, `#` starts a temporary table name, a backslash is an
/// ordinary character and block comments nest.
fn tsql_words(sql: &str) -> Vec<String> {
    let c: Vec<char> = sql.chars().collect();
    let two = |i: usize, a: char, b: char| c.get(i) == Some(&a) && c.get(i + 1) == Some(&b);
    let mut out = Vec::new();
    let mut i = 0;
    while i < c.len() {
        if two(i, '-', '-') {
            while i < c.len() && c[i] != '\n' {
                i += 1;
            }
        } else if two(i, '/', '*') {
            let mut depth = 0;
            loop {
                if two(i, '/', '*') {
                    depth += 1;
                    i += 2;
                } else if two(i, '*', '/') {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
                if depth == 0 || i >= c.len() {
                    break;
                }
            }
        } else if let Some(end) = [('\'', '\''), ('"', '"'), ('[', ']')].iter().find(|q| q.0 == c[i]).map(|q| q.1) {
            // A doubled closing quote just opens the next piece.
            i += 1;
            while i < c.len() && c[i] != end {
                i += 1;
            }
            i += 1;
        } else if c[i].is_alphanumeric() || "_#@$".contains(c[i]) {
            let start = i;
            while i < c.len() && (c[i].is_alphanumeric() || "_#@$".contains(c[i])) {
                i += 1;
            }
            out.push(c[start..i].iter().collect::<String>().to_uppercase());
        } else {
            i += 1;
        }
    }
    out
}

/// [`is_read_only`] for a whole T-SQL batch, where statements need no `;`
/// between them: no word that changes anything may appear anywhere.
pub fn is_batch_read_only(sql: &str) -> bool {
    const WRITES: [&str; 28] = [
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
    ];
    let w = tsql_words(sql);
    matches!(w.first().map(String::as_str), Some("SELECT" | "WITH" | "USE" | "VALUES")) && !w.iter().any(|w| WRITES.contains(&w.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert!(is_read_only("select 1"));
        assert!(!is_read_only("update t set a=1"));
        assert!(!is_read_only("select * from t into outfile '/tmp/x'"));
        assert!(!is_read_only("explain analyze delete from t"));
        assert!(!is_read_only("with a as (select 1) delete from t"));
        assert!(is_read_only("explain analyze select 1"));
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
            assert!(is_allowed_read_only(q, true), "{q}");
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
            assert!(!is_allowed_read_only(q, true), "{q}");
        }
        assert!(!is_allowed_read_only("DO $$ begin end $$", false));
    }
}
