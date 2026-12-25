//! Small text helpers over SQL: words outside comments, "copy as one line",
//! hiding passwords and finding the file of `LOAD DATA LOCAL INFILE`.

/// One lexical piece of a statement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Keyword, identifier, variable or number.
    Word,
    /// `'…'` string literal.
    Str,
    /// `` `…` ``, `"…"` or `[…]`.
    Quoted,
    Punct,
    Comment,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Piece {
    pub kind: Kind,
    pub start: usize,
    pub end: usize,
}

impl Piece {
    pub fn text<'a>(&self, sql: &'a str) -> &'a str {
        &sql[self.start..self.end]
    }
}

fn is_word_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, b'_' | b'@' | b'$') || c >= 0x80
}

/// Every piece of `sql` except white space.
pub fn pieces(sql: &str) -> Vec<Piece> {
    let b = sql.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let (start, c) = (i, b[i]);
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        let kind = if c == b'#' || c == b'-' && b.get(i + 1) == Some(&b'-') && b.get(i + 2).is_none_or(|x| x.is_ascii_whitespace()) {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            Kind::Comment
        } else if c == b'/' && b.get(i + 1) == Some(&b'*') {
            i = sql[i + 2..].find("*/").map_or(b.len(), |p| i + 2 + p + 2);
            Kind::Comment
        } else if matches!(c, b'\'' | b'"' | b'`' | b'[') {
            let close = if c == b'[' { b']' } else { c };
            i += 1;
            while i < b.len() {
                if b[i] == b'\\' && matches!(c, b'\'' | b'"') {
                    i += 2;
                    continue;
                }
                if b[i] == close {
                    if b.get(i + 1) == Some(&close) {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            i = i.min(b.len());
            if c == b'\'' {
                Kind::Str
            } else {
                Kind::Quoted
            }
        } else if is_word_byte(c) {
            while i < b.len() && is_word_byte(b[i]) {
                i += 1;
            }
            Kind::Word
        } else {
            i += 1;
            Kind::Punct
        };
        out.push(Piece { kind, start, end: i });
    }
    out
}

/// The T-SQL words and `;` that are outside parentheses, comments, strings and
/// quoted names, upper-cased, each with its byte offset. Unlike [`pieces`] this
/// knows that `#t` is a temporary table and that `\` does not escape.
pub fn tsql_outer(sql: &str) -> Vec<(String, usize)> {
    let b = sql.as_bytes();
    let word = |c: u8| is_word_byte(c) || c == b'#';
    let mut out = Vec::new();
    let (mut i, mut depth, mut comment) = (0, 0usize, 0usize);
    while i < b.len() {
        let (c, next) = (b[i], b.get(i + 1).copied());
        if c == b'/' && next == Some(b'*') {
            // T-SQL block comments nest.
            comment += 1;
            i += 2;
        } else if comment > 0 {
            if c == b'*' && next == Some(b'/') {
                comment -= 1;
                i += 1;
            }
            i += 1;
        } else if c == b'-' && next == Some(b'-') {
            i += b[i..].iter().position(|&x| x == b'\n').unwrap_or(b.len() - i);
        } else if matches!(c, b'\'' | b'"' | b'[') {
            // A doubled closing quote just opens the next piece.
            let close = if c == b'[' { b']' } else { c };
            i += 1 + b[i + 1..].iter().position(|&x| x == close).map_or(b.len(), |p| p + 1);
        } else if word(c) {
            let start = i;
            while i < b.len() && word(b[i]) {
                i += 1;
            }
            if depth == 0 {
                out.push((sql[start..i].to_uppercase(), start));
            }
        } else {
            match c {
                b'(' => depth += 1,
                b')' => depth = depth.saturating_sub(1),
                b';' if depth == 0 => out.push((";".into(), i)),
                _ => {}
            }
            i += 1;
        }
    }
    out
}

/// Why the rows of `table` in the result of `sql` cannot be told apart, for
/// drivers that do not say which alias a column comes from; `None` when the
/// statement names the table exactly once, so it can be saved to.
pub fn table_use_problem(sql: &str, table: &str) -> Option<&'static str> {
    const UNSURE: &str = "Read only: the query is too complex to tell which row of the table a value belongs to.";
    let Some(tokens) = name_tokens(sql) else { return Some(UNSURE) };
    // A common table expression can be read twice under one mention.
    let cte = tokens.iter().enumerate().any(|(i, t)| t.eq_ignore_ascii_case("with") && (i == 0 || tokens[i - 1] == "("));
    let table = table.to_lowercase();
    // `emp.id` qualifies a column; it does not read the table again.
    let uses = tokens.iter().enumerate().filter(|(i, t)| t.to_lowercase() == table && tokens.get(i + 1).is_none_or(|n| n != ".")).count();
    match uses {
        _ if cte => Some(UNSURE),
        1 => None,
        0 => Some("Read only: the query reaches the table through a view."),
        _ => Some("Read only: the query uses the table more than once, so a value could belong to either row."),
    }
}

/// Words, unquoted names and punctuation for [`table_use_problem`]; `None`
/// for text whose quoting could be read in more than one way.
pub(crate) fn name_tokens(sql: &str) -> Option<Vec<String>> {
    let b = sql.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let (c, next) = (b[i], b.get(i + 1).copied());
        if c.is_ascii_whitespace() {
            i += 1;
        } else if c == b'-' && next == Some(b'-') {
            i += b[i..].iter().position(|&x| x == b'\n').unwrap_or(b.len() - i);
        } else if c == b'/' && next == Some(b'*') {
            let end = i + 2 + sql[i + 2..].find("*/")?;
            // PostgreSQL nests comments, SQLite does not.
            if sql[i + 2..end].contains("/*") {
                return None;
            }
            i = end + 2;
        } else if matches!(c, b'\'' | b'"' | b'`' | b'[') {
            let close = if c == b'[' { ']' } else { c as char };
            let end = i + 1 + sql[i + 1..].find(close)?;
            let body = &sql[i + 1..end];
            // `\'` ends a string or not, depending on its prefix.
            if c == b'\'' && body.contains('\\') {
                return None;
            }
            // A doubled quote just opens the next piece.
            if c != b'\'' {
                out.push(body.to_string());
            }
            i = end + 1;
        } else if is_word_byte(c) {
            // `$tag$` strings and `U&"..."` names.
            if c == b'$' && !next.is_some_and(|n| n.is_ascii_digit()) {
                return None;
            }
            let start = i;
            while i < b.len() && is_word_byte(b[i]) {
                i += 1;
            }
            if b.get(i) == Some(&b'&') && sql[start..i].eq_ignore_ascii_case("u") {
                return None;
            }
            out.push(sql[start..i].to_string());
        } else {
            out.push((c as char).to_string());
            i += 1;
        }
    }
    Some(out)
}

