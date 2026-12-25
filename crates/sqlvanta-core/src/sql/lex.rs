//! Tokens of a statement as each server reads it, for the decisions of
//! [`super::classify`]. A difference from the server here can let a write
//! through a read-only connection, so anything doubtful is marked
//! [`Kind::Unsure`].

use crate::engine::Dialect;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    /// Keyword, plain identifier, variable or number, upper-cased.
    Word,
    /// Quoted identifier: its content, upper-cased.
    Name,
    /// String literal: its content, upper-cased.
    Str,
    /// One other character.
    Punct,
    /// Something this lexer cannot be certain about.
    Unsure,
}

#[derive(Debug, Clone)]
pub(super) struct Token {
    pub kind: Kind,
    pub text: String,
    /// Written as `"…"`, which MySQL reads as a name under `ANSI_QUOTES`.
    pub double: bool,
}

impl Token {
    pub fn is(&self, word: &str) -> bool {
        self.kind == Kind::Word && self.text == word
    }

    pub fn punct(&self, c: char) -> bool {
        self.kind == Kind::Punct && self.text.starts_with(c)
    }
}

/// The two points where the MySQL reading depends on the server.
#[derive(Debug, Clone, Copy)]
pub(super) struct Mode {
    /// `/*! … */` is run by this server (false: its version is older than the
    /// comment asks for, so it is skipped).
    pub executable_comments: bool,
    /// False under `sql_mode = NO_BACKSLASH_ESCAPES`.
    pub backslash: bool,
}

impl Default for Mode {
    fn default() -> Self {
        Self { executable_comments: true, backslash: true }
    }
}

struct Lexer {
    c: Vec<char>,
    i: usize,
    d: Dialect,
    mode: Mode,
    /// Inside an executable comment whose content is read as code.
    in_executable: bool,
    out: Vec<Token>,
}

pub(super) fn lex(sql: &str, d: Dialect, mode: Mode) -> Vec<Token> {
    let mut l = Lexer { c: sql.chars().collect(), i: 0, d, mode, in_executable: false, out: Vec::new() };
    while l.i < l.c.len() {
        l.step();
    }
    l.out
}

impl Lexer {
    fn at(&self, offset: usize) -> char {
        self.c.get(self.i + offset).copied().unwrap_or('\0')
    }

    fn starts(&self, s: &str) -> bool {
        s.chars().enumerate().all(|(k, ch)| self.at(k) == ch)
    }

    fn push(&mut self, kind: Kind, text: String) {
        self.out.push(Token { kind, text, double: false });
    }

    fn unsure(&mut self) {
        self.push(Kind::Unsure, String::new());
    }

    fn is_space(&self, c: char) -> bool {
        match self.d {
            // SQL Server also takes control and Unicode spaces.
            Dialect::SqlServer => c <= ' ' || (!c.is_ascii() && !c.is_alphanumeric()),
            _ => c <= ' ',
        }
    }

    fn is_word_start(&self, c: char) -> bool {
        match self.d {
            Dialect::SqlServer => c.is_alphanumeric() || matches!(c, '_' | '#' | '@'),
            Dialect::MySql => c.is_ascii_alphanumeric() || matches!(c, '_' | '@' | '$') || !c.is_ascii(),
            _ => c.is_ascii_alphanumeric() || c == '_' || !c.is_ascii(),
        }
    }

    fn is_word_part(&self, c: char) -> bool {
        self.is_word_start(c) || c == '$' || (self.d == Dialect::Oracle && c == '#')
    }

    fn line_comment_starts(&self) -> bool {
        match self.d {
            Dialect::MySql => self.at(0) == '#' || self.starts("--") && (self.at(2) <= ' ' || self.at(2) == '\x7f'),
            _ => self.starts("--"),
        }
    }

    fn step(&mut self) {
        let c = self.at(0);
        if self.is_space(c) {
            self.i += 1;
        } else if self.line_comment_starts() {
            self.line_comment();
        } else if self.starts("/*") {
            self.block_comment();
        } else if self.in_executable && self.starts("*/") {
            self.in_executable = false;
            self.i += 2;
        } else if c == '\'' {
            let escapes = self.d == Dialect::MySql && self.mode.backslash;
            self.quoted('\'', escapes, Kind::Str);
        } else if c == '"' {
            match self.d {
                Dialect::MySql => {
                    self.quoted('"', self.mode.backslash, Kind::Str);
                    if let Some(t) = self.out.last_mut() {
                        t.double = true;
                    }
                }
                _ => self.quoted('"', false, Kind::Name),
            }
        } else if c == '`' && matches!(self.d, Dialect::MySql | Dialect::Sqlite) {
            self.quoted('`', false, Kind::Name);
        } else if c == '[' && matches!(self.d, Dialect::SqlServer | Dialect::Sqlite) {
            self.quoted(']', false, Kind::Name);
        } else if c == '$' && self.d == Dialect::Postgres && self.dollar_quote() {
        } else if c.is_ascii_digit() {
            self.number();
        } else if self.is_word_start(c) {
            self.word();
        } else {
            self.push(Kind::Punct, c.to_string());
            self.i += 1;
        }
    }

    /// PostgreSQL and SQL Server end a `--` comment at CR as well as LF.
    fn line_comment(&mut self) {
        let cr_ends = matches!(self.d, Dialect::Postgres | Dialect::SqlServer);
        while self.i < self.c.len() && self.at(0) != '\n' && !(cr_ends && self.at(0) == '\r') {
            self.i += 1;
        }
    }

