//! SQL syntax highlighting for the editor.

use std::ops::Range;

use egui::text::{LayoutJob, TextFormat};
use egui::{Color32, FontId};

use crate::theme::SyntaxColors;

pub const KEYWORDS: &[&str] = &[
    "ADD",
    "ALL",
    "ALTER",
    "ANALYZE",
    "AND",
    "AS",
    "ASC",
    "AUTO_INCREMENT",
    "BEGIN",
    "BETWEEN",
    "BIGINT",
    "BINARY",
    "BLOB",
    "BY",
    "CALL",
    "CASCADE",
    "CASE",
    "CHANGE",
    "CHAR",
    "CHARACTER",
    "CHECK",
    "COLLATE",
    "COLUMN",
    "COMMENT",
    "COMMIT",
    "CONSTRAINT",
    "CREATE",
    "CROSS",
    "CURRENT_TIMESTAMP",
    "DATABASE",
    "DATABASES",
    "DATE",
    "DATETIME",
    "DECIMAL",
    "DECLARE",
    "DEFAULT",
    "DEFINER",
    "DELETE",
    "DELIMITER",
    "DESC",
    "DESCRIBE",
    "DISTINCT",
    "DO",
    "DOUBLE",
    "DROP",
    "DUPLICATE",
    "EACH",
    "ELSE",
    "ELSEIF",
    "END",
    "ENGINE",
    "ENUM",
    "EVENT",
    "EVERY",
    "EXCEPT",
    "EXISTS",
    "EXPLAIN",
    "FALSE",
    "FETCH",
    "FLOAT",
    "FOR",
    "FOREIGN",
    "FROM",
    "FULL",
    "FULLTEXT",
    "FUNCTION",
    "GO",
    "GRANT",
    "GROUP",
    "HAVING",
    "IDENTITY",
    "IF",
    "IGNORE",
    "IN",
    "INDEX",
    "INNER",
    "INSERT",
    "INT",
    "INTEGER",
    "INTERSECT",
    "INTERVAL",
    "INTO",
    "IS",
    "JOIN",
    "JSON",
    "KEY",
    "KEYS",
    "KILL",
    "LEFT",
    "LIKE",
    "LIMIT",
    "LOCK",
    "LONGTEXT",
    "LOOP",
    "MEDIUMINT",
    "MODIFY",
    "NATURAL",
    "NOT",
    "NULL",
    "NUMERIC",
    "OFFSET",
    "ON",
    "OR",
    "ORDER",
    "OUTER",
    "OVER",
    "PARTITION",
    "PRIMARY",
    "PROCEDURE",
    "REFERENCES",
    "RENAME",
    "REPEAT",
    "REPLACE",
    "RESTRICT",
    "RETURN",
    "RETURNING",
    "RETURNS",
    "REVOKE",
    "RIGHT",
    "ROLLBACK",
    "ROW",
    "ROWS",
    "SAVEPOINT",
    "SCHEMA",
    "SELECT",
    "SEQUENCE",
    "SERIAL",
    "SET",
    "SHOW",
    "SMALLINT",
    "START",
    "TABLE",
    "TABLES",
    "TEMPORARY",
    "TEXT",
    "THEN",
    "TIME",
    "TIMESTAMP",
    "TINYINT",
    "TO",
    "TOP",
    "TRANSACTION",
    "TRIGGER",
    "TRUE",
    "TRUNCATE",
    "UNION",
    "UNIQUE",
    "UNLOCK",
    "UNSIGNED",
    "UPDATE",
    "USE",
    "USER",
    "USING",
    "VALUES",
    "VARCHAR",
    "VIEW",
    "WHEN",
    "WHERE",
    "WHILE",
    "WINDOW",
    "WITH",
];

