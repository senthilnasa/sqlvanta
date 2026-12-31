//! Split a script into individual statements.
//!
//! Understands quoted strings and identifiers, `--`, `#` and `/* */`
//! comments (including MySQL executable comments `/*! ... */`), and the
//! client-side `DELIMITER` command used around stored routine definitions.
//! `SET sql_mode` statements are followed as they pass, because
//! `NO_BACKSLASH_ESCAPES` and `ANSI_QUOTES` change where a string ends.

use std::io::{BufRead, Read};

/// `text` made fit for a generated `--` comment: whatever could end the line,
/// for a server, a command line client or an editor, becomes a space.
pub fn comment_text(text: &str) -> String {
    text.replace(['\n', '\r', '\0', '\u{b}', '\u{c}', '\u{85}', '\u{2028}', '\u{2029}'], " ")
}

/// What goes between a stored program and the delimiter that ends it: a body
/// whose last line has a `--` or `#` comment would hide a delimiter written
/// behind it.
pub(crate) fn before_delimiter(body: &str) -> char {
    let last = body.lines().last().unwrap_or_default();
    if last.contains("--") || last.contains('#') {
        '\n'
    } else {
        ' '
    }
}

/// The longest line or statement a restore reads: 1 GiB, the largest packet a
/// MySQL server takes. It stops a compressed file without line ends from
/// filling the memory.
pub(crate) const MAX_STATEMENT_BYTES: usize = 1 << 30;

fn too_long(max: usize) -> crate::Error {
    crate::Error::invalid(format!("The script has a line or statement longer than {} MiB, so it cannot be restored", max >> 20))
}

/// `read_until(b'\n')` that gives up on a line longer than `max` bytes.
pub(crate) fn read_line_capped(reader: &mut impl BufRead, line: &mut Vec<u8>, max: usize) -> crate::Result<usize> {
    let n = reader.by_ref().take(max as u64 + 1).read_until(b'\n', line)?;
    if n > max {
        return Err(too_long(max));
    }
    Ok(n)
}

/// Refuse a statement that grew past `max` bytes over many lines.
pub(crate) fn check_statement_size(buffered: usize, max: usize) -> crate::Result<()> {
    if buffered > max {
        return Err(too_long(max));
    }
    Ok(())
}

/// The parts of `sql_mode` that change how a script is read.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct SqlMode {
    no_backslash: bool,
    ansi_quotes: bool,
}

impl SqlMode {
    fn of(modes: &str) -> Self {
        let has = |name: &str| modes.split(',').any(|m| m.trim().eq_ignore_ascii_case(name));
        Self { no_backslash: has("NO_BACKSLASH_ESCAPES"), ansi_quotes: has("ANSI_QUOTES") || has("ANSI") }
    }

    fn escapes(self, quote: u8) -> bool {
        quote != b'`' && !self.no_backslash && !(quote == b'"' && self.ansi_quotes)
    }

    /// Take over what `statement` sets for the session. A value that cannot be
    /// known here (a variable, `DEFAULT`) goes back to `initial`.
    fn follow(&mut self, statement: &str, initial: SqlMode) {
        if !statement.as_bytes().windows(8).any(|w| w.eq_ignore_ascii_case(b"sql_mode")) {
            return;
        }
        let tokens = tokens(statement);
        let Some(Token::Word(first)) = tokens.first() else { return };
        if !first.eq_ignore_ascii_case("SET") {
            return;
        }
        let mut depth = 0i32;
        let assignments = tokens[1..].split(|t| {
            match t {
                Token::Symbol('(') => depth += 1,
                Token::Symbol(')') => depth -= 1,
                _ => {}
            }
            depth == 0 && *t == Token::Symbol(',')
        });
        for a in assignments {
            let Some(eq) = a.iter().position(|t| *t == Token::Symbol('=')) else { continue };
            let name: Vec<String> = a[..eq]
                .iter()
                .filter_map(|t| match t {
                    Token::Word(w) => Some(w.to_ascii_uppercase()),
                    _ => None,
                })
                .collect();
            let session = matches!(
                name.join(" ").as_str(),
                "SQL_MODE" | "SESSION SQL_MODE" | "LOCAL SQL_MODE" | "@@SQL_MODE" | "@@SESSION.SQL_MODE" | "@@LOCAL.SQL_MODE"
            );
            if session {
                *self = self.assigned(&a[eq + 1..], initial);
            }
        }
    }