/// Upper-cased words and punctuation of a statement; comments and literals are
/// left out, so keywords can be matched safely.
pub fn words(sql: &str) -> Vec<String> {
    pieces(sql).iter().filter(|p| matches!(p.kind, Kind::Word | Kind::Punct)).map(|p| p.text(sql).to_ascii_uppercase()).collect()
}

/// The statement on one line: white space outside literals collapses to one
/// space and line comments become block comments.
pub fn one_line(sql: &str) -> String {
    let mut out = String::with_capacity(sql.len());
    let mut last = 0;
    for p in pieces(sql) {
        if p.start > last && !out.is_empty() {
            out.push(' ');
        }
        last = p.end;
        let t = p.text(sql);
        match p.kind {
            Kind::Comment if !t.starts_with("/*") => {
                let body = t.trim_start_matches(['-', '#']).trim().replace("*/", "* /");
                out.push_str(&format!("/* {body} */"));
            }
            _ => out.push_str(t),
        }
    }
    out
}

/// Replace password literals of account statements with `'***'`, so they are
/// not written to the history.
pub fn redact_secrets(sql: &str) -> String {
    let ps = pieces(sql);
    let up: Vec<String> =
        ps.iter().map(|p| if p.kind == Kind::Word { p.text(sql).to_ascii_uppercase() } else { p.text(sql).to_string() }).collect();
    let secret_statement = up.iter().any(|w| matches!(w.as_str(), "IDENTIFIED" | "PASSWORD"))
        && up.iter().any(|w| matches!(w.as_str(), "CREATE" | "ALTER" | "SET" | "GRANT" | "CHANGE"));
    if !secret_statement {
        return sql.to_string();
    }
    let mut out = String::with_capacity(sql.len());
    let mut last = 0;
    let mut armed = false;
    for (i, p) in ps.iter().enumerate() {
        match p.kind {
            Kind::Word if matches!(up[i].as_str(), "IDENTIFIED" | "PASSWORD" | "SOURCE_PASSWORD" | "MASTER_PASSWORD") => armed = true,
            // `"…"` is a string in MySQL, and `0x…` / `N'…'` are literals too.
            Kind::Str => {}
            Kind::Quoted if p.text(sql).starts_with('"') => {}
            _ => continue,
        }
        let literal = p.kind == Kind::Str || p.kind == Kind::Quoted;
        // `'user'@'host'` names an account, not a secret.
        let at = |j: usize| ps.get(j).is_some_and(|x| x.text(sql) == "@");
        if literal && armed && !at(i + 1) && !(i > 0 && at(i - 1)) {
            out.push_str(&sql[last..p.start]);
            out.push_str("'***'");
            last = p.end;
        }
    }
    out.push_str(&sql[last..]);
    out
}