pub const FUNCTIONS: &[&str] = &[
    "ABS",
    "AVG",
    "CAST",
    "CEIL",
    "COALESCE",
    "CONCAT",
    "CONCAT_WS",
    "CONVERT",
    "COUNT",
    "CURDATE",
    "DATE_ADD",
    "DATE_FORMAT",
    "DATE_SUB",
    "DATEDIFF",
    "FLOOR",
    "GROUP_CONCAT",
    "IFNULL",
    "ISNULL",
    "JSON_EXTRACT",
    "JSON_OBJECT",
    "LAG",
    "LEAD",
    "LENGTH",
    "LOWER",
    "LPAD",
    "LTRIM",
    "MAX",
    "MIN",
    "NOW",
    "NULLIF",
    "RANK",
    "ROUND",
    "ROW_NUMBER",
    "RTRIM",
    "STRING_AGG",
    "SUBSTRING",
    "SUM",
    "TRIM",
    "UPPER",
    "UUID",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tok {
    Keyword,
    Function,
    Str,
    Ident,
    Number,
    Comment,
    Operator,
    Text,
}

/// Split SQL text into highlighted spans (byte ranges).
pub fn tokenize(src: &str) -> Vec<(std::ops::Range<usize>, Tok)> {
    let b = src.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let start = i;
        let c = b[i];
        let tok = if c == b'-' && b.get(i + 1) == Some(&b'-') || c == b'#' {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            Tok::Comment
        } else if c == b'/' && b.get(i + 1) == Some(&b'*') {
            i += 2;
            while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(b.len());
            Tok::Comment
        } else if c == b'\'' || c == b'"' || c == b'`' || c == b'[' {
            let close = if c == b'[' { b']' } else { c };
            i += 1;
            while i < b.len() {
                if b[i] == b'\\' && c != b'`' && c != b'[' {
                    i += 2;
                    continue;
                }
                if b[i] == close {
                    i += 1;
                    if b.get(i) == Some(&close) {
                        i += 1;
                        continue;
                    }
                    break;
                }
                i += 1;
            }
            i = i.min(b.len());
            if c == b'\'' {
                Tok::Str
            } else {
                Tok::Ident
            }
        } else if c.is_ascii_digit() {
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'.') {
                i += 1;
            }
            Tok::Number
        } else if c.is_ascii_alphabetic() || c == b'_' || c == b'@' || c >= 0x80 {
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] == b'@' || b[i] == b'$' || b[i] >= 0x80) {
                i += 1;
            }
            let word = &src[start..i];
            let upper = word.to_ascii_uppercase();
            let next_paren = src[i..].trim_start().starts_with('(');
            if KEYWORDS.binary_search(&upper.as_str()).is_ok() {
                Tok::Keyword
            } else if next_paren || FUNCTIONS.contains(&upper.as_str()) && next_paren {
                Tok::Function
            } else {
                Tok::Text
            }
        } else if b"=<>!+-*/%,;().|&^~:".contains(&c) {
            i += 1;
            Tok::Operator
        } else {
            // Whitespace and anything else (advance a whole UTF-8 char).
            i += src[i..].chars().next().map(|ch| ch.len_utf8()).unwrap_or(1);
            Tok::Text
        };
        out.push((start..i, tok));
    }
    out
}

/// Spans of JSON with mongosh's additions: comments, unquoted names, regular
/// expressions and constructors such as `ObjectId("…")`.
pub fn tokenize_script(src: &str) -> Vec<(std::ops::Range<usize>, Tok)> {
    let b = src.as_bytes();
    let mut out: Vec<(std::ops::Range<usize>, Tok)> = Vec::new();
    let mut i = 0;
    let next_is = |i: usize, c: char| src[i..].trim_start().starts_with(c);
    // What came before decides whether "/" starts a regular expression.
    let mut value_next = true;
    while i < b.len() {
        let start = i;
        let c = b[i];
        let tok = if c == b'/' && b.get(i + 1) == Some(&b'/') {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            Tok::Comment
        } else if c == b'/' && b.get(i + 1) == Some(&b'*') {
            i = src[i + 2..].find("*/").map_or(b.len(), |n| i + 2 + n + 2);
            Tok::Comment
        } else if c == b'"' || c == b'\'' || c == b'/' && value_next {
            i += 1;
            while i < b.len() && b[i] != c && b[i] != b'\n' {
                i += if b[i] == b'\\' { 2 } else { 1 };
            }
            i = (i + 1).min(b.len());
            while !src.is_char_boundary(i) {
                i += 1;
            }
            // A quoted name before ":" is a key.
            if c != b'/' && next_is(i, ':') {
                Tok::Ident
            } else {
                Tok::Str
            }
        } else if c.is_ascii_digit() || c == b'-' && b.get(i + 1).is_some_and(u8::is_ascii_digit) {
            i += 1;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'.' || b[i] == b'+') {
                i += 1;
            }
            Tok::Number
        } else if c.is_ascii_alphabetic() || c == b'_' || c == b'$' || c >= 0x80 {
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] == b'$' || b[i] >= 0x80) {
                i += 1;
            }
            match &src[start..i] {
                "true" | "false" | "null" | "new" | "use" | "show" => Tok::Keyword,
                _ if next_is(i, '(') => Tok::Function,
                _ if next_is(i, ':') => Tok::Ident,
                _ => Tok::Text,
            }
        } else if b"{}[](),:.;".contains(&c) {
            i += 1;
            Tok::Operator
        } else {
            i += src[i..].chars().next().map_or(1, char::len_utf8);
            Tok::Text
        };
        if !matches!(tok, Tok::Comment) && !b[start].is_ascii_whitespace() {
            value_next = b"{[(,:".contains(&b[i - 1]);
        }
        out.push((start..i, tok));
    }
    out
}

