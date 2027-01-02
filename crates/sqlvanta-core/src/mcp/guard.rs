//! What a statement from an AI app may contain. This is the first check, on
//! this computer; reads are also run in a read-only transaction on the server.
//! It refuses when in doubt: a rejected harmless statement costs little.

use super::access::Rights;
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

/// Longer texts are refused before they are read.
const LONGEST: usize = 100_000;

fn refused(why: impl std::fmt::Display) -> Error {
    Error::invalid(format!("Refused: {why}"))
}

fn lex(sql: &str, r: Reading) -> Result<Vec<Token>> {
    let c: Vec<char> = sql.chars().collect();
    let at = |i: usize| c.get(i).copied().unwrap_or('\0');
    // `#` and `@` are operators on PostgreSQL.
    let postgres = r.dialect == Dialect::Postgres;
    let word = |x: char| {
        x.is_alphanumeric()
            || postgres && matches!(x, '_' | '$')
            || !postgres && matches!(x, '_' | '@' | '$' | '#') && !(x == '#' && r.dialect == Dialect::MySql)
    };
    let mysql = r.dialect == Dialect::MySql;
    let unfinished = || refused("a string, name or comment is not closed");
    let mut out = Vec::new();
    let mut i = 0;
    while i < c.len() {
        let (x, y) = (c[i], at(i + 1));
        // The servers disagree about other characters: a space for one is part of
        // a name for another, and what follows is then read differently.
        if !x.is_ascii() && (r.dialect == Dialect::SqlServer || !x.is_alphanumeric()) {
            return Err(refused(format!("put names with characters like U+{:04X} in quotes", u32::from(x))));
        }
        let dashes = x == '-' && y == '-' && (!mysql || at(i + 2) <= ' ' || at(i + 2) == '\x7f');
        if dashes || mysql && x == '#' {
            while i < c.len() && c[i] != '\n' && !(r.cr_ends_comment && c[i] == '\r') {
                if matches!(c[i], '\u{85}' | '\u{2028}' | '\u{2029}') {
                    return Err(refused("a comment holds an unusual line break"));
                }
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
            let tag: Vec<char> = tag.chars().collect();
            let n = tag.len();
            let end = c[i + n..].windows(n).position(|w| w == tag).ok_or_else(unfinished)?;
            i += n + end + n;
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
            // There `$` belongs to a name, but after a number it opens a string.
            let number = postgres && (x.is_ascii_digit() || x == '$');
            i += 1;
            while i < c.len() && word(c[i]) && !(number && c[i] == '$') {
                i += 1;
            }
            let mut text = c[start..i].iter().collect::<String>().to_uppercase();
            // `1.eEXEC` is the number `1.e` and a keyword on SQL Server; the digit
            // marks it as such, see `keywords`.
            if r.dialect == Dialect::SqlServer
                && text.starts_with('E')
                && start >= 2
                && c[start - 1] == '.'
                && c[start - 2].is_ascii_digit()
            {
                text.insert(0, '1');
            }
            out.push(Token::Word(text));
        } else {
            match x {
                '(' => out.push(Token::Open),
                ';' => out.push(Token::Semicolon),
                '\0' => return Err(refused("the statement holds a null character")),
                x if x <= ' ' || x == '\x7f' => {}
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
    const NAMES: [&str; 40] = [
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
        "BFILENAME",
        "DM_OS_ENUMERATE_FILESYSTEM",
        "DM_OS_FILE_EXISTS",
        "FN_TRACE_GETTABLE",
        "FN_XE_FILE_TARGET_READ_FILE",
        "FN_GET_AUDIT_FILE",
        "FN_DUMP_DBLOG",
    ];
    const PREFIXES: [&str; 18] = [
        "DBLINK",
        "PG_LS_",
        "PG_FILE_",
        "PG_CREATE_",
        "PG_DROP_",
        "PG_ADVISORY_",
        "PG_TRY_ADVISORY_",
        "PG_LOGICAL_",
        "PG_STAT_RESET",
        "PG_STAT_STATEMENTS_RESET",
        "PG_LOG_",
        "PG_WAL_",
        "PG_REPLICATION_",
        "PG_SYNC_",
        "BRIN_SUMMARIZE",
        "BRIN_DESUMMARIZE",
        "GIN_CLEAN_",
        "HEAP_FORCE_",
    ];
    NAMES.contains(&name) || PREFIXES.iter().any(|p| name.starts_with(p))
}

/// A forbidden function that seems to be called anywhere in the text, in strings
/// and comments too: this holds even where the reading above is mistaken.
fn mentions_forbidden(sql: &str) -> Option<String> {
    let name = |x: char| x.is_ascii_alphanumeric() || x == '_';
    let mut rest = sql;
    while let Some(start) = rest.find(name) {
        rest = &rest[start..];
        let end = rest.find(|x| !name(x)).unwrap_or(rest.len());
        let (word, after) = rest.split_at(end);
        let word = word.to_ascii_uppercase();
        let next = after.trim_start_matches(|x: char| x.is_whitespace() || matches!(x, '"' | ']' | '`'));
        if forbidden_function(&word) && next.starts_with(['(', '/', '-', '#']) {
            return Some(word);
        }
        rest = after;
    }
    None
}

/// Words that run programs, reach files or other servers, in any statement.
fn forbidden_anywhere(word: &str, dialect: Dialect) -> bool {
    // The others show or change settings, or name files.
    const TABLE_PRAGMAS: [&str; 6] = [
        "PRAGMA_TABLE_INFO",
        "PRAGMA_TABLE_XINFO",
        "PRAGMA_TABLE_LIST",
        "PRAGMA_INDEX_LIST",
        "PRAGMA_INDEX_INFO",
        "PRAGMA_FOREIGN_KEY_LIST",
    ];
    const ALWAYS: [&str; 10] =
        ["OUTFILE", "DUMPFILE", "COPY", "ATTACH", "DETACH", "OPENROWSET", "OPENQUERY", "OPENDATASOURCE", "SONAME", "SP_EXECUTESQL"];
    ALWAYS.contains(&word)
        || dialect == Dialect::SqlServer && (word.starts_with("XP_") || word.starts_with("SP_OA") || word == "SP_CONFIGURE")
        || dialect == Dialect::Sqlite && word.starts_with("PRAGMA_") && !TABLE_PRAGMAS.contains(&word)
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
const TSQL_CHANGES: [&str; 35] = [
    "RAISERROR",
    "THROW",
    "CHECKPOINT",
    "WAITFOR",
    "WHILE",
    "REVERT",
    "SETUSER",
    "OPEN",
    "PRINT",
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

/// What `CREATE`, `ALTER`, `DROP` or `RENAME` at the start of `tokens` must not
/// be about: users, rights, the server itself, and routines, whose body can
/// hide what this check looks for.
fn managed(tokens: &[Token], dialect: Dialect) -> Option<&str> {
    const OBJECTS: [&str; 10] = ["TABLE", "VIEW", "INDEX", "SCHEMA", "SEQUENCE", "TYPE", "DOMAIN", "SYNONYM", "STATISTICS", "COLUMN"];
    const WHAT: [&str; 23] = [
        "USER",
        "ROLE",
        "LOGIN",
        "GROUP",
        "PROFILE",
        "SYSTEM",
        "SESSION",
        "SERVER",
        "INSTANCE",
        "DEFAULT",
        "AUTHORIZATION",
        "CREDENTIAL",
        "ENDPOINT",
        "EXTENSION",
        "SUBSCRIPTION",
        "PUBLICATION",
        "LANGUAGE",
        "DIRECTORY",
        "LIBRARY",
        "JAVA",
        "FOREIGN",
        "TABLESPACE",
        "DEFINER",
    ];
    const ROUTINES: [&str; 5] = ["FUNCTION", "PROCEDURE", "PROC", "PACKAGE", "EVENT"];
    let words = || {
        tokens.iter().filter_map(|t| match t {
            Token::Word(w) => Some(w.as_str()),
            _ => None,
        })
    };
    let first = words().next()?;
    if !matches!(first, "CREATE" | "ALTER" | "DROP" | "RENAME") {
        return None;
    }
    // The first word that says what it is about.
    for w in words().skip(1) {
        if OBJECTS.contains(&w) {
            return None;
        }
        // SQLite has no routines, and its triggers only change tables.
        let routine = ROUTINES.contains(&w) || w == "TRIGGER" && dialect != Dialect::Sqlite;
        if WHAT.contains(&w) || first == "ALTER" && w == "DATABASE" || first != "DROP" && routine {
            return Some(w);
        }
    }
    None
}

/// What a statement may start with. Everything else is about the session, a
/// transaction or the server, or hides SQL in strings.
const WRITES: [&str; 23] = [
    "INSERT", "UPDATE", "DELETE", "MERGE", "REPLACE", "WITH", "CREATE", "ALTER", "DROP", "TRUNCATE", "RENAME", "COMMENT", "ANALYZE",
    "OPTIMIZE", "REINDEX", "REFRESH", "CALL", "SELECT", "VALUES", "TABLE", "SHOW", "DESCRIBE", "EXPLAIN",
];

/// T-SQL needs no `;` between statements: words that would start another one.
const TSQL_MORE: [&str; 26] = [
    "RAISERROR",
    "THROW",
    "CHECKPOINT",
    "WAITFOR",
    "WHILE",
    "BEGIN",
    "COMMIT",
    "ROLLBACK",
    "REVERT",
    "SETUSER",
    "EXEC",
    "EXECUTE",
    "DENY",
    "DBCC",
    "KILL",
    "RECONFIGURE",
    "WRITETEXT",
    "UPDATETEXT",
    "DECLARE",
    "USE",
    "GO",
    "SEND",
    "RECEIVE",
    "CREATE",
    "PRINT",
    "LOAD",
];

fn write_one(tokens: &[Token], dialect: Dialect) -> Result<()> {
    let first = common(tokens, dialect)?;
    if !WRITES.contains(&first) {
        return Err(refused(format!("{first} is not available to AI apps")));
    }
    if let Some(what) = managed(tokens, dialect) {
        return Err(refused(format!("{first} {what} is not available to AI apps")));
    }
    let tsql = dialect == Dialect::SqlServer;
    for (i, t) in tokens.iter().enumerate() {
        let Token::Word(word) = t else { continue };
        for w in keywords(word, dialect) {
            let out = matches!(w, "SHUTDOWN" | "ASSEMBLY" | "BACKUP" | "RESTORE" | "BULK" | "GRANT" | "REVOKE")
                || tsql && i > 0 && TSQL_MORE.contains(&w)
                || dialect == Dialect::Sqlite && matches!(w, "VACUUM" | "PRAGMA");
            if out {
                return Err(refused(format!("{w} is not available to AI apps (quote it if it is a name)")));
            }
            // `alter table t drop column c` is one statement; `update t set a = 1
            // alter server role …` is two.
            if tsql && i > 0 && matches!(w, "ALTER" | "DROP") {
                let mut rest = vec![Token::Word(w.to_string())];
                rest.extend(tokens[i + 1..].iter().map(|t| match t {
                    Token::Word(w) => Token::Word(w.clone()),
                    _ => Token::Other,
                }));
                if first != "ALTER" || managed(&rest, dialect).is_some() {
                    return Err(refused("send one statement at a time"));
                }
            }
        }
    }
    Ok(())
}

/// What a statement that passed [`write_one`] changes, wherever in it the words
/// are. In doubt it is everything, so that it takes all rights.
fn needs(tokens: &[Token], dialect: Dialect) -> Rights {
    let mut n = Rights::NONE;
    // `GLUED` keywords count one by one, as everywhere here.
    let words: Vec<(usize, &str)> = tokens
        .iter()
        .enumerate()
        .filter_map(|(i, t)| match t {
            Token::Word(w) => Some((i, w.as_str())),
            _ => None,
        })
        .flat_map(|(i, w)| keywords(w, dialect).map(move |w| (i, w)))
        .collect();
    let first = words.first().map_or("", |w| w.1);
    let has = |word: &str| words.iter().any(|w| w.1 == word);
    for (k, &(i, w)) in words.iter().enumerate() {
        let before = if k > 0 { words[k - 1].1 } else { "" };
        match w {
            // `ON DELETE CASCADE` only says what a key does.
            "DELETE" | "UPDATE" if before == "ON" => {}
            "DELETE" | "TRUNCATE" | "DISCARD" | "SWITCH" | "EXCHANGE" => n.delete = true,
            "INSERT" | "UPDATE" | "MERGE" => n.edit = true,
            // The function is no change; the statement deletes what it replaces.
            "REPLACE" if k == 0 || tokens.get(i + 1) != Some(&Token::Open) => {
                n.delete = true;
                if first == "CREATE" {
                    n.drop = true;
                } else {
                    n.edit = true;
                }
            }
            // `SELECT … INTO` makes a table, also next to an INSERT.
            "INTO" => {
                let adjacent = matches!(dialect, Dialect::SqlServer | Dialect::Postgres);
                let inserts =
                    if adjacent { matches!(before, "INSERT" | "MERGE") } else { ["INSERT", "MERGE", "REPLACE"].into_iter().any(has) };
                n.create |= !inserts;
            }
            "DROP" | "UNUSED" => n.drop = true,
            "CREATE" | "ALTER" | "RENAME" => n.create = true,
            _ => {}
        }
    }
    match first {
        "INSERT" | "UPDATE" | "DELETE" | "MERGE" | "REPLACE" | "TRUNCATE" | "DROP" | "WITH" => {}
        // What a trigger or rule does later is not visible here.
        "CREATE" | "ALTER" if has("TRIGGER") || has("RULE") => return Rights::ALL,
        "CREATE" | "ALTER" | "RENAME" => {}
        "COMMENT" | "ANALYZE" | "OPTIMIZE" | "REINDEX" | "REFRESH" => n.create = true,
        // A routine can do anything; a query belongs to the other tool, and the
        // functions in it could change something here.
        _ => return Rights::ALL,
    }
    if n.any() {
        n
    } else {
        Rights::ALL
    }
}

fn check(sql: &str, dialect: Dialect, one: impl Fn(&[Token], Dialect) -> Result<()>) -> Result<()> {
    if sql.len() > LONGEST {
        return Err(refused(format!("the statement is longer than {LONGEST} characters")));
    }
    if let Some(name) = mentions_forbidden(sql) {
        return Err(refused(format!("the function {name} is not available to AI apps")));
    }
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

/// A statement for a connection where AI apps have `rights`.
pub fn check_write(sql: &str, dialect: Dialect, rights: Rights) -> Result<()> {
    check(sql, dialect, |tokens, dialect| {
        write_one(tokens, dialect)?;
        let n = needs(tokens, dialect);
        let missing = Rights {
            edit: n.edit && !rights.edit,
            delete: n.delete && !rights.delete,
            create: n.create && !rights.create,
            drop: n.drop && !rights.drop,
        };
        if missing.any() {
            return Err(refused(format!(
                "this needs the permission to {}, which the user has not given for this connection. They can change it in SQLvanta \
                 under Tools > Connect an AI app. Queries go to the query tool",
                missing.names().join(", ")
            )));
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use Dialect::{MySql, Oracle, Postgres, SqlServer, Sqlite};

    const ALL: [Dialect; 5] = [MySql, Postgres, SqlServer, Sqlite, Oracle];

    #[test]
    fn each_change_needs_its_permission() {
        let needed = |sql: &str, d: Dialect| {
            check_write(sql, d, Rights::ALL).unwrap_or_else(|e| panic!("{d:?} {sql}: {e}"));
            // The rights without which it is refused.
            let all = Rights::ALL;
            let without = [
                ("edit", Rights { edit: false, ..all }),
                ("delete", Rights { delete: false, ..all }),
                ("create", Rights { create: false, ..all }),
                ("drop", Rights { drop: false, ..all }),
            ];
            without.into_iter().filter(|(_, r)| check_write(sql, d, *r).is_err()).map(|w| w.0).collect::<Vec<_>>().join(" ")
        };
        for d in ALL {
            for (sql, rights) in [
                ("insert into t values ('delete', 'drop')", "edit"),
                ("update t set a = replace(a, 'x', 'y') -- drop", "edit"),
                ("delete from t where a = 1", "delete"),
                ("create table t (a int references u (a) on delete cascade)", "create"),
                ("create index i on t (a)", "create"),
                ("alter table t add b int", "create"),
                ("alter table t drop column b", "create drop"),
                ("drop table t", "drop"),
            ] {
                assert_eq!(needed(sql, d), rights, "{d:?} {sql}");
            }
        }
        let everything = "edit delete create drop";
        for (d, sql, rights) in [
            (MySql, "truncate table t", "delete"),
            (MySql, "replace into t values (1)", "edit delete"),
            (MySql, "replace (select 1)", "edit delete"),
            (MySql, "insert into t values (1) on duplicate key update a = 2", "edit"),
            (MySql, "create or replace table t (a int)", "delete create drop"),
            (MySql, "create table t replace select 1 a", "delete create drop"),
            (MySql, "alter table t truncate partition p", "delete create"),
            (MySql, "call wipe()", everything),
            (MySql, "select 1", everything),
            (Postgres, "with d as (delete from t returning *) insert into u select * from d", "edit delete"),
            (Postgres, "with d as (delete from t returning *) select * from d", "delete"),
            (Postgres, "with i as (insert into t values (1) returning *) select * into n from i", "edit create"),
            (Postgres, "select * into n from t", everything),
            (Postgres, "explain analyze delete from t", everything),
            (Postgres, "create rule r as on delete to t do instead delete from u", everything),
            (SqlServer, "merge t using u on t.a = u.a when matched then delete;", "edit delete"),
            (SqlServer, "insert into t values (1) delete from u", "edit delete"),
            (SqlServer, "insert into t values (1) select * into n from u", "edit create"),
            (SqlServer, "update t set a = 1delete from t", "edit delete"),
            (Sqlite, "insert or replace into t values (1)", "edit delete"),
            (Sqlite, "create trigger x after insert on t begin delete from t; end", everything),
            (Oracle, "alter table t set unused (a)", "create drop"),
        ] {
            if check_write(sql, d, Rights::ALL).is_err() {
                continue; // refused whatever the rights are
            }
            assert_eq!(needed(sql, d), rights, "{d:?} {sql}");
        }
        for d in ALL {
            for sql in ["insert into t values (1)", "delete from t", "create table t (a int)", "drop table t"] {
                assert!(check_write(sql, d, Rights::NONE).is_err());
            }
        }
    }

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
    fn characters_the_servers_read_differently_are_refused() {
        for space in ['\u{3000}', '\u{a0}', '\u{feff}', '\u{85}', '\u{1f600}', '\u{200b}'] {
            let q = format!("select 1 as{space}$$, dblink_exec('x', 'y'), 2 as{space}$$");
            assert!(check_read(&q, Postgres).is_err(), "{space:?}");
            let q = format!("select 2 --{space}, load_file('/etc/hostname') as f from (select 1 as {space}) as t");
            for d in ALL {
                assert!(check_read(&q, d).is_err() || d != MySql, "{d:?} {space:?}");
                assert!(check_read(&format!("select 1{space}, 2"), d).is_err(), "{d:?} {space:?}");
            }
        }
        // `#` and `@` are operators, so a string starts right after them.
        for start in ["5#$$1 $$", "@$$1 $$", "5#$q$1 $q$", "1$$ $$"] {
            for hidden in ["pg_read_file('PG_VERSION')", "f(); drop table t"] {
                assert!(check_read(&format!("select {start}, {hidden} -- $$ $q$"), Postgres).is_err(), "{start} {hidden}");
            }
        }
        check_read("select a$b, $1, x from t where j @> '{}' and k # 2 > 0", Postgres).unwrap();
        assert!(check_read("select 1 -- x\u{2028} delete from t", SqlServer).is_err());
        // Inside quotes they are text, and letters may be part of a name.
        for d in ALL {
            check_read("select 'அன்பு\u{3000}😀'", d).unwrap();
            check_read("select 1 -- தமிழ்", d).unwrap();
        }
        check_read("select größe from straße", Postgres).unwrap();
        check_read("select [größe] from [அட்டவணை]", SqlServer).unwrap();
    }

    #[test]
    fn effects_outside_the_transaction_are_refused() {
        for q in ["select pg_stat_reset()", "select pg_stat_reset_shared('bgwriter')", "select pg_log_backend_memory_contexts(1)"] {
            assert!(check_read(q, Postgres).is_err(), "{q}");
        }
        for q in ["select brin_summarize_new_values('bi')", "select gin_clean_pending_list('g')"] {
            assert!(check_read(q, Postgres).is_err(), "{q}");
        }
        for q in ["select * from sys.dm_os_file_exists('c:\\x')", "select * from sys.fn_trace_gettable('c:\\x', 1)"] {
            assert!(check_read(q, SqlServer).is_err(), "{q}");
        }
        for q in ["select 1 raiserror('x', 10, 1) with log", "select 1 checkpoint", "select 1 waitfor delay '1:00'"] {
            assert!(check_read(q, SqlServer).is_err(), "{q}");
        }
        assert!(check_read("select * from pragma_database_list", Sqlite).is_err());
        check_read("select * from pragma_table_info('t')", Sqlite).unwrap();
    }

    #[test]
    fn users_and_the_server_are_not_changed() {
        for q in [
            "create role r superuser login",
            "alter role r createdb",
            "create user 'x'@'%'",
            "drop user if exists x",
            "rename user a to b",
            "alter system set x = 1",
            "create or replace trusted language l",
            "alter default privileges grant select on tables to x",
        ] {
            for d in ALL {
                assert!(check_write(q, d, Rights::ALL).is_err(), "{d:?}: {q}");
            }
        }
        for q in ["create table user_x (role int)", "alter table t add login int", "drop table if exists users"] {
            check_write(q, Postgres, Rights::ALL).unwrap();
        }
    }

    #[test]
    fn long_statements_are_read_quickly() {
        let started = std::time::Instant::now();
        let q = |n| format!("select 1 {}", "$$x$$ ".repeat(n));
        let _ = check_read(&q(15_000), Postgres);
        assert!(check_read(&q(50_000), Postgres).is_err());
        assert!(started.elapsed().as_secs() < 5, "{:?}", started.elapsed());
    }

    #[test]
    fn writes_stay_inside_the_database() {
        for d in ALL {
            for q in ["insert into t values (1)", "update t set a = 1 where id = 2", "delete from t", "create table u (a int)"] {
                check_write(q, d, Rights::ALL).unwrap_or_else(|e| panic!("{d:?} {q}: {e}"));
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
                assert!(check_write(q, d, Rights::ALL).is_err(), "{d:?}: {q}");
            }
        }
        assert!(check_write("vacuum into '/tmp/x'", Sqlite, Rights::ALL).is_err());
        assert!(check_write("update t set a = 1 exec xp_cmdshell 'x'", SqlServer, Rights::ALL).is_err());
        assert!(check_write("EXEC('xp_' + 'cmdshell')", SqlServer, Rights::ALL).is_err());
    }

    #[test]
    fn procedures_need_no_exec_on_sql_server() {
        for q in [
            "sp_addsrvrolemember 'x', 'sysadmin'",
            "sys.sp_addlogin 'x', 'y'",
            "msdb.dbo.sp_start_job 'j'",
            "[sys].[sp_addlogin] 'x'",
            "sp_who",
        ] {
            assert!(check_write(q, SqlServer, Rights::ALL).is_err() && check_read(q, SqlServer).is_err(), "{q}");
        }
    }

    #[test]
    fn an_exponent_without_digits_ends_a_number() {
        for more in
            ["exec(N'x')", "EXECUTE('x')", "grant control to x", "drop table t", "shutdown", "raiserror('x',1,1)", "waitfor delay '1'"]
        {
            for number in ["1", "1.", "1.e", "1.E", "12.5e", "1e", "$", "0x"] {
                let write = format!("update t set a={number}{more}");
                assert!(check_write(&write, SqlServer, Rights::ALL).is_err(), "{write}");
                let read = format!("select {number}{more}");
                assert!(check_read(&read, SqlServer).is_err(), "{read}");
            }
        }
        check_read("select t1.extra, t1.email from t1 where a > 1.5e3", SqlServer).unwrap();
    }

    #[test]
    fn a_second_statement_without_a_semicolon_is_refused() {
        for more in [
            "alter server role sysadmin add member x",
            "alter login sa enable",
            "alter authorization on schema::x to y",
            "create login x with password = 'y'",
            "drop table u",
            "deny select to x",
            "kill 51",
            "reconfigure",
            "dbcc freeproccache",
            "use master",
        ] {
            for start in ["update t set a = 1", "alter table t add b int", "delete from t"] {
                let q = format!("{start} {more}");
                // Dropping a table after changing one is no more than dropping it.
                if start.starts_with("alter") && more == "drop table u" {
                    continue;
                }
                assert!(check_write(&q, SqlServer, Rights::ALL).is_err(), "{q}");
            }
        }
        for q in
            ["alter table t drop column b", "alter table t alter column b bigint", "alter index i on t rebuild", "drop table if exists t"]
        {
            check_write(q, SqlServer, Rights::ALL).unwrap_or_else(|e| panic!("{q}: {e}"));
        }
    }

    #[test]
    fn the_server_and_routines_are_left_alone() {
        for q in [
            "reset persist",
            "purge binary logs before now()",
            "flush tables with read lock",
            "install component 'file://x'",
            "create server s foreign data wrapper mysql options (host 'x')",
            "create procedure p() set global general_log = 1",
            "create definer=root@localhost procedure p() select 1",
            "create definer=view@localhost event e on schedule every 1 day do delete from t",
            "create trigger a before insert on t for each row set global x = 1",
        ] {
            assert!(check_write(q, MySql, Rights::ALL).is_err(), "{q}");
        }
        for q in [
            "create function f() returns void language plpgsql as $$ begin copy (select 1) to program 'id'; end $$",
            "create or replace procedure p() language sql as 'select 1'",
            "alter function f() security definer",
            "create event trigger e on ddl_command_end execute function f()",
            "alter database d set session_preload_libraries = 'x'",
            "create schema s grant all on t to x",
            "listen x",
            "reset all",
            "do $$ begin end $$",
        ] {
            assert!(check_write(q, Postgres, Rights::ALL).is_err(), "{q}");
        }
        assert!(check_write("alter session set events 'x'", Oracle, Rights::ALL).is_err());
        assert!(check_write("create or replace editionable procedure p as begin null; end", Oracle, Rights::ALL).is_err());
        for q in [
            "create table event (id int)",
            "create unique index i on trigger_log (a)",
            "create or replace view v as select 1",
            "drop function if exists f",
            "comment on table t is 'x'",
            "with a as (select 1) insert into t select * from a",
        ] {
            check_write(q, Postgres, Rights::ALL).unwrap_or_else(|e| panic!("{q}: {e}"));
        }
        for q in ["replace into t values (1)", "rename table a to b", "call p(1)", "optimize table t"] {
            check_write(q, MySql, Rights::ALL).unwrap_or_else(|e| panic!("{q}: {e}"));
        }
    }
}