    fn block_comment(&mut self) {
        let executable = self.d == Dialect::MySql && (self.starts("/*!") || self.starts("/*M!"));
        if executable {
            self.executable_comment();
            return;
        }
        let nests = matches!(self.d, Dialect::Postgres | Dialect::SqlServer);
        let mut depth = 0;
        while self.i < self.c.len() {
            if self.starts("/*") && (nests || depth == 0) {
                depth += 1;
                self.i += 2;
            } else if self.starts("*/") {
                depth -= 1;
                self.i += 2;
                if depth == 0 {
                    return;
                }
            } else {
                self.i += 1;
            }
        }
        self.unsure();
    }

    /// Where the comment ends must not depend on whether the server runs it,
    /// so quotes and comments inside one are doubtful.
    fn executable_comment(&mut self) {
        self.i += if self.at(2) == 'M' { 4 } else { 3 };
        let mut end = self.i;
        while end < self.c.len() && !(self.c[end] == '*' && self.c.get(end + 1) == Some(&'/')) {
            end += 1;
        }
        let body: String = self.c[self.i.min(end)..end].iter().collect();
        if end >= self.c.len() || ["'", "\"", "`", "#", "--", "/*"].iter().any(|q| body.contains(q)) {
            self.unsure();
        }
        if self.mode.executable_comments {
            self.in_executable = true;
            while self.at(0).is_ascii_digit() {
                self.i += 1;
            }
        } else {
            self.i = (end + 2).min(self.c.len());
        }
    }

    /// From the opening quote to the closing one; a doubled closing quote
    /// stands for itself.
    fn quoted(&mut self, close: char, escapes: bool, kind: Kind) {
        self.i += 1;
        let mut text = String::new();
        while self.i < self.c.len() {
            let c = self.at(0);
            if escapes && c == '\\' {
                text.push(self.at(1));
                self.i += 2;
            } else if c == close && self.at(1) == close {
                text.push(c);
                self.i += 2;
            } else if c == close {
                self.i += 1;
                self.push(kind, text.to_uppercase());
                return;
            } else {
                text.push(c);
                self.i += 1;
            }
        }
        self.unsure();
    }

    /// PostgreSQL `$tag$ … $tag$`; false for `$1` and lone dollars.
    fn dollar_quote(&mut self) -> bool {
        let mut j = 1;
        while self.is_word_start(self.at(j)) && !(j == 1 && self.at(j).is_ascii_digit()) {
            j += 1;
        }
        if self.at(j) != '$' {
            return false;
        }
        let tag: Vec<char> = self.c[self.i..=self.i + j].to_vec();
        let body = self.i + tag.len();
        match self.c[body..].windows(tag.len()).position(|w| w == tag) {
            Some(p) => {
                let text: String = self.c[body..body + p].iter().collect();
                self.push(Kind::Str, text.to_uppercase());
                self.i = body + p + tag.len();
            }
            None => {
                self.unsure();
                self.i = self.c.len();
            }
        }
        true
    }

    /// A number ends where its digits do: `1delete` is two tokens.
    fn number(&mut self) {
        let start = self.i;
        if self.at(0) == '0' && matches!(self.at(1), 'x' | 'X') {
            self.i += 2;
            while self.at(0).is_ascii_hexdigit() {
                self.i += 1;
            }
        } else {
            self.digits();
            if self.at(0) == '.' {
                self.i += 1;
                self.digits();
            }
            let sign = usize::from(matches!(self.at(1), '+' | '-'));
            // SQL Server accepts an exponent without digits.
            if matches!(self.at(0), 'e' | 'E') && (self.d == Dialect::SqlServer || self.at(1 + sign).is_ascii_digit()) {
                self.i += 1 + sign;
                self.digits();
            }
        }
        let text = self.c[start..self.i].iter().collect::<String>().to_uppercase();
        self.push(Kind::Word, text);
    }

    fn digits(&mut self) {
        while self.at(0).is_ascii_digit() {
            self.i += 1;
        }
    }

    fn word(&mut self) {
        let start = self.i;
        while self.i < self.c.len() && self.is_word_part(self.at(0)) {
            self.i += 1;
        }
        let text = self.c[start..self.i].iter().collect::<String>().to_uppercase();
        // E'…' has backslash escapes on PostgreSQL, q'[…]' its own end on Oracle.
        if self.at(0) == '\'' && self.d == Dialect::Postgres && text == "E" {
            self.escape_string();
        } else if self.at(0) == '\'' && self.d == Dialect::Oracle && matches!(text.as_str(), "Q" | "NQ") {
            self.q_string();
        } else {
            self.push(Kind::Word, text);
        }
    }

    /// An `E` string, with the pieces that follow it on later lines: they are
    /// part of it and keep its escapes.
    fn escape_string(&mut self) {
        loop {
            self.quoted('\'', true, Kind::Str);
            let mut j = 0;
            while self.at(j) <= ' ' && self.i + j < self.c.len() {
                j += 1;
            }
            let newline = (0..j).any(|k| matches!(self.at(k), '\n' | '\r'));
            if !newline || self.at(j) != '\'' {
                return;
            }
            self.i += j;
        }
    }

    fn q_string(&mut self) {
        let close = match self.at(1) {
            '[' => ']',
            '{' => '}',
            '<' => '>',
            '(' => ')',
            other => other,
        };
        let body = self.i + 2;
        let found = self.c.get(body..).and_then(|rest| rest.windows(2).position(|w| w[0] == close && w[1] == '\''));
        match found {
            Some(p) => {
                let text: String = self.c[body..body + p].iter().collect();
                self.push(Kind::Str, text.to_uppercase());
                self.i = body + p + 2;
            }
            None => {
                self.unsure();
                self.i = self.c.len();
            }
        }
    }
}
