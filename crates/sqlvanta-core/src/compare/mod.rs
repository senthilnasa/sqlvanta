//! Schema and data comparison between two databases (possibly on two
//! different servers).
//!
//! * [`schema`]: structural diff of two MySQL / MariaDB databases plus a
//!   synchronisation script, and the result types of every engine.
//! * [`generic`]: the same for PostgreSQL, SQL Server and SQLite;
//!   [`compare_databases`] serves every engine.
//! * [`data`]: row-level diff of one table by primary key plus
//!   `INSERT` / `UPDATE` / `DELETE` statements.

pub mod data;
pub mod generic;
pub mod schema;
pub mod sync;

pub use data::{compare_table, DataCompareOptions, DataDiff, TableSpec};
pub use generic::compare_databases;
pub use schema::{compare_schemas, ChildDiff, DiffItem, DiffKind, DiffStatus, SchemaCompareOptions, SchemaDiff};

/// MySQL `LIKE` matching, case-insensitive: `%` is any run of characters, `_`
/// one character, and a backslash makes the next character literal.
pub fn like_match(pattern: &str, text: &str) -> bool {
    // `None` = `%`, `Some(None)` = `_`.
    let mut pat: Vec<Option<Option<char>>> = Vec::new();
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        pat.push(match c {
            '%' => None,
            '_' => Some(None),
            '\\' => Some(chars.next().or(Some('\\'))),
            c => Some(Some(c)),
        });
    }
    let text: Vec<char> = text.chars().collect();
    let same = |a: char, b: char| a == b || a.to_lowercase().eq(b.to_lowercase());
    let (mut p, mut t, mut back) = (0, 0, None);
    while t < text.len() {
        match pat.get(p) {
            Some(None) => {
                back = Some((p, t));
                p += 1;
            }
            Some(Some(c)) if c.is_none_or(|c| same(c, text[t])) => {
                p += 1;
                t += 1;
            }
            _ => match back {
                Some((bp, bt)) => {
                    p = bp + 1;
                    t = bt + 1;
                    back = Some((bp, bt + 1));
                }
                None => return false,
            },
        }
    }
    pat[p..].iter().all(Option::is_none)
}

#[cfg(test)]
mod tests {
    use super::like_match;

    #[test]
    fn like() {
        assert!(like_match("user%", "Users"));
        assert!(like_match("%_log", "app_log"));
        assert!(like_match("a\\_b", "a_b"));
        assert!(!like_match("a\\_b", "axb"));
        assert!(like_match("a_b", "axb"));
        assert!(like_match("100\\%", "100%"));
        assert!(!like_match("user", "users"));
        assert!(like_match("%", ""));
        assert!(like_match("a%b%c", "a-b-b-c"));
    }
}
