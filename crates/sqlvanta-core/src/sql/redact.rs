//! Hiding passwords in what is about to be written to the history: account
//! statements, connection strings, MongoDB shell text and Redis commands.

use std::ops::Range;

use super::text::{pieces, Kind, Piece};

const HIDDEN: &str = "'***'";

/// Replace passwords with `'***'`, so they are not written to the history.
pub fn redact_secrets(text: &str) -> String {
    if let Some(command) = redis_command(text) {
        return command;
    }
    let mut out = dollar_quoted(text);
    for pass in [account_statement, procedure_calls, mongo_shell, connection_strings, url_passwords] {
        out = pass(&out);
    }
    out
}

/// Replace each range; a range inside an earlier one is dropped.
fn replace(text: &str, mut ranges: Vec<(Range<usize>, &str)>) -> String {
    ranges.sort_by_key(|r| r.0.start);
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for (range, with) in ranges {
        if range.start >= last {
            out.push_str(&text[last..range.start]);
            out.push_str(with);
            last = range.end;
        }
    }
    out.push_str(&text[last..]);
    out
}

/// The pieces without comments, and their texts with words in upper case.
fn lex(sql: &str) -> (Vec<Piece>, Vec<String>) {
    let ps: Vec<Piece> = pieces(sql).into_iter().filter(|p| p.kind != Kind::Comment).collect();
    let up = ps.iter().map(|p| if p.kind == Kind::Word { p.text(sql).to_ascii_uppercase() } else { p.text(sql).to_string() }).collect();
    (ps, up)
}

/// A string, also `"…"` as MySQL and the MongoDB shell write it.
fn is_literal(p: &Piece, sql: &str) -> bool {
    p.kind == Kind::Str || (p.kind == Kind::Quoted && p.text(sql).starts_with(['"', '`']))
}

/// PostgreSQL: `PASSWORD $$secret$$` or `$tag$secret$tag$`.
fn dollar_quoted(sql: &str) -> String {
    let mut out = sql.to_string();
    loop {
        let (ps, up) = lex(&out);
        let found = (1..ps.len()).filter(|&i| up[i - 1] == "PASSWORD").find_map(|i| {
            let rest = &out[ps[i].start..];
            let name = rest.strip_prefix('$')?.find('$')?;
            let tag = &rest[..name + 2];
            let valid =
                tag[1..=name].chars().all(|c| c.is_alphanumeric() || c == '_') && !tag[1..].starts_with(|c: char| c.is_ascii_digit());
            let end = rest[tag.len()..].find(tag).map_or(rest.len(), |p| p + 2 * tag.len());
            valid.then(|| ps[i].start..ps[i].start + end)
        });
        match found {
            Some(range) => out.replace_range(range, HIDDEN),
            None => return out,
        }
    }
}

/// An unquoted password, which may hold characters such as `#`: everything up
/// to the next space or separator.
fn bare_word(sql: &str, start: usize) -> Range<usize> {
    let end = sql[start..].find(|c: char| c.is_whitespace() || c == ';' || c == ',').map_or(sql.len(), |p| start + p);
    start..end
}

