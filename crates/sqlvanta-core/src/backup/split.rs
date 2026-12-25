//! Splitting a script into statements line by line, so that a dump of any
//! size can be restored without reading it into memory.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flavor {
    /// `;` ends a statement; dollar quoting and `BEGIN ATOMIC` bodies.
    Postgres,
    /// Batches end at `GO` lines.
    SqlServer,
    /// `;` ends a statement, except inside a trigger body.
    Sqlite,
    /// `;` ends SQL, a `/` line ends PL/SQL.
    Oracle,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum State {
    Normal,
    /// `'...'`; `true` when a backslash escapes (PostgreSQL `E'...'`).
    Single(bool),
    /// Inside `"`, `` ` `` or `[`: the closing character.
    Quoted(u8),
    /// Block comment, with its nesting depth.
    Comment(usize),
    Dollar(String),
}

pub struct Splitter {
    flavor: Flavor,
    state: State,
    buf: String,
    /// Something other than blanks and comments was seen.
    content: bool,
    /// First words of the statement, upper case.
    head: Vec<String>,
    last_word: String,
    /// `BEGIN ... END` depth inside a routine or trigger body.
    block: usize,
    /// Skipping the data lines of a `COPY ... FROM stdin`.
    copy: bool,
    /// Whether the statement is PL/SQL (Oracle), once known.
    plsql: Option<bool>,
}

/// `Some(count)` when the line is a `GO` separator.
fn go_line(line: &str) -> Option<usize> {
    let t = line.trim();
    let t = t.find("--").map_or(t, |p| t[..p].trim_end());
    let mut parts = t.split_whitespace();
    if !parts.next()?.eq_ignore_ascii_case("go") {
        return None;
    }
    match (parts.next(), parts.next()) {
        (None, _) => Some(1),
        (Some(n), None) => n.parse::<usize>().ok(),
        _ => None,
    }
}

fn ident_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c >= 0x80
}

/// The tag of a dollar quote starting at `b[0] == '$'`, including both `$`.
fn dollar_tag(b: &[u8]) -> Option<usize> {
    let mut i = 1;
    while i < b.len() && ident_byte(b[i]) {
        if i == 1 && b[i].is_ascii_digit() {
            return None;
        }
        i += 1;
    }
    (b.get(i) == Some(&b'$')).then_some(i + 1)
}

impl Splitter {
    pub fn new(flavor: Flavor) -> Self {
        Self {
            flavor,
            state: State::Normal,
            buf: String::new(),
            content: false,
            head: Vec::new(),
            last_word: String::new(),
            block: 0,
            copy: false,
            plsql: None,
        }
    }

    fn take(&mut self) -> Option<String> {
        let text = std::mem::take(&mut self.buf);
        let had = std::mem::take(&mut self.content);
        self.head.clear();
        self.last_word.clear();
        self.block = 0;
        self.plsql = None;
        let text = text.trim();
        (had && !text.is_empty()).then(|| text.to_string())
    }

    fn word(&mut self, word: &str) {
        let word = word.to_ascii_uppercase();
        if self.head.len() < 4 {
            self.head.push(word.clone());
        }
        let create = self.head.first().is_some_and(|w| w == "CREATE");
        if self.block > 0 {
            match word.as_str() {
                "CASE" => self.block += 1,
                "END" => self.block -= 1,
                _ => {}
            }
        } else if create {
            let opens = match self.flavor {
                Flavor::Postgres => word == "ATOMIC" && self.last_word == "BEGIN",
                Flavor::Sqlite => word == "BEGIN" && self.head.iter().take(3).any(|w| w == "TRIGGER"),
                Flavor::SqlServer | Flavor::Oracle => false,
            };
            if opens {
                self.block = 1;
            }
        }
        self.last_word = word;
    }