    /// The mode after `sql_mode = value`.
    fn assigned(self, value: &[Token], initial: SqlMode) -> SqlMode {
        let word = |test: &dyn Fn(&str) -> bool| value.iter().any(|t| matches!(t, Token::Word(w) if test(w)));
        let text: Vec<&str> = value
            .iter()
            .filter_map(|t| match t {
                Token::Text(s) => Some(s.as_str()),
                _ => None,
            })
            .collect();
        match value {
            [Token::Text(s)] => SqlMode::of(s),
            [Token::Word(w)] if w.starts_with('@') || w.eq_ignore_ascii_case("DEFAULT") => initial,
            [Token::Word(w)] => SqlMode::of(w),
            _ if text.is_empty() => initial,
            // REPLACE(@@sql_mode, 'X', '') and CONCAT(@@sql_mode, ',X').
            _ => {
                let named = SqlMode::of(&text.join(","));
                if word(&|w| w.eq_ignore_ascii_case("REPLACE")) {
                    SqlMode { no_backslash: self.no_backslash && !named.no_backslash, ansi_quotes: self.ansi_quotes && !named.ansi_quotes }
                } else if word(&|w| w.to_ascii_uppercase().ends_with("SQL_MODE")) {
                    SqlMode { no_backslash: self.no_backslash || named.no_backslash, ansi_quotes: self.ansi_quotes || named.ansi_quotes }
                } else {
                    named
                }
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Token {
    Word(String),
    Text(String),
    Symbol(char),
}

/// The words, strings and symbols of a `SET` statement, without comments. The
/// text of a `/*! ... */` comment counts as code.
fn tokens(sql: &str) -> Vec<Token> {
    let b = sql.as_bytes();
    let part = |c: u8| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'@' | b'.' | b'$') || c >= 0x80;
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c.is_ascii_whitespace() {
            i += 1;
        } else if c == b'#' || (c == b'-' && b.get(i + 1) == Some(&b'-')) {
            i = skip_line(b, i);
        } else if b[i..].starts_with(b"/*!") {
            i += 3;
            while b.get(i).is_some_and(u8::is_ascii_digit) {
                i += 1;
            }
        } else if b[i..].starts_with(b"/*") {
            i = skip_block_comment(b, i);
        } else if b[i..].starts_with(b"*/") {
            i += 2;
        } else if matches!(c, b'\'' | b'"') {
            let end = skip_quoted(b, i, false);
            out.push(Token::Text(String::from_utf8_lossy(&b[i + 1..end.saturating_sub(1).max(i + 1)]).into_owned()));
            i = end;
        } else if part(c) {
            let start = i;
            while i < b.len() && part(b[i]) {
                i += 1;
            }
            out.push(Token::Word(sql[start..i].to_string()));
        } else {
            out.push(Token::Symbol(c as char));
            i += 1;
        }
    }
    out
}

/// One statement of a script.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Statement {
    /// The statement text without its trailing delimiter, trimmed.
    pub sql: String,
    /// Byte offset of the first character of the statement in the script.
    pub start: usize,
    /// Byte offset just past the last character of the statement.
    pub end: usize,
    /// 1-based line number where the statement starts.
    pub line: usize,
}

impl Statement {
    /// True when the statement consists only of comments.
    pub fn is_comment_only(&self) -> bool {
        super::classify::strip_leading_comments(&self.sql).trim().is_empty()
    }
}

/// Split `script` into statements. Empty statements and comment-only
/// statements are dropped.
pub fn split_statements(script: &str) -> Vec<Statement> {
    let bytes = script.as_bytes();
    let mut out = Vec::new();
    let mut delimiter: String = ";".to_string();
    let mut i = 0usize;
    let mut stmt_start = 0usize;
    let mut at_line_start = true;
    // Whether non-comment, non-whitespace text was seen since `stmt_start`.
    let mut has_content = false;
    // Inside `/*! ... */`, whose text the server reads as code.
    let mut executable = false;
    let mut mode = SqlMode::default();

    // Lines counted so far, up to `counted`: counting from the start for each
    // statement takes quadratic time.
    let (mut counted, mut line) = (0usize, 1usize);
    let mut push = |out: &mut Vec<Statement>, from: usize, to: usize| {
        let raw = &script[from..to];
        let lead = raw.len() - raw.trim_start().len();
        let text = raw.trim();
        if text.is_empty() {
            return;
        }
        line += script[counted..from + lead].bytes().filter(|&b| b == b'\n').count();
        counted = from + lead;
        let s = Statement { sql: text.to_string(), start: from + lead, end: from + lead + text.len(), line };
        if !s.is_comment_only() {
            out.push(s);
        }
    };

    while i < bytes.len() {
        let c = bytes[i];

        // DELIMITER command: only recognised at the start of a line (after
        // optional whitespace) and when no statement text is pending.
        if at_line_start {
            let mut j = i;
            while j < bytes.len() && (bytes[j] == b' ' || bytes[j] == b'\t') {
                j += 1;
            }
            if !has_content {
                if let Some(rest) = script.get(j..) {
                    let rb = rest.as_bytes();
                    if rb.len() >= 10 && rb[..9].eq_ignore_ascii_case(b"DELIMITER") && (rb[9] == b' ' || rb[9] == b'\t') {
                        let line_end = rest.find('\n').map(|p| j + p).unwrap_or(bytes.len());
                        let new_delim = script[j + 10..line_end].trim();
                        if !new_delim.is_empty() {
                            delimiter = new_delim.to_string();
                        }
                        i = line_end;
                        stmt_start = i;
                        continue;
                    }
                }
            }
        }
        at_line_start = false;

        match c {
            b'\n' => {
                at_line_start = true;
                i += 1;
            }
            b'\'' | b'"' | b'`' => {
                has_content = true;
                i = skip_quoted(bytes, i, mode.escapes(c));
            }
            b'-' if bytes.get(i + 1) == Some(&b'-') && bytes.get(i + 2).map(|b| b.is_ascii_whitespace()).unwrap_or(true) => {
                i = skip_line(bytes, i);
            }
            b'#' => {
                i = skip_line(bytes, i);
            }
            b'/' if bytes[i..].starts_with(b"/*!") => {
                executable = true;
                i += 3;
            }
            b'*' if executable && bytes.get(i + 1) == Some(&b'/') => {
                executable = false;
                i += 2;
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i = skip_block_comment(bytes, i);
            }
            _ => {
                if !executable && bytes[i..].starts_with(delimiter.as_bytes()) {
                    push(&mut out, stmt_start, i);
                    mode.follow(&script[stmt_start..i], SqlMode::default());
                    i += delimiter.len();
                    stmt_start = i;
                    has_content = false;
                } else {
                    if !c.is_ascii_whitespace() {
                        has_content = true;
                    }
                    i += utf8_len(c);
                }
            }
        }
    }
    push(&mut out, stmt_start, bytes.len());
    out
}

/// Return the statement that contains byte offset `cursor`, or the
/// statement immediately before it (useful for "execute current statement").
pub fn statement_at(script: &str, cursor: usize) -> Option<Statement> {
    let stmts = split_statements(script);
    let mut best: Option<Statement> = None;
    for s in stmts {
        if s.start <= cursor {
            best = Some(s);
        } else {
            break;
        }
    }
    best
}

/// Incremental, line-oriented splitter for large scripts (restoring dumps)
/// that should not be loaded into memory at once.
#[derive(Debug)]
pub struct StreamSplitter {
    delimiter: String,
    buf: String,
    state: StreamState,
    has_content: bool,
    executable: bool,
    mode: SqlMode,
    initial: SqlMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamState {
    Normal,
    Quote(u8),
    Block,
}

impl Default for StreamSplitter {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamSplitter {
    pub fn new() -> Self {
        Self {
            delimiter: ";".into(),
            buf: String::new(),
            state: StreamState::Normal,
            has_content: false,
            executable: false,
            mode: SqlMode::default(),
            initial: SqlMode::default(),
        }
    }