/// Extra drawing of the editor on top of the syntax colors.
#[derive(Default)]
pub struct Marks {
    /// Byte positions of a matching bracket pair, with their background.
    pub brackets: Option<([usize; 2], Color32)>,
    /// Folded byte ranges, sorted and not overlapping.
    pub hidden: Vec<Range<usize>>,
    /// Width to add to the four spaces egui draws for a tab.
    pub tab_extra: f32,
    /// JSON and mongosh-like text instead of SQL.
    pub script: bool,
}

pub fn layout(src: &str, font: FontId, colors: &SyntaxColors) -> LayoutJob {
    layout_marked(src, font, colors, &Marks::default())
}

pub fn layout_marked(src: &str, font: FontId, colors: &SyntaxColors, marks: &Marks) -> LayoutJob {
    // Very large texts are not tokenized: the editor would stall.
    if src.len() > PLAIN_ABOVE {
        return LayoutJob::simple(src.to_string(), font, colors.text, f32::INFINITY);
    }
    let mut cuts: Vec<usize> = Vec::new();
    if let Some((pair, _)) = marks.brackets {
        cuts.extend(pair.iter().flat_map(|p| [*p, *p + 1]));
    }
    cuts.extend(marks.hidden.iter().flat_map(|r| [r.start, r.end]));
    if marks.tab_extra != 0.0 {
        cuts.extend(src.match_indices('\t').flat_map(|(i, _)| [i, i + 1]));
    }
    cuts.sort_unstable();
    cuts.dedup();

    let mut job = LayoutJob::default();
    let mut next = 0;
    let tokens = if marks.script { tokenize_script(src) } else { tokenize(src) };
    for (range, tok) in tokens {
        let color = match tok {
            Tok::Keyword => colors.keyword,
            Tok::Function => colors.function,
            Tok::Str => colors.string,
            Tok::Ident => colors.ident,
            Tok::Number => colors.number,
            Tok::Comment => colors.comment,
            Tok::Operator => colors.operator,
            Tok::Text => colors.text,
        };
        let mut from = range.start;
        while from < range.end {
            while next < cuts.len() && cuts[next] <= from {
                next += 1;
            }
            let to = cuts.get(next).copied().unwrap_or(range.end).min(range.end);
            let mut format = TextFormat::simple(font.clone(), color);
            let mut space = 0.0;
            if let Some((pair, back)) = marks.brackets {
                if pair.contains(&from) {
                    format.background = back;
                }
            }
            if marks.hidden.iter().any(|r| r.contains(&from)) {
                // Too small to see; the rows collapse.
                format.font_id = FontId::monospace(0.01);
                format.line_height = Some(0.01);
                format.color = Color32::TRANSPARENT;
                format.background = Color32::TRANSPARENT;
            } else if src.as_bytes()[from] == b'\t' {
                space = marks.tab_extra;
            }
            job.append(&src[from..to], space, format);
            from = to;
        }
    }
    job
}

/// Above this size the editor shows plain text without folding.
pub const PLAIN_ABOVE: usize = 300_000;

/// The bracket next to `cursor` and its partner, outside strings and comments.
pub fn matching_bracket(src: &str, cursor: usize) -> Option<[usize; 2]> {
    if src.len() > PLAIN_ABOVE {
        return None;
    }
    let brackets: Vec<(usize, u8)> = tokenize(src)
        .into_iter()
        .filter(|(r, t)| {
            *t == Tok::Operator && matches!(src.as_bytes()[r.start], b'(' | b')') || *t == Tok::Text && matches!(&src[r.clone()], "{" | "}")
        })
        .map(|(r, _)| (r.start, src.as_bytes()[r.start]))
        .chain(square_brackets(src))
        .collect();
    let mut brackets = brackets;
    brackets.sort_unstable();
    let at = brackets.iter().position(|b| b.0 + 1 == cursor).or_else(|| brackets.iter().position(|b| b.0 == cursor))?;
    let (pos, c) = brackets[at];
    let (partner, forward) = match c {
        b'(' => (b')', true),
        b')' => (b'(', false),
        b'{' => (b'}', true),
        b'}' => (b'{', false),
        b'[' => (b']', true),
        _ => (b'[', false),
    };
    let mut depth = 0;
    let rest: Box<dyn Iterator<Item = &(usize, u8)>> =
        if forward { Box::new(brackets[at + 1..].iter()) } else { Box::new(brackets[..at].iter().rev()) };
    for &(p, x) in rest {
        if x == c {
            depth += 1;
        } else if x == partner {
            if depth == 0 {
                return Some([pos.min(p), pos.max(p)]);
            }
            depth -= 1;
        }
    }
    None
}