    /// Feed one line (with its newline). Returns the statements it completed.
    pub fn push_line(&mut self, line: &str) -> Vec<String> {
        let mut out = Vec::new();
        let trimmed = line.trim();
        if self.copy {
            self.copy = trimmed != "\\.";
            return out;
        }
        if self.state == State::Normal {
            if self.flavor == Flavor::SqlServer {
                if let Some(count) = go_line(trimmed) {
                    if let Some(batch) = self.take() {
                        out.extend(std::iter::repeat_n(batch, count));
                    }
                    return out;
                }
            }
            if self.flavor == Flavor::Oracle && trimmed == "/" {
                out.extend(self.take());
                return out;
            }
            // psql meta commands such as \connect.
            if self.flavor == Flavor::Postgres && !self.content && trimmed.starts_with('\\') {
                return out;
            }
        }
        let b = line.as_bytes();
        // Start of the part of this line that belongs to the statement. SQL
        // Server batches keep their comments, others start at the first code.
        let keep_all = self.flavor == Flavor::SqlServer;
        let mut from = (keep_all || self.content).then_some(0);
        let mut i = 0;
        while i < b.len() {
            let c = b[i];
            match &self.state {
                State::Normal => {
                    let next = b.get(i + 1).copied();
                    if c == b'-' && next == Some(b'-') {
                        break;
                    }
                    if c == b'/' && next == Some(b'*') {
                        self.state = State::Comment(1);
                        i += 2;
                        continue;
                    }
                    if c.is_ascii_whitespace() {
                        i += 1;
                        continue;
                    }
                    let ends = c == b';' && self.block == 0 && self.flavor != Flavor::SqlServer;
                    if ends && self.flavor == Flavor::Oracle && self.plsql.is_none() {
                        let so_far = format!("{}{}", self.buf, from.map_or("", |s| &line[s..i]));
                        self.plsql = Some(crate::engine::oracle::is_plsql(so_far.trim_start()));
                    }
                    if ends && self.plsql != Some(true) {
                        if let Some(s) = from {
                            self.buf.push_str(&line[s..i]);
                        }
                        let copy = self.flavor == Flavor::Postgres && self.head.first().is_some_and(|w| w == "COPY");
                        if let Some(s) = self.take() {
                            self.copy = copy && s.to_ascii_uppercase().contains("FROM STDIN");
                            out.push(s);
                        }
                        from = None;
                        if self.copy {
                            return out;
                        }
                        i += 1;
                        continue;
                    }
                    self.content = true;
                    from = from.or(Some(i));
                    if ident_byte(c) {
                        let start = i;
                        while i < b.len() && (ident_byte(b[i]) || (b[i] == b'$' && self.flavor == Flavor::Postgres)) {
                            i += 1;
                        }
                        let word = &line[start..i];
                        // q'[...]' ends at its own closing quote.
                        let q = self.flavor == Flavor::Oracle && (word.eq_ignore_ascii_case("q") || word.eq_ignore_ascii_case("nq"));
                        if q && b.get(i) == Some(&b'\'') && b.get(i + 1).is_some_and(u8::is_ascii) {
                            let close = match b[i + 1] {
                                b'[' => ']',
                                b'{' => '}',
                                b'<' => '>',
                                b'(' => ')',
                                other => other as char,
                            };
                            self.state = State::Dollar(format!("{close}'"));
                            i += 2;
                            continue;
                        }
                        // E'...' strings take backslash escapes.
                        if self.flavor == Flavor::Postgres && word.eq_ignore_ascii_case("e") && b.get(i) == Some(&b'\'') {
                            self.state = State::Single(true);
                            i += 1;
                        } else {
                            self.word(word);
                        }
                        continue;
                    }
                    match c {
                        b'\'' => self.state = State::Single(false),
                        b'"' => self.state = State::Quoted(b'"'),
                        b'`' if self.flavor == Flavor::Sqlite => self.state = State::Quoted(b'`'),
                        b'[' if self.flavor != Flavor::Postgres => self.state = State::Quoted(b']'),
                        b'$' if self.flavor == Flavor::Postgres => {
                            if let Some(len) = dollar_tag(&b[i..]) {
                                self.state = State::Dollar(line[i..i + len].to_string());
                                i += len;
                                continue;
                            }
                        }
                        _ => {}
                    }
                }
                State::Single(escapes) => {
                    if c == b'\\' && *escapes {
                        i += 1;
                    } else if c == b'\'' {
                        // A doubled quote reopens the string at the next byte.
                        if b.get(i + 1) == Some(&b'\'') {
                            i += 1;
                        } else {
                            self.state = State::Normal;
                        }
                    }
                }
                State::Quoted(end) => {
                    if c == *end {
                        if b.get(i + 1) == Some(end) {
                            i += 1;
                        } else {
                            self.state = State::Normal;
                        }
                    }
                }
                State::Comment(depth) => {
                    let depth = *depth;
                    if c == b'*' && b.get(i + 1) == Some(&b'/') {
                        self.state = if depth == 1 { State::Normal } else { State::Comment(depth - 1) };
                        i += 1;
                    } else if c == b'/' && b.get(i + 1) == Some(&b'*') && self.flavor != Flavor::Sqlite {
                        self.state = State::Comment(depth + 1);
                        i += 1;
                    }
                }
                State::Dollar(tag) => {
                    if b[i..].starts_with(tag.as_bytes()) {
                        i += tag.len();
                        self.state = State::Normal;
                        continue;
                    }
                }
            }
            i += 1;
        }
        if let Some(s) = from {
            self.buf.push_str(&line[s..]);
        }
        out
    }