/// `CREATE/ALTER/SET/GRANT/CHANGE` statements that set a password.
fn account_statement(sql: &str) -> String {
    let (ps, up) = lex(sql);
    let has = |words: &[&str]| up.iter().any(|w| words.contains(&w.as_str()));
    let credential = has(&["CREDENTIAL"]);
    let secret_statement = (has(&["IDENTIFIED", "PASSWORD", "SOURCE_PASSWORD", "MASTER_PASSWORD"]) || credential && has(&["SECRET"]))
        && has(&["CREATE", "ALTER", "SET", "GRANT", "CHANGE"]);
    if !secret_statement {
        return sql.to_string();
    }
    let mut ranges = Vec::new();
    let mut armed = false;
    let mut identified_by = false;
    for (i, p) in ps.iter().enumerate() {
        let word = up[i].as_str();
        match p.kind {
            Kind::Word if matches!(word, "IDENTIFIED" | "PASSWORD" | "SOURCE_PASSWORD" | "MASTER_PASSWORD") => armed = true,
            Kind::Word if word == "SECRET" && credential && up.get(i + 1).is_some_and(|w| w == "=") => armed = true,
            _ => {}
        }
        // Oracle writes passwords without quotes: `IDENTIFIED BY new REPLACE old`.
        let by = word == "BY" && i > 0 && up[i - 1] == "IDENTIFIED";
        identified_by |= by;
        if by || identified_by && word == "REPLACE" {
            if let Some(next) = ps.get(i + 1) {
                let keyword = matches!(up[i + 1].as_str(), "RANDOM" | "PASSWORD" | "VALUES" | "(");
                if !keyword && !matches!(next.kind, Kind::Str | Kind::Quoted) {
                    ranges.push((bare_word(sql, next.start), HIDDEN));
                }
            }
        }
        // `'user'@'host'` names an account, not a secret.
        let at = |j: usize| up.get(j).is_some_and(|x| x == "@");
        if armed && is_literal(p, sql) && !at(i + 1) && !(i > 0 && at(i - 1)) {
            ranges.push((p.start..p.end, HIDDEN));
        }
    }
    replace(sql, ranges)
}