/// `[` and `]` around expressions (SQL Server identifiers are one token).
fn square_brackets(src: &str) -> Vec<(usize, u8)> {
    tokenize(src)
        .into_iter()
        .filter(|(r, t)| *t == Tok::Ident && src.as_bytes()[r.start] == b'[' && src[r.clone()].ends_with(']') && r.len() > 1)
        .flat_map(|(r, _)| [(r.start, b'['), (r.end - 1, b']')])
        .collect()
}

/// Foldable blocks as `(first line, last line)`, from 0: brackets, BEGIN…END,
/// CASE, IF, loops and comments spanning more than two lines.
pub fn fold_regions(src: &str) -> Vec<(usize, usize)> {
    if src.len() > PLAIN_ABOVE {
        return Vec::new();
    }
    let tokens: Vec<(Range<usize>, Tok)> =
        tokenize(src).into_iter().filter(|(r, _)| !src[r.clone()].chars().all(char::is_whitespace)).collect();
    let starts: Vec<usize> = std::iter::once(0).chain(src.match_indices('\n').map(|(i, _)| i + 1)).collect();
    let line = |byte: usize| starts.partition_point(|s| *s <= byte) - 1;
    let word = |i: usize| tokens.get(i).map(|(r, _)| src[r.clone()].to_ascii_uppercase()).unwrap_or_default();

    let mut open: Vec<(bool, usize)> = Vec::new();
    let mut out = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        let (r, tok) = &tokens[i];
        let first = line(r.start);
        if *tok == Tok::Comment {
            out.push((first, line(r.end.saturating_sub(1))));
            i += 1;
            continue;
        }
        let statement_start =
            i == 0 || matches!(word(i - 1).as_str(), ";" | "BEGIN" | "THEN" | "ELSE" | "DO" | "LOOP" | "REPEAT" | ":" | "$$");
        match word(i).as_str() {
            "(" => open.push((true, first)),
            ")" => {
                if let Some(p) = open.iter().rposition(|o| o.0) {
                    out.push((open[p].1, first));
                    open.truncate(p);
                }
            }
            "BEGIN" if !matches!(word(i + 1).as_str(), "" | ";" | "TRANSACTION" | "WORK" | "TRAN") => open.push((false, first)),
            "CASE" => open.push((false, first)),
            "IF" | "WHILE" | "LOOP" | "REPEAT" if statement_start && word(i + 1) != "(" && word(i + 1) != "EXISTS" => {
                open.push((false, first))
            }
            "END" => {
                if let Some(p) = open.iter().rposition(|o| !o.0) {
                    out.push((open[p].1, first));
                    open.truncate(p);
                }
                if matches!(word(i + 1).as_str(), "IF" | "WHILE" | "LOOP" | "REPEAT" | "CASE") {
                    i += 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    out.retain(|(a, b)| b - a >= 2);
    out.sort_unstable_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
    out.dedup_by_key(|r| r.0);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keywords_sorted_for_binary_search() {
        let mut k = KEYWORDS.to_vec();
        k.sort();
        assert_eq!(k, KEYWORDS);
    }

    #[test]
    fn tokens_cover_input() {
        let s = "SELECT `a`, 'x''y', 12.5 -- c\nFROM t /* b */ WHERE n = NOW() AND ü = 1";
        let toks = tokenize(s);
        let mut pos = 0;
        for (r, _) in &toks {
            assert_eq!(r.start, pos);
            pos = r.end;
        }
        assert_eq!(pos, s.len());
        assert_eq!(toks[0].1, Tok::Keyword);
        assert!(toks.iter().any(|(r, t)| *t == Tok::Str && &s[r.clone()] == "'x''y'"));
        assert!(toks.iter().any(|(r, t)| *t == Tok::Function && &s[r.clone()] == "NOW"));
    }

    #[test]
    fn brackets_match_outside_strings() {
        let s = "f(a, ')', (b))";
        assert_eq!(matching_bracket(s, 2), Some([1, 13]));
        assert_eq!(matching_bracket(s, 14), Some([1, 13]));
        assert_eq!(matching_bracket(s, 10), Some([10, 12]));
        assert_eq!(matching_bracket("(", 1), None);
        assert_eq!(matching_bracket("a", 1), None);
    }

    #[test]
    fn blocks_fold() {
        let s = "BEGIN\n  IF x THEN\n    SELECT 1;\n  END IF;\n  SELECT (\n    2\n  );\nEND";
        assert_eq!(fold_regions(s), [(0, 7), (1, 3), (4, 6)]);
        assert!(fold_regions("BEGIN;\nSELECT 1;\nCOMMIT;").is_empty());
        assert_eq!(fold_regions("/*\n a\n*/\nSELECT IF(a,\n1,2)"), [(0, 2)]);
    }
}