    /// Bytes of the statement still being collected.
    pub fn buffered(&self) -> usize {
        self.buf.len()
    }

    /// The last statement, when the script does not end with a separator.
    pub fn finish(&mut self) -> Option<String> {
        self.state = State::Normal;
        self.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn split(flavor: Flavor, script: &str) -> Vec<String> {
        let mut s = Splitter::new(flavor);
        let mut out: Vec<String> = script.split_inclusive('\n').flat_map(|l| s.push_line(l)).collect();
        out.extend(s.finish());
        out
    }

    #[test]
    fn postgres_quotes_and_bodies() {
        let script = "-- a ; comment\n/* and ; /* nested ; */ */\nSELECT ';', E'a\\';b', \"x;y\";\n\
                      CREATE FUNCTION f() RETURNS int AS $fn$\n SELECT 1; $$ ;\n$fn$ LANGUAGE sql;\n\
                      CREATE FUNCTION g() RETURNS int BEGIN ATOMIC\n SELECT CASE WHEN true THEN 1 END;\n SELECT 2;\nEND;\nSELECT 'it''s\nfine;';";
        let s = split(Flavor::Postgres, script);
        assert_eq!(s.len(), 4, "{s:#?}");
        assert_eq!(s[0], "SELECT ';', E'a\\';b', \"x;y\"");
        assert!(s[1].ends_with("$fn$ LANGUAGE sql"), "{}", s[1]);
        assert!(s[2].ends_with("SELECT 2;\nEND"), "{}", s[2]);
        assert_eq!(s[3], "SELECT 'it''s\nfine;'");
    }

    #[test]
    fn oracle_blocks() {
        let s = split(
            Flavor::Oracle,
            "SET DEFINE OFF;\nSELECT q'[;']' FROM dual;\nCREATE OR REPLACE PROCEDURE p IS\nBEGIN\n  NULL; -- /\nEND;\n/\n\
             CREATE TABLE t (a NUMBER);\nBEGIN\n  x := '\n/\n';\nEND;\n/\n",
        );
        assert_eq!(s.len(), 5, "{s:#?}");
        assert_eq!(s[1], "SELECT q'[;']' FROM dual");
        assert!(s[2].ends_with("END;") && s[4].contains("'\n/\n'"), "{s:#?}");
    }

    #[test]
    fn psql_output() {
        let s = split(Flavor::Postgres, "\\restrict abc\nSET x = 1;\nCOPY t (a) FROM stdin;\n1;\n\\.\nSELECT 2;\n");
        assert_eq!(s, ["SET x = 1", "COPY t (a) FROM stdin", "SELECT 2"]);
    }

    #[test]
    fn go_batches() {
        let s =
            split(Flavor::SqlServer, "-- head\nSELECT 'a\nGO\nb', [it's]\nGO\n\n-- only a comment\nGO\nSELECT 1; SELECT 2\ngo 2\nSELECT 3");
        assert_eq!(s, ["-- head\nSELECT 'a\nGO\nb', [it's]", "SELECT 1; SELECT 2", "SELECT 1; SELECT 2", "SELECT 3"]);
    }

    #[test]
    fn sqlite_triggers() {
        let s = split(
            Flavor::Sqlite,
            "CREATE TEMP TRIGGER t AFTER INSERT ON x BEGIN\n UPDATE y SET a = CASE WHEN 1 THEN 2 END;\n DELETE FROM z;\nEND;\nSELECT [a;], `b;`;\nBEGIN;\nCOMMIT;",
        );
        assert_eq!(s.len(), 4, "{s:#?}");
        assert!(s[0].ends_with("END"));
    }
}
