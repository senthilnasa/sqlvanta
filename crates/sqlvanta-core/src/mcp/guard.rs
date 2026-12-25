//! What a statement from an AI app may contain. This is the first check, on
//! this computer; reads are also run in a read-only transaction on the server.
//! It refuses when in doubt: a rejected harmless statement costs little.

use crate::engine::Dialect;
use crate::{Error, Result};

/// A word, a quoted name, `(` or `;`, outside comments and strings.
#[derive(Debug, PartialEq)]
enum Token {
    Word(String),
    /// A quoted identifier: never a keyword, but it can name a function.
    Name(String),
    Open,
    Semicolon,
    Other,
}

/// How a server might read the text. Where settings change it, every reading
/// has to pass.
#[derive(Clone, Copy)]
struct Reading {
    dialect: Dialect,
    /// A backslash escapes the next character in a string.
    backslash: bool,
    /// A carriage return alone ends a `--` comment.
    cr_ends_comment: bool,
}

fn refused(why: impl std::fmt::Display) -> Error {
    Error::invalid(format!("Refused: {why}"))
}

fn lex(sql: &str, r: Reading) -> Result<Vec<Token>> {
    let c: Vec<char> = sql.chars().collect();
    let at = |i: usize| c.get(i).copied().unwrap_or('\0');
    let word = |x: char| x.is_alphanumeric() || matches!(x, '_' | '@' | '$' | '#') && !(x == '#' && r.dialect == Dialect::MySql);
    let mysql = r.dialect == Dialect::MySql;
    let unfinished = || refused("a string, name or comment is not closed");
    let mut out = Vec::new();
    let mut i = 0;
    while i < c.len() {
        let (x, y) = (c[i], at(i + 1));
        let dashes = x == '-' && y == '-' && (!mysql || at(i + 2).is_whitespace() || at(i + 2).is_control());
        if dashes || mysql && x == '#' {
            while i < c.len() && c[i] != '\n' && !(r.cr_ends_comment && c[i] == '\r') {
                i += 1;
            }
        } else if x == '/' && y == '*' {
            if mysql && (at(i + 2) == '!' || at(i + 2) == 'M' && at(i + 3) == '!') {
                return Err(refused("comments that the server executes (/*! … */) are not allowed"));
            }
            let nests = matches!(r.dialect, Dialect::Postgres | Dialect::SqlServer);
            let mut depth = 1;
            i += 2;
            while depth > 0 {
                if i >= c.len() {
                    return Err(unfinished());
                }
                if c[i] == '*' && at(i + 1) == '/' {
                    depth -= 1;
                    i += 2;
                } else if nests && c[i] == '/' && at(i + 1) == '*' {
                    depth += 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
        } else if x == '$' && r.dialect == Dialect::Postgres && dollar_tag(&c[i..]).is_some() {
            let tag = dollar_tag(&c[i..]).unwrap_or_default();
            let n = tag.chars().count();
            let rest: String = c[i + n..].iter().collect();
            let end = rest.find(&tag).ok_or_else(unfinished)?;
            i += n + rest[..end].chars().count() + n;
            out.push(Token::Other);
        } else if r.dialect == Dialect::Oracle && matches!(x, 'q' | 'Q') && y == '\'' {
            let close = match at(i + 2) {
                '[' => ']',
                '{' => '}',
                '<' => '>',
                '(' => ')',
                other => other,
            };
            i += 3;
            while i < c.len() && !(c[i] == close && at(i + 1) == '\'') {
                i += 1;
            }
            if i >= c.len() {
                return Err(unfinished());
            }
            i += 2;
            out.push(Token::Other);
        } else if matches!(x, '\'' | '"' | '`') || x == '[' && matches!(r.dialect, Dialect::SqlServer | Dialect::Sqlite) {
            let close = if x == '[' { ']' } else { x };
            // PostgreSQL's E'…' always takes backslashes.
            let escaped = r.dialect == Dialect::Postgres && i > 0 && matches!(c[i - 1], 'e' | 'E') && (i < 2 || !word(c[i - 2]));
            // U&"…" can spell any name, a forbidden function's too.
            if r.dialect == Dialect::Postgres && x == '"' && i >= 2 && c[i - 1] == '&' && matches!(c[i - 2], 'u' | 'U') {
                return Err(refused("names written as U&\"…\" are not allowed"));
            }
            let backslash = x == '\'' && (r.backslash || escaped) || x == '"' && r.backslash;
            let mut text = String::new();
            i += 1;
            loop {
                if i >= c.len() {
                    return Err(unfinished());
                }
                if backslash && c[i] == '\\' {
                    i += 2;
                    continue;
                }
                if c[i] == close {
                    if at(i + 1) == close {
                        text.push(close);
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                text.push(c[i]);
                i += 1;
            }
            out.push(if x == '\'' { Token::Other } else { Token::Name(text.to_uppercase()) });
        } else if word(x) {
            let start = i;
            while i < c.len() && word(c[i]) {
                i += 1;
            }
            out.push(Token::Word(c[start..i].iter().collect::<String>().to_uppercase()));
        } else {
            match x {
                '(' => out.push(Token::Open),
                ';' => out.push(Token::Semicolon),
                '\0' => return Err(refused("the statement holds a null character")),
                x if x.is_whitespace() || x.is_control() => {}
                _ => out.push(Token::Other),
            }
            i += 1;
        }
    }
    Ok(out)
}

/// `$$` or `$tag$` at the start of `c`.
fn dollar_tag(c: &[char]) -> Option<String> {
    let end = 1 + c.iter().skip(1).position(|&x| x == '$')?;
    let tag = &c[1..end];
    let valid = tag.iter().all(|x| x.is_alphanumeric() || *x == '_') && !tag.first().is_some_and(|x| x.is_ascii_digit());
    valid.then(|| c[..=end].iter().collect())
}

fn readings(dialect: Dialect) -> Vec<Reading> {
    let mut out = Vec::new();
    for backslash in [false, true] {
        for cr_ends_comment in [false, true] {
            // MySQL has the NO_BACKSLASH_ESCAPES mode; others may be told to take them.
            out.push(Reading { dialect, backslash, cr_ends_comment });
        }
    }
    if dialect != Dialect::MySql {
        out.retain(|r| !r.backslash);
    }
    out
}

/// Functions that reach files, other servers, other sessions or settings, or
/// change something a rollback does not undo.
fn forbidden_function(name: &str) -> bool {
    const NAMES: [&str; 33] = [
        "LOAD_FILE",
        "SYS_EXEC",
        "SYS_EVAL",
        "GET_LOCK",
        "RELEASE_LOCK",
        "RELEASE_ALL_LOCKS",
        "NEXTVAL",
        "SETVAL",
        "SET_CONFIG",
        "PG_TERMINATE_BACKEND",
        "PG_CANCEL_BACKEND",
        "PG_RELOAD_CONF",
        "PG_ROTATE_LOGFILE",
        "PG_SWITCH_WAL",
        "PG_PROMOTE",
        "PG_NOTIFY",
        "PG_READ_FILE",
        "PG_READ_BINARY_FILE",
        "PG_STAT_FILE",
        "LO_IMPORT",
        "LO_EXPORT",
        "QUERY_TO_XML",
        "QUERY_TO_XMLSCHEMA",
        "QUERY_TO_XML_AND_XMLSCHEMA",
        "CURSOR_TO_XML",
        "LOAD_EXTENSION",
        "READFILE",
        "WRITEFILE",
        "FTS3_TOKENIZER",
        "HTTPURITYPE",
        "PG_BACKUP_START",
        "PG_START_BACKUP",
        "PG_EXPORT_SNAPSHOT",
    ];
    const PREFIXES: [&str; 8] =
        ["DBLINK", "PG_LS_", "PG_FILE_", "PG_CREATE_", "PG_DROP_", "PG_ADVISORY_", "PG_TRY_ADVISORY_", "PG_LOGICAL_"];
    NAMES.contains(&name) || PREFIXES.iter().any(|p| name.starts_with(p))
}

/// Words that run programs, reach files or other servers, in any statement.
fn forbidden_anywhere(word: &str, dialect: Dialect) -> bool {
    const ALWAYS: [&str; 10] =
        ["OUTFILE", "DUMPFILE", "COPY", "ATTACH", "DETACH", "OPENROWSET", "OPENQUERY", "OPENDATASOURCE", "SONAME", "SP_EXECUTESQL"];
    ALWAYS.contains(&word)
        || dialect == Dialect::SqlServer && (word.starts_with("XP_") || word.starts_with("SP_OA") || word == "SP_CONFIGURE")
        || dialect == Dialect::Oracle && (word.starts_with("DBMS_") || word.starts_with("UTL_"))
}

/// The words of a word token that have to be checked: SQL Server reads
/// `1DELETE` as a number and a keyword.
fn keywords(word: &str, dialect: Dialect) -> impl Iterator<Item = &str> {
    let glued = dialect == Dialect::SqlServer && word.starts_with(|c: char| c.is_ascii_digit() || c == '$');
    word.char_indices().filter(move |(i, _)| *i == 0 || glued).map(move |(i, _)| &word[i..])
}

/// The checks every statement passes, read or write: one statement, nothing
/// that reaches outside the database.
fn common(tokens: &[Token], dialect: Dialect) -> Result<&str> {
    let end = tokens.iter().position(|t| *t == Token::Semicolon).unwrap_or(tokens.len());
    if tokens[end..].iter().any(|t| *t != Token::Semicolon) {
        return Err(refused("send one statement at a time"));
    }
    for (i, t) in tokens.iter().enumerate() {
        let (name, is_word) = match t {
            Token::Word(w) => (w.as_str(), true),
            Token::Name(w) => (w.as_str(), false),
            _ => continue,
        };
        if is_word {
            if let Some(w) = keywords(name, dialect).find(|w| forbidden_anywhere(w, dialect)) {
                return Err(refused(format!("{w} is not available to AI apps")));
            }
        }
        // `dbms_x.f(…)` and `[xp_cmdshell]` count however they are written.
        if !is_word && forbidden_anywhere(name, dialect) {
            return Err(refused(format!("{name} is not available to AI apps")));
        }
        if tokens.get(i + 1) == Some(&Token::Open) && forbidden_function(name) {
            return Err(refused(format!("the function {name} is not available to AI apps")));
        }
    }
    let first = tokens.iter().find(|t| !matches!(t, Token::Open));
    match first {
        Some(Token::Word(w)) => Ok(w),
        _ => Err(refused("there is no statement")),
    }
}

/// Words that change something wherever they appear in a query.
const CHANGES: [&str; 9] = ["INSERT", "UPDATE", "DELETE", "MERGE", "INTO", "COMMIT", "ROLLBACK", "BEGIN", "TRUNCATE"];

/// T-SQL needs no `;` between statements, so the list is longer there.
const TSQL_CHANGES: [&str; 26] = [
    "CREATE",
    "ALTER",
    "DROP",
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
    "SET",
    "SAVE",
    "DECLARE",
    "USE",
    "GO",
    "SEND",
    "RECEIVE",
];

fn read_one(tokens: &[Token], dialect: Dialect) -> Result<()> {
    let first = common(tokens, dialect)?;
    let allowed: &[&str] = match dialect {
        Dialect::MySql => &["SELECT", "WITH", "SHOW", "DESCRIBE", "DESC", "EXPLAIN", "VALUES", "TABLE"],
        Dialect::Postgres => &["SELECT", "WITH", "SHOW", "EXPLAIN", "VALUES", "TABLE"],
        Dialect::Sqlite => &["SELECT", "WITH", "EXPLAIN", "VALUES"],
        Dialect::SqlServer | Dialect::Oracle => &["SELECT", "WITH"],
    };
    if !allowed.contains(&first) {
        return Err(refused(format!("a query has to start with {}", allowed.join(", "))));
    }
    let explains = matches!(first, "EXPLAIN" | "DESCRIBE" | "DESC");
    let mut previous = "";
    for t in tokens {
        let Token::Word(word) = t else { continue };
        for w in keywords(word, dialect) {
            let changes = CHANGES.contains(&w)
                || dialect == Dialect::SqlServer
                    && (TSQL_CHANGES.contains(&w) || w.starts_with("SP_") || previous == "NEXT" && w == "VALUE")
                || explains && matches!(w, "ANALYZE" | "ANALYSE");
            if changes {
                return Err(refused(format!("{w} is not allowed in a read-only query (quote it if it is a name)")));
            }
        }
        previous = word;
    }
    Ok(())
}

fn write_one(tokens: &[Token], dialect: Dialect) -> Result<()> {
    let first = common(tokens, dialect)?;
    // Session and transaction statements mean nothing here; the others hide
    // SQL in strings or load and save files.
    const FIRST: [&str; 22] = [
        "BEGIN",
        "START",
        "COMMIT",
        "ROLLBACK",
        "SAVEPOINT",
        "RELEASE",
        "SET",
        "USE",
        "DELIMITER",
        "DO",
        "EXEC",
        "EXECUTE",
        "PREPARE",
        "DECLARE",
        "LOAD",
        "PRAGMA",
        "GRANT",
        "REVOKE",
        "DENY",
        "SHUTDOWN",
        "KILL",
        "BULK",
    ];
    if FIRST.contains(&first) {
        return Err(refused(format!("{first} is not available to AI apps")));
    }
    for t in tokens {
        let Token::Word(word) = t else { continue };
        for w in keywords(word, dialect) {
            let out = matches!(w, "SHUTDOWN" | "ASSEMBLY" | "BACKUP" | "RESTORE" | "BULK")
                || dialect == Dialect::SqlServer && matches!(w, "EXEC" | "EXECUTE" | "GRANT" | "REVOKE")
                || dialect == Dialect::Sqlite && matches!(w, "VACUUM" | "PRAGMA");
            if out {
                return Err(refused(format!("{w} is not available to AI apps")));
            }
        }
    }
    Ok(())
}

fn check(sql: &str, dialect: Dialect, one: fn(&[Token], Dialect) -> Result<()>) -> Result<()> {
    for r in readings(dialect) {
        one(&lex(sql, r)?, dialect)?;
    }
    // The engine splits the text itself; it has to agree. SQL Server takes it whole.
    let parts = match dialect {
        Dialect::Postgres => crate::engine::postgres::split_pg(sql).len(),
        _ => dialect.split_statements(sql).into_iter().filter(|s| !s.is_comment_only()).count(),
    };
    if dialect != Dialect::SqlServer && parts != 1 {
        return Err(refused("send one statement at a time"));
    }
    Ok(())
}

/// A statement that only reads.
pub fn check_read(sql: &str, dialect: Dialect) -> Result<()> {
    check(sql, dialect, read_one)
}

/// A statement for a connection that AI apps may write to.
pub fn check_write(sql: &str, dialect: Dialect) -> Result<()> {
    check(sql, dialect, write_one)
}

#[cfg(test)]
mod tests {
    use super::*;
    use Dialect::{MySql, Oracle, Postgres, SqlServer, Sqlite};

    const ALL: [Dialect; 5] = [MySql, Postgres, SqlServer, Sqlite, Oracle];

    #[test]
    fn ordinary_queries_pass() {
        for d in ALL {
            for q in [
                "select 1",
                "SELECT a, 'drop table x; delete' FROM t -- update me",
                "with x as (select 1 a) select * from x;",
                "/* insert */ select count(*) from t where name = 'it''s'",
                "(select 1) union (select 2)",
                "select replace(a, 'x', 'y') from t",
            ] {
                if d == Oracle && q.starts_with('(') {
                    continue;
                }
                check_read(q, d).unwrap_or_else(|e| panic!("{d:?} {q}: {e}"));
            }
        }
        for q in ["show tables", "show create table t", "describe t", "explain select 1", "select `delete` from t"] {
            check_read(q, MySql).unwrap_or_else(|e| panic!("{q}: {e}"));
        }
        check_read("select \"update\" from t", Postgres).unwrap();
        check_read("select [delete] from #tmp", SqlServer).unwrap();
        check_read("select $$; drop table t$$", Postgres).unwrap();
        check_read("select q'[it's; drop]' from dual", Oracle).unwrap();
    }

    #[test]
    fn every_way_to_write_is_refused() {
        for q in [
            "insert into t values (1)",
            "update t set a = 1",
            "delete from t",
            "drop table t",
            "select 1; delete from t",
            "select 1; select 2",
            "with a as (select 1) delete from t",
            "with d as (delete from t returning *) select * from d",
            "set @x = 1",
            "set session transaction read write",
            "begin",
            "commit",
            "select 1; commit; drop table t",
            "select * into outfile '/tmp/x' from t",
            "select * from t into dumpfile '/tmp/x'",
            "copy t to program 'id'",
            "select * into newtable from t",
            "exec xp_cmdshell 'dir'",
            "explain analyze delete from t",
            "explain analyze select 1",
            "explain (analyze, buffers) select 1",
            "pragma writable_schema = 1",
            "attach database '/tmp/x' as x",
            "call p()",
            "do sleep(1)",
            "select load_file('/etc/passwd')",
            "select pg_terminate_backend(1)",
            "select \"pg_terminate_backend\"(1)",
            "select * from dblink('x', 'delete from t') as a(b int)",
            "select set_config('transaction_read_only', 'off', false)",
            "select nextval('s')",
            "select load_extension('x')",
            "select 1 for update",
            "select 'unclosed",
            "select 1 /* unclosed",
            "",
            "-- nothing",
        ] {
            for d in ALL {
                assert!(check_read(q, d).is_err(), "{d:?}: {q}");
            }
        }
    }

    #[test]
    fn tricks_with_comments_and_quoting_are_refused() {
        // A backslash does not escape in standard strings.
        assert!(check_read(r"select 'a\'; drop table t; --'", Postgres).is_err());
        assert!(check_read(r"select 'a\' ; drop table t -- '", MySql).is_err());
        assert!(check_read(r#"select U&"pg_\0074erminate_backend"(1)"#, Postgres).is_err());
        // … but does in E'…'.
        check_read(r"select E'a\'; b'", Postgres).unwrap();
        assert!(check_read("select 1 /*! ; drop table t */", MySql).is_err());
        assert!(check_read("select 1 /*M!100100 , sleep(1) */", MySql).is_err());
        assert!(check_read("select 1 -- x\r; drop table t", Postgres).is_err());
        assert!(check_read("select 1--1; drop table t", MySql).is_err());
        assert!(check_read("select 1 # ; \n; drop table t", MySql).is_err());
        assert!(check_read("select /* /* */ ' */ 1; drop table t --'", Postgres).is_err());
        assert!(check_read("select 1delete from t", SqlServer).is_err());
        assert!(check_read("select 1\u{3000}drop table t", SqlServer).is_err());
        assert!(check_read("select 1 drop table t", SqlServer).is_err());
        assert!(check_read("select next value for s", SqlServer).is_err());
        assert!(check_read("select 1 exec sp_who", SqlServer).is_err());
        assert!(check_read("select 1 exec xp_cmdshell 'dir'", SqlServer).is_err());
        assert!(check_read("select [dbo].[xp_cmdshell]", SqlServer).is_err());
        assert!(check_read("select dbms_xmlgen.getxml('delete from t') from dual", Oracle).is_err());
    }

    #[test]
    fn writes_stay_inside_the_database() {
        for d in ALL {
            for q in ["insert into t values (1)", "update t set a = 1 where id = 2", "delete from t", "create table u (a int)"] {
                check_write(q, d).unwrap_or_else(|e| panic!("{d:?} {q}: {e}"));
            }
            for q in [
                "delete from t; drop table t",
                "attach '/tmp/x' as x",
                "copy t from program 'id'",
                "select * into outfile '/x' from t",
                "set global max_connections = 1",
                "begin",
                "load data local infile '/etc/passwd' into table t",
                "insert into t select load_file('/etc/passwd')",
                "grant all on *.* to x",
                "shutdown",
                "create function f returns int soname 'x.so'",
            ] {
                assert!(check_write(q, d).is_err(), "{d:?}: {q}");
            }
        }
        assert!(check_write("vacuum into '/tmp/x'", Sqlite).is_err());
        assert!(check_write("update t set a = 1 exec xp_cmdshell 'x'", SqlServer).is_err());
        assert!(check_write("EXEC('xp_' + 'cmdshell')", SqlServer).is_err());
    }
}