    /// The `sql_mode` of the session the statements will run on.
    pub fn set_sql_mode(&mut self, modes: &str) {
        self.initial = SqlMode::of(modes);
        self.mode = self.initial;
    }

    /// Bytes of the statement still being collected.
    pub(crate) fn buffered(&self) -> usize {
        self.buf.len()
    }

    /// Feed one line (with or without its trailing newline). Returns the
    /// statements completed by this line.
    pub fn push_line(&mut self, line: &str) -> Vec<String> {
        let mut out = Vec::new();
        if self.state == StreamState::Normal && !self.has_content {
            let t = line.trim_start();
            let tb = t.as_bytes();
            if tb.len() >= 10 && tb[..9].eq_ignore_ascii_case(b"DELIMITER") && (tb[9] == b' ' || tb[9] == b'\t') {
                let d = t[10..].trim();
                if !d.is_empty() {
                    self.delimiter = d.to_string();
                }
                return out;
            }
        }
        let bytes = line.as_bytes();
        let mut i = 0;
        let mut seg_start = 0;
        while i < bytes.len() {
            let c = bytes[i];
            match self.state {
                StreamState::Quote(q) => {
                    if c == b'\\' && self.mode.escapes(q) {
                        i += 2;
                        continue;
                    }
                    if c == q {
                        if bytes.get(i + 1) == Some(&q) {
                            i += 2;
                            continue;
                        }
                        self.state = StreamState::Normal;
                    }
                    i += 1;
                }
                StreamState::Block => {
                    if c == b'*' && bytes.get(i + 1) == Some(&b'/') {
                        self.state = StreamState::Normal;
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                StreamState::Normal => match c {
                    b'\'' | b'"' | b'`' => {
                        self.has_content = true;
                        self.state = StreamState::Quote(c);
                        i += 1;
                    }
                    b'-' if bytes.get(i + 1) == Some(&b'-') && bytes.get(i + 2).map(|b| b.is_ascii_whitespace()).unwrap_or(true) => {
                        i = bytes.len();
                    }
                    b'#' => i = bytes.len(),
                    b'/' if bytes[i..].starts_with(b"/*!") => {
                        self.has_content = true;
                        self.executable = true;
                        i += 3;
                    }
                    b'*' if self.executable && bytes.get(i + 1) == Some(&b'/') => {
                        self.executable = false;
                        i += 2;
                    }
                    b'/' if bytes.get(i + 1) == Some(&b'*') => {
                        self.state = StreamState::Block;
                        i += 2;
                    }
                    _ => {
                        if !self.executable && bytes[i..].starts_with(self.delimiter.as_bytes()) {
                            self.buf.push_str(&line[seg_start..i]);
                            let stmt = std::mem::take(&mut self.buf);
                            if self.has_content {
                                let t = stmt.trim();
                                if !t.is_empty() {
                                    self.mode.follow(t, self.initial);
                                    out.push(t.to_string());
                                }
                            }
                            self.has_content = false;
                            i += self.delimiter.len();
                            seg_start = i;
                        } else {
                            if !c.is_ascii_whitespace() {
                                self.has_content = true;
                            }
                            i += utf8_len(c);
                        }
                    }
                },
            }
        }
        if seg_start < line.len() {
            self.buf.push_str(&line[seg_start.min(line.len())..]);
        }
        if !line.ends_with('\n') {
            self.buf.push('\n');
        }
        out
    }

    /// Flush the final statement, if any.
    pub fn finish(&mut self) -> Option<String> {
        let stmt = std::mem::take(&mut self.buf);
        let had = self.has_content;
        self.has_content = false;
        self.executable = false;
        self.state = StreamState::Normal;
        let t = stmt.trim();
        (had && !t.is_empty()).then(|| t.to_string())
    }
}

fn utf8_len(first: u8) -> usize {
    match first {
        0x00..=0x7f => 1,
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xff => 4,
        _ => 1,
    }
}

fn skip_quoted(bytes: &[u8], start: usize, escapes: bool) -> usize {
    let q = bytes[start];
    let mut i = start + 1;
    while i < bytes.len() {
        let c = bytes[i];
        if c == b'\\' && escapes {
            i += 2;
            continue;
        }
        if c == q {
            if bytes.get(i + 1) == Some(&q) {
                i += 2;
                continue;
            }
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

fn skip_line(bytes: &[u8], start: usize) -> usize {
    let mut i = start;
    while i < bytes.len() && bytes[i] != b'\n' {
        i += 1;
    }
    i
}

fn skip_block_comment(bytes: &[u8], start: usize) -> usize {
    let mut i = start + 2;
    while i + 1 < bytes.len() {
        if bytes[i] == b'*' && bytes[i + 1] == b'/' {
            return i + 2;
        }
        i += 1;
    }
    bytes.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sqls(s: &str) -> Vec<String> {
        split_statements(s).into_iter().map(|s| s.sql).collect()
    }

    #[test]
    fn basic() {
        assert_eq!(sqls("select 1; select 2;"), vec!["select 1", "select 2"]);
        assert_eq!(sqls("select 1"), vec!["select 1"]);
        assert_eq!(sqls(" ; ;\n"), Vec::<String>::new());
    }

    #[test]
    fn quotes_and_comments() {
        let s = "select 'a;b', \"c;d\", `e;f`; -- x;y\nselect 2 # z;\n; /* ; */ select 3";
        assert_eq!(sqls(s), vec!["select 'a;b', \"c;d\", `e;f`", "-- x;y\nselect 2 # z;", "/* ; */ select 3"]);
    }

    #[test]
    fn escaped_quotes() {
        assert_eq!(sqls(r"select 'it\'s;'; select 'a''b;'"), vec![r"select 'it\'s;'", "select 'a''b;'"]);
    }

    #[test]
    fn delimiter() {
        let s = "DELIMITER //\nCREATE PROCEDURE p() BEGIN SELECT 1; SELECT 2; END//\nDELIMITER ;\nCALL p();";
        assert_eq!(sqls(s), vec!["CREATE PROCEDURE p() BEGIN SELECT 1; SELECT 2; END", "CALL p()"]);
    }

    #[test]
    fn comment_only_dropped() {
        assert_eq!(sqls("-- just a comment\n/* and this */"), Vec::<String>::new());
    }

    #[test]
    fn double_dash_requires_space() {
        assert_eq!(sqls("select 1--1; select 2"), vec!["select 1--1", "select 2"]);
    }

    #[test]
    fn line_numbers_and_offsets() {
        let s = "select 1;\n\nselect 2;";
        let st = split_statements(s);
        assert_eq!(st[0].line, 1);
        assert_eq!(st[1].line, 3);
        assert_eq!(&s[st[1].start..st[1].end], "select 2");
        assert_eq!(statement_at(s, 12).unwrap().sql, "select 2");
        assert_eq!(statement_at(s, 3).unwrap().sql, "select 1");
    }

    #[test]
    fn many_statements_are_numbered_in_linear_time() {
        let n = 200_000;
        let script = "a;\n".repeat(n);
        let started = std::time::Instant::now();
        let got = split_statements(&script);
        // Counting every line again for every statement takes minutes here.
        assert!(started.elapsed().as_secs() < 30, "{:?}", started.elapsed());
        assert_eq!((got.len(), got[n - 1].line), (n, n));
    }

    #[test]
    fn stream_matches_batch() {
        let script = "DELIMITER $$\nCREATE TRIGGER t BEFORE INSERT ON x FOR EACH ROW BEGIN\n SET NEW.a = ';'; END$$\nDELIMITER ;\n-- c;\nINSERT INTO x VALUES ('a\nb;c'),\n(2);\nselect /* ; */ 1;\nselect 2";
        let mut sp = StreamSplitter::new();
        let mut got = Vec::new();
        for line in script.split_inclusive('\n') {
            got.extend(sp.push_line(line));
        }
        got.extend(sp.finish());
        assert_eq!(got.len(), 4);
        assert!(got[0].starts_with("CREATE TRIGGER"));
        assert!(got[0].ends_with("END"));
        assert_eq!(got[1], "-- c;\nINSERT INTO x VALUES ('a\nb;c'),\n(2)");
        assert_eq!(got[3], "select 2");
    }

    fn streamed(script: &str) -> Vec<String> {
        let mut sp = StreamSplitter::new();
        let mut got: Vec<String> = script.split_inclusive('\n').flat_map(|l| sp.push_line(l)).collect();
        got.extend(sp.finish());
        got
    }

    #[test]
    fn follows_no_backslash_escapes() {
        let routine = r"CREATE PROCEDURE p() BEGIN SELECT 'a\', ' ;; DROP DATABASE x ;; -- '; END";
        let s =
            format!("DELIMITER ;;\nSET SQL_MODE = 'NO_BACKSLASH_ESCAPES' ;;\n{routine} ;;\nSET SQL_MODE = '' ;;\nSELECT 'it\\'s;;' ;;\n");
        for got in [sqls(&s), streamed(&s)] {
            assert_eq!(got.len(), 4, "{got:?}");
            assert_eq!(got[1], routine);
            assert_eq!(got[3], r"SELECT 'it\'s;;'");
        }
        // As mysqldump writes it, and back through the saved variable.
        let s = "/*!50003 SET @saved = @@sql_mode */;\n/*!50003 SET sql_mode = 'NO_BACKSLASH_ESCAPES' */ ;\nSELECT 'a\\';\n\
                 /*!50003 SET sql_mode = @saved */;\nSELECT 'b\\';';";
        for got in [sqls(s), streamed(s)] {
            assert_eq!(got.len(), 5, "{got:?}");
            assert_eq!(got[2], r"SELECT 'a\'");
            assert_eq!(got[4], r"SELECT 'b\';'");
        }
    }

    #[test]
    fn follows_ansi_quotes() {
        let s = "SET @a = 1, SESSION sql_mode = 'ANSI_QUOTES,PIPES_AS_CONCAT';\nSELECT \"a\\\"; SELECT 2";
        assert_eq!(sqls(s), ["SET @a = 1, SESSION sql_mode = 'ANSI_QUOTES,PIPES_AS_CONCAT'", r#"SELECT "a\""#, "SELECT 2"]);
        // A global setting and a word in a string change nothing.
        let s = "SET GLOBAL sql_mode = 'ANSI'; SELECT 'sql_mode=NO_BACKSLASH_ESCAPES'; SELECT 'a\\';b'";
        assert_eq!(sqls(s).len(), 3);
    }

    #[test]
    fn executable_comments_are_code() {
        let s = "/*!40000 ALTER TABLE `a*/; DROP DATABASE x; /*` DISABLE KEYS */;\nSELECT 1;";
        assert_eq!(sqls(s), ["/*!40000 ALTER TABLE `a*/; DROP DATABASE x; /*` DISABLE KEYS */", "SELECT 1"]);
        assert_eq!(streamed(s), sqls(s));
    }

    #[test]
    fn comment_text_has_no_line_end() {
        assert_eq!(comment_text("a\r\nb\u{2028}c\u{85}d\u{b}e\u{c}f"), "a  b c d e f");
    }

    #[test]
    fn line_and_statement_limits() {
        let mut line = Vec::new();
        assert_eq!(read_line_capped(&mut &b"abc\ndef"[..], &mut line, 4).unwrap(), 4);
        line.clear();
        assert!(read_line_capped(&mut &b"abcdefgh"[..], &mut line, 4).is_err());
        assert!(line.len() <= 5);
        assert!(check_statement_size(5, 4).is_err() && check_statement_size(4, 4).is_ok());
    }

    #[test]
    fn unicode() {
        assert_eq!(sqls("select 'héllo'; select 'ü'"), vec!["select 'héllo'", "select 'ü'"]);
    }
}