/// The file named by a `LOAD DATA|XML … LOCAL INFILE 'file'` statement.
pub fn local_infile_path(sql: &str) -> Option<String> {
    let ps: Vec<Piece> = pieces(sql).into_iter().filter(|p| p.kind != Kind::Comment).collect();
    let word = |i: usize, w: &str| ps.get(i).is_some_and(|p| p.kind == Kind::Word && p.text(sql).eq_ignore_ascii_case(w));
    if !word(0, "LOAD") || !(word(1, "DATA") || word(1, "XML")) {
        return None;
    }
    let mut i = 2;
    while word(i, "LOW_PRIORITY") || word(i, "CONCURRENT") {
        i += 1;
    }
    if !word(i, "LOCAL") || !word(i + 1, "INFILE") {
        return None;
    }
    let p = ps.get(i + 2).filter(|p| p.kind == Kind::Str || p.text(sql).starts_with('"'))?;
    let t = p.text(sql);
    let q = t.chars().next()?;
    Some(unescape(t.get(1..t.len().checked_sub(1)?)?, q))
}

/// The value of a MySQL string literal body.
fn unescape(body: &str, quote: char) -> String {
    let mut out = String::with_capacity(body.len());
    let mut chars = body.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => out.push('\r'),
                Some('0') => out.push('\0'),
                Some(o) => out.push(o),
                None => {}
            },
            c if c == quote && chars.peek() == Some(&quote) => {
                chars.next();
                out.push(quote);
            }
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_skip_comments_and_strings() {
        assert_eq!(words("/* drop */ select 'x y', `a b` -- c\nfrom t"), ["SELECT", ",", "FROM", "T"]);
    }

    #[test]
    fn tsql_outer_words() {
        let words: Vec<String> =
            tsql_outer("select 'a;\\' x, [b;] from #t where (y in (select 1)) --;\n /* /* */ ; */ ; go").into_iter().map(|w| w.0).collect();
        assert_eq!(words, ["SELECT", "X", "FROM", "#T", "WHERE", ";", "GO"]);
    }

    #[test]
    fn a_table_used_once_can_be_saved_to() {
        for sql in [
            "select id, name from emp order by id",
            "select emp.id, 'emp', $1 from public.\"Emp\" -- emp\n",
            "select e.id, o.name from emp e join other o on o.id = e.id /* emp */",
        ] {
            assert_eq!(table_use_problem(sql, "emp"), None, "{sql}");
        }
        for sql in [
            "select e.id, m.name from emp e join emp m on m.id = e.mgr",
            "select e.id, m.name from emp e, public.emp as m",
            "select e.id, m.name from emp e, lateral (select name from emp where id = e.mgr) m",
            "select d.id, m.name from (select * from emp) d join \"emp\" m using (id)",
            "with c as (select * from emp) select a.id, b.name from c a join c b on true",
            "select * from (with c as (select * from emp) select * from c) x",
            "select id, $$'$$ from emp",
            "select 'a\\', name from emp",
            "select /* /* */ ' */ * from emp",
            "select * from staff",
        ] {
            assert!(table_use_problem(sql, "emp").is_some(), "{sql}");
        }
    }

    #[test]
    fn one_line_keeps_literals() {
        assert_eq!(one_line("SELECT  'a\n  b', -- note\n  c\nFROM\tt"), "SELECT 'a\n  b', /* note */ c FROM t");
        assert_eq!(one_line("select 1-2"), "select 1-2");
    }

    #[test]
    fn passwords_are_hidden() {
        assert_eq!(redact_secrets("CREATE USER 'a'@'%' IDENTIFIED BY 's3c''ret'"), "CREATE USER 'a'@'%' IDENTIFIED BY '***'");
        assert_eq!(redact_secrets("SET PASSWORD FOR 'a'@'%' = \"pw\""), "SET PASSWORD FOR 'a'@'%' = '***'");
        assert_eq!(redact_secrets("ALTER ROLE x PASSWORD 'pw'"), "ALTER ROLE x PASSWORD '***'");
        let plain = "SELECT * FROM t WHERE password = 'x'";
        assert_eq!(redact_secrets(plain), plain);
    }

    #[test]
    fn infile_path() {
        assert_eq!(local_infile_path("LOAD DATA LOCAL INFILE 'C:\\\\tmp\\\\a''b.csv' INTO TABLE t").unwrap(), "C:\\tmp\\a'b.csv");
        assert_eq!(local_infile_path("-- x\nload data low_priority local infile \"/tmp/a\" into table t").unwrap(), "/tmp/a");
        assert!(local_infile_path("LOAD DATA INFILE '/etc/passwd' INTO TABLE t").is_none());
        assert!(local_infile_path("SELECT 'load data local infile x'").is_none());
    }
}
