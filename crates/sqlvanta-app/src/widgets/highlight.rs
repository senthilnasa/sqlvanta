//! SQL syntax highlighting for the editor.

use egui::text::{LayoutJob, TextFormat};
use egui::FontId;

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

pub fn layout(src: &str, font: FontId, colors: &SyntaxColors) -> LayoutJob {
    let mut job = LayoutJob::default();
    for (range, tok) in tokenize(src) {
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
        job.append(&src[range], 0.0, TextFormat::simple(font.clone(), color));
    }
    job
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
}
