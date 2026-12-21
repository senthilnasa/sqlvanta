//! Split a script into individual statements.
//!
//! Understands quoted strings and identifiers, `--`, `#` and `/* */`
//! comments (including MySQL executable comments `/*! ... */`), and the
//! client-side `DELIMITER` command used around stored routine definitions.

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

    let push = |out: &mut Vec<Statement>, from: usize, to: usize| {
        let raw = &script[from..to];
        let lead = raw.len() - raw.trim_start().len();
        let text = raw.trim();
        if text.is_empty() {
            return;
        }
        let s = Statement {
            sql: text.to_string(),
            start: from + lead,
            end: from + lead + text.len(),
            line: script[..from + lead].matches('\n').count() + 1,
        };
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
                    if rb.len() >= 10
                        && rb[..9].eq_ignore_ascii_case(b"DELIMITER")
                        && (rb[9] == b' ' || rb[9] == b'\t')
                    {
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
                i = skip_quoted(bytes, i, c);
            }
            b'-' if bytes.get(i + 1) == Some(&b'-')
                && bytes
                    .get(i + 2)
                    .map(|b| b.is_ascii_whitespace())
                    .unwrap_or(true) =>
            {
                i = skip_line(bytes, i);
            }
            b'#' => {
                i = skip_line(bytes, i);
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i = skip_block_comment(bytes, i);
            }
            _ => {
                if bytes[i..].starts_with(delimiter.as_bytes()) {
                    push(&mut out, stmt_start, i);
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
        }
    }

    /// Feed one line (with or without its trailing newline). Returns the
    /// statements completed by this line.
    pub fn push_line(&mut self, line: &str) -> Vec<String> {
        let mut out = Vec::new();
        if self.state == StreamState::Normal && !self.has_content {
            let t = line.trim_start();
            let tb = t.as_bytes();
            if tb.len() >= 10
                && tb[..9].eq_ignore_ascii_case(b"DELIMITER")
                && (tb[9] == b' ' || tb[9] == b'\t')
            {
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
                    if c == b'\\' && q != b'`' {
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
                    b'-' if bytes.get(i + 1) == Some(&b'-')
                        && bytes.get(i + 2).map(|b| b.is_ascii_whitespace()).unwrap_or(true) =>
                    {
                        i = bytes.len();
                    }
                    b'#' => i = bytes.len(),
                    b'/' if bytes.get(i + 1) == Some(&b'*') => {
                        self.state = StreamState::Block;
                        i += 2;
                    }
                    _ => {
                        if bytes[i..].starts_with(self.delimiter.as_bytes()) {
                            self.buf.push_str(&line[seg_start..i]);
                            let stmt = std::mem::take(&mut self.buf);
                            if self.has_content {
                                let t = stmt.trim();
                                if !t.is_empty() {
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

fn skip_quoted(bytes: &[u8], start: usize, q: u8) -> usize {
    let mut i = start + 1;
    while i < bytes.len() {
        let c = bytes[i];
        if c == b'\\' && q != b'`' {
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
        assert_eq!(
            sqls(s),
            vec![
                "select 'a;b', \"c;d\", `e;f`",
                "-- x;y\nselect 2 # z;",
                "/* ; */ select 3"
            ]
        );
    }

    #[test]
    fn escaped_quotes() {
        assert_eq!(
            sqls(r"select 'it\'s;'; select 'a''b;'"),
            vec![r"select 'it\'s;'", "select 'a''b;'"]
        );
    }

    #[test]
    fn delimiter() {
        let s = "DELIMITER //\nCREATE PROCEDURE p() BEGIN SELECT 1; SELECT 2; END//\nDELIMITER ;\nCALL p();";
        assert_eq!(
            sqls(s),
            vec![
                "CREATE PROCEDURE p() BEGIN SELECT 1; SELECT 2; END",
                "CALL p()"
            ]
        );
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

    #[test]
    fn unicode() {
        assert_eq!(sqls("select 'héllo'; select 'ü'"), vec!["select 'héllo'", "select 'ü'"]);
    }
}