/// The password arguments of SQL Server's system procedures: by position and
/// by parameter name.
fn password_arguments(procedure: &str) -> Option<(&'static [usize], &'static [&'static str])> {
    Some(match procedure {
        "SP_ADDLOGIN" => (&[1], &["@PASSWD"]),
        "SP_PASSWORD" => (&[0, 1], &["@OLD", "@NEW"]),
        "SP_ADDLINKEDSRVLOGIN" => (&[4], &["@RMTPASSWORD"]),
        "SP_ADDAPPROLE" | "SP_SETAPPROLE" => (&[1], &["@PASSWORD"]),
        "SP_APPROLEPASSWORD" => (&[1], &["@NEWPWD"]),
        _ => return None,
    })
}

fn procedure_calls(sql: &str) -> String {
    let (ps, up) = lex(sql);
    let mut ranges = Vec::new();
    for (i, p) in ps.iter().enumerate() {
        let name = p.text(sql).trim_matches(['[', ']', '"']).to_ascii_uppercase();
        let Some((positions, names)) = password_arguments(&name) else { continue };
        let (mut position, mut depth, mut j) = (0, 0i32, i + 1);
        // One argument per turn: `value` or `@name = value`.
        while j < ps.len() && up[j] != ";" {
            let named = up[j].starts_with('@') && up.get(j + 1).is_some_and(|w| w == "=");
            let value = if named { j + 2 } else { j };
            let secret = if named { names.iter().any(|n| up[j].eq_ignore_ascii_case(n)) } else { positions.contains(&position) };
            if let Some(v) = ps.get(value).filter(|_| secret && up[value] != "NULL") {
                // `N'…'` is one literal.
                let end = ps.get(value + 1).filter(|s| up[value] == "N" && s.start == v.end).map_or(v.end, |s| s.end);
                ranges.push((v.start..end, HIDDEN));
            }
            while j < ps.len() && up[j] != ";" && !(depth == 0 && up[j] == ",") {
                depth += i32::from(up[j] == "(") - i32::from(up[j] == ")");
                j += 1;
            }
            if up.get(j).is_none_or(|w| w != ",") {
                break;
            }
            position += 1;
            j += 1;
        }
    }
    replace(sql, ranges)
}

/// `pwd:` and `password:` keys, `db.auth()` and `db.changeUserPassword()`.
fn mongo_shell(text: &str) -> String {
    let (ps, up) = lex(text);
    let mut ranges = Vec::new();
    let literal = |i: usize| ps.get(i).filter(|p| is_literal(p, text));
    let is = |i: usize, what: &str| up.get(i).is_some_and(|w| w == what);
    for (i, p) in ps.iter().enumerate() {
        let key = p.text(text).trim_matches(['"', '\'']).to_ascii_lowercase();
        if matches!(key.as_str(), "pwd" | "password") && is(i + 1, ":") {
            if let Some(v) = literal(i + 2) {
                ranges.push((v.start..v.end, HIDDEN));
            }
        }
        if matches!(key.as_str(), "auth" | "changeuserpassword") && i > 0 && is(i - 1, ".") && is(i + 1, "(") && is(i + 3, ",") {
            if let Some(v) = literal(i + 4) {
                ranges.push((v.start..v.end, HIDDEN));
            }
        }
    }
    replace(text, ranges)
}

/// `password=…` inside a string that is a connection string, as given to
/// `CREATE SUBSCRIPTION` or `dblink`.
fn connection_strings(sql: &str) -> String {
    const SIGNS: [&str; 8] = ["host=", "server=", "data source=", "dbname=", "user=", "user id=", "uid=", "driver="];
    let mut ranges = Vec::new();
    for p in pieces(sql).iter().filter(|p| is_literal(p, sql)) {
        let text = p.text(sql).to_ascii_lowercase();
        if !SIGNS.iter().any(|s| text.contains(s)) {
            continue;
        }
        // Without the quotes of the literal itself.
        let end = text.len() - usize::from(text.len() > 1 && text.ends_with(&text[..1]));
        let body = &text[1..end];
        for key in ["password", "pwd"] {
            for (at, _) in body.match_indices(key) {
                if at > 0 && !body[..at].ends_with([';', '&', '?', ' ', '\t', '\r', '\n']) {
                    continue;
                }
                let Some(value) = body[at + key.len()..].trim_start().strip_prefix('=').map(str::trim_start) else { continue };
                let length = if let Some(quoted) = value.strip_prefix("''") {
                    quoted.find("''").map_or(value.len(), |e| e + 4)
                } else if let Some(braced) = value.strip_prefix('{') {
                    braced.find('}').map_or(value.len(), |e| e + 2)
                } else {
                    let spaces = !body.contains(';');
                    value.find(|c: char| c == ';' || c == '&' || spaces && c.is_whitespace()).unwrap_or(value.len())
                };
                if length > 0 {
                    let start = p.start + 1 + body.len() - value.len();
                    ranges.push((start..start + length, "***"));
                }
            }
        }
    }
    replace(sql, ranges)
}

/// The password of `scheme://user:password@host`.
fn url_passwords(text: &str) -> String {
    let mut ranges = Vec::new();
    for (at, mark) in text.match_indices("://") {
        let start = at + mark.len();
        let end = text[start..].find(|c: char| c.is_whitespace() || "'\"`/?".contains(c)).map_or(text.len(), |p| start + p);
        let authority = &text[start..end];
        let Some(host) = authority.rfind('@') else { continue };
        if let Some(colon) = authority[..host].find(':').filter(|c| c + 1 < host) {
            ranges.push((start + colon + 1..start + host, "***"));
        }
    }
    replace(text, ranges)
}

/// The words of a Redis command line, quoted ones as one.
fn redis_words(line: &str) -> Vec<Range<usize>> {
    let mut words = Vec::new();
    let mut start = None;
    let (mut quote, mut escaped) = (None, false);
    for (i, c) in line.char_indices() {
        if quote.is_none() && c.is_whitespace() {
            words.extend(start.take().map(|s| s..i));
            continue;
        }
        start.get_or_insert(i);
        match quote {
            _ if escaped => escaped = false,
            Some(_) if c == '\\' => escaped = true,
            Some(q) if c == q => quote = None,
            None if matches!(c, '"' | '\'') => quote = Some(c),
            _ => {}
        }
    }
    words.extend(start.map(|s| s..line.len()));
    words
}

/// `Some` when the text is a Redis command that carries passwords.
fn redis_command(line: &str) -> Option<String> {
    let words = redis_words(line);
    let word = |i: usize| words.get(i).map(|r| line[r.clone()].trim_matches(['"', '\'']).to_ascii_uppercase()).unwrap_or_default();
    let mut secrets: Vec<(usize, &str)> = Vec::new();
    match (word(0).as_str(), word(1).as_str()) {
        ("AUTH", _) if words.len() > 1 => secrets.push((words.len().min(3) - 1, "***")),
        ("HELLO", _) => secrets.extend((1..words.len()).filter(|&i| word(i) == "AUTH").map(|i| (i + 2, "***"))),
        ("MIGRATE", _) => {
            for i in 1..words.len() {
                match word(i).as_str() {
                    "AUTH" => secrets.push((i + 1, "***")),
                    "AUTH2" => secrets.push((i + 2, "***")),
                    _ => {}
                }
            }
        }
        // `>password`, `<password` and `#hash` add or remove a password.
        ("ACL", "SETUSER") => {
            for i in 3..words.len() {
                let rule = word(i);
                let with = [('>', ">***"), ('<', "<***"), ('#', "#***"), ('!', "!***")];
                secrets.extend(with.iter().find(|(sign, _)| rule.starts_with(*sign)).map(|(_, with)| (i, *with)));
            }
        }
        ("CONFIG", "SET") => secrets.extend(
            (2..words.len())
                .step_by(2)
                .filter(|&i| {
                    matches!(
                        word(i).as_str(),
                        "REQUIREPASS" | "MASTERAUTH" | "PRIMARYAUTH" | "TLS-KEY-FILE-PASS" | "TLS-CLIENT-KEY-FILE-PASS"
                    )
                })
                .map(|i| (i + 1, "***")),
        ),
        _ => return None,
    }
    Some(replace(line, secrets.into_iter().filter_map(|(i, with)| words.get(i).map(|r| (r.clone(), with))).collect()))
}

#[cfg(test)]
mod tests {
    use super::redact_secrets;

    /// Each input with what is kept of it.
    fn check(cases: &[(&str, &str)]) {
        for (input, kept) in cases {
            assert_eq!(redact_secrets(input), *kept, "{input}");
        }
    }

    #[test]
    fn oracle_passwords_without_quotes() {
        check(&[
            ("CREATE USER bob IDENTIFIED BY S3cr#t_1", "CREATE USER bob IDENTIFIED BY '***'"),
            ("alter user bob identified by new1 replace old1;", "alter user bob identified by '***' replace '***';"),
            ("ALTER USER bob IDENTIFIED BY \"new\" REPLACE old1", "ALTER USER bob IDENTIFIED BY '***' REPLACE '***'"),
            ("GRANT CONNECT TO bob IDENTIFIED BY pw1", "GRANT CONNECT TO bob IDENTIFIED BY '***'"),
            ("CREATE USER a IDENTIFIED BY RANDOM PASSWORD", "CREATE USER a IDENTIFIED BY RANDOM PASSWORD"),
            ("CREATE USER a IDENTIFIED BY PASSWORD '*ABC'", "CREATE USER a IDENTIFIED BY PASSWORD '***'"),
        ]);
    }

    #[test]
    fn dollar_quotes_credentials_and_procedures() {
        check(&[
            ("ALTER ROLE x PASSWORD $$pw$$", "ALTER ROLE x PASSWORD '***'"),
            ("CREATE ROLE x LOGIN PASSWORD $a$p w'; $$d$a$ VALID UNTIL 'x'", "CREATE ROLE x LOGIN PASSWORD '***' VALID UNTIL '***'"),
            ("CREATE CREDENTIAL c WITH IDENTITY = 'me', SECRET = 'pw'", "CREATE CREDENTIAL c WITH IDENTITY = 'me', SECRET = '***'"),
            ("CHANGE REPLICATION SOURCE TO SOURCE_PASSWORD='pw'", "CHANGE REPLICATION SOURCE TO SOURCE_PASSWORD='***'"),
            ("EXEC sp_addlogin 'bob', N'pw', 'db'", "EXEC sp_addlogin 'bob', '***', 'db'"),
            (
                "exec master.dbo.[sp_addlogin] @loginame = 'bob', @passwd = 'pw'",
                "exec master.dbo.[sp_addlogin] @loginame = 'bob', @passwd = '***'",
            ),
            ("EXEC sp_password 'old', 'new', 'bob'", "EXEC sp_password '***', '***', 'bob'"),
            ("EXEC sp_password NULL, newpw, 'bob'", "EXEC sp_password NULL, '***', 'bob'"),
            (
                "EXEC sp_addlinkedsrvlogin 'srv', 'false', NULL, 'u', 'pw'\nSELECT 1",
                "EXEC sp_addlinkedsrvlogin 'srv', 'false', NULL, 'u', '***'\nSELECT 1",
            ),
        ]);
    }

    #[test]
    fn connection_strings_and_urls() {
        check(&[
            (
                "CREATE SUBSCRIPTION s CONNECTION 'host=a user=u password=pw dbname=d' PUBLICATION p",
                "CREATE SUBSCRIPTION s CONNECTION 'host=a user=u password=*** dbname=d' PUBLICATION p",
            ),
            ("SELECT * FROM dblink('dbname=d password=''p w''', 'select 1')", "SELECT * FROM dblink('dbname=d password=***', 'select 1')"),
            ("SELECT f('Server=a;Uid=u;Pwd=p w;Database=d')", "SELECT f('Server=a;Uid=u;Pwd=***;Database=d')"),
            ("SELECT f('postgresql://u:p%40w@host:5432/d?sslmode=require')", "SELECT f('postgresql://u:***@host:5432/d?sslmode=require')"),
            ("SELECT f('mysql://host/d?user=u&password=pw')", "SELECT f('mysql://host/d?user=u&password=***')"),
        ]);
    }

    #[test]
    fn mongodb_shell() {
        check(&[
            ("db.runCommand({ createUser: \"a\", pwd: \"pw\", roles: [] })", "db.runCommand({ createUser: \"a\", pwd: '***', roles: [] })"),
            ("db.createUser({user:'a', 'pwd':'pw'})", "db.createUser({user:'a', 'pwd':'***'})"),
            ("db.getSiblingDB('admin').auth('a', 'pw')", "db.getSiblingDB('admin').auth('a', '***')"),
            ("db.changeUserPassword(\"a\", \"pw\")", "db.changeUserPassword(\"a\", '***')"),
        ]);
    }

    #[test]
    fn redis_commands() {
        check(&[
            ("AUTH pw", "AUTH ***"),
            ("auth bob \"p w\"", "auth bob ***"),
            ("HELLO 3 AUTH bob pw SETNAME x", "HELLO 3 AUTH bob *** SETNAME x"),
            ("ACL SETUSER bob on >pw <old ~* +@all", "ACL SETUSER bob on >*** <*** ~* +@all"),
            ("CONFIG SET maxmemory 1gb requirepass pw", "CONFIG SET maxmemory 1gb requirepass ***"),
            ("MIGRATE h 6379 k 0 100 AUTH2 bob pw", "MIGRATE h 6379 k 0 100 AUTH2 bob ***"),
        ]);
    }

    #[test]
    fn ordinary_statements_stay_as_they_are() {
        for text in [
            "SELECT * FROM t WHERE password = 'x'",
            "SELECT password::text, pwd FROM users WHERE pwd = 'x'",
            "SELECT * FROM users WHERE secret = 'x' AND note = 'password=abc'",
            "SELECT * FROM t WHERE url = 'http://host:80/a@b'",
            "CONFIG GET requirepass",
            "GET auth",
            "EXEC sp_help 'x', 'y'",
        ] {
            assert_eq!(redact_secrets(text), text);
        }
    }
}
