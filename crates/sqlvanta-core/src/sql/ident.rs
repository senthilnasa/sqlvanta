//! Quoting of identifiers and literals for SQL that the application
//! generates itself (DDL, dumps, sync scripts).
//!
//! Row data is always sent as bound parameters; these helpers are used only
//! where MySQL does not accept placeholders (identifiers, DDL defaults,
//! comments, dump files).

/// Quote an identifier with backticks, doubling embedded backticks.
///
/// ```
/// use sqlvanta_core::sql::quote_ident;
/// assert_eq!(quote_ident("users"), "`users`");
/// assert_eq!(quote_ident("we`ird"), "`we``ird`");
/// ```
pub fn quote_ident(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 2);
    out.push('`');
    for c in name.chars() {
        if c == '`' {
            out.push('`');
        }
        out.push(c);
    }
    out.push('`');
    out
}

/// Words that must stay quoted when used as a name.
const RESERVED: &str = "add all alter analyze and as asc before between bigint binary blob both by cascade case change char character \
check collate column condition constraint continue convert create cross cube current_date current_time current_timestamp \
current_user cursor database databases day_hour dec decimal declare default delayed delete desc describe distinct div double \
drop dual each else elseif enclosed escaped except exists exit explain false fetch float for force foreign from fulltext \
function generated get grant group grouping groups having if ignore in index infile inner inout insensitive insert int \
integer intersect interval into is iterate join key keys kill lag last_value lateral lead leading leave left like limit \
linear lines load localtime lock long loop match maxvalue mod modifies natural not null numeric of on optimize option \
optionally or order out outer outfile over partition precision primary procedure purge range rank read reads real recursive \
references regexp release rename repeat replace require resignal restrict return revoke right rlike row rows row_number \
schema schemas select sensitive separator set show signal smallint spatial specific sql sqlexception sqlstate sqlwarning \
ssl starting stored straight_join system table terminated then tinyint to trailing trigger true undo union unique unlock \
unsigned update usage use using utc_date utc_time utc_timestamp values varbinary varchar varying virtual when where while \
window with write xor year_month zerofill returning user offset";

/// Drop the backquotes around names that do not need them, leaving strings,
/// comments and reserved words as they are.
///
/// ```
/// use sqlvanta_core::sql::ident::unquote_plain;
/// assert_eq!(unquote_plain("SELECT `id`, `order`, 'a`b`' FROM `shop`.`t 1`"), "SELECT id, `order`, 'a`b`' FROM shop.`t 1`");
/// ```
pub fn unquote_plain(sql: &str) -> String {
    let plain = |s: &str| {
        !s.is_empty()
            && !s.starts_with(|c: char| c.is_ascii_digit())
            && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            && !RESERVED.split_whitespace().any(|r| r.eq_ignore_ascii_case(s))
    };
    let mut out = String::with_capacity(sql.len());
    let mut rest = sql;
    while let Some(c) = rest.chars().next() {
        let mut take = c.len_utf8();
        if matches!(c, '\'' | '"' | '`') {
            let mut chars = rest.char_indices().skip(1).peekable();
            while let Some((i, d)) = chars.next() {
                if d == '\\' && c != '`' {
                    chars.next();
                } else if d == c {
                    if chars.peek().map(|p| p.1) == Some(c) {
                        chars.next();
                    } else {
                        take = i + 1;
                        break;
                    }
                }
                take = rest.len();
            }
        } else if rest.starts_with("--") || c == '#' {
            take = rest.find('\n').unwrap_or(rest.len());
        } else if let Some(body) = rest.strip_prefix("/*") {
            take = body.find("*/").map_or(rest.len(), |i| i + 4);
        }
        let (token, tail) = rest.split_at(take);
        match token.strip_prefix('`').and_then(|t| t.strip_suffix('`')) {
            Some(name) if plain(name) => out.push_str(name),
            _ => out.push_str(token),
        }
        rest = tail;
    }
    out
}

/// `` `db`.`table` ``
pub fn qualified(db: &str, object: &str) -> String {
    format!("{}.{}", quote_ident(db), quote_ident(object))
}

/// Makes the MySQL or MariaDB session read `\` in strings as an escape, which
/// the SQL written by the program relies on: with `NO_BACKSLASH_ESCAPES` every
/// backslash would be stored twice. The mode name is split so that statement
/// splitters do not take this for switching it on.
pub const BACKSLASH_ESCAPES_ON: &str = "SET SESSION sql_mode = REPLACE(@@sql_mode, CONCAT('NO_BACKSLASH', '_ESCAPES'), '')";

/// Quote a string literal so that it is safe whether or not the server runs
/// with `NO_BACKSLASH_ESCAPES`: single quotes are doubled and backslashes are
/// escaped, and control characters that would corrupt a dump file are
/// written as escapes.
///
/// ```
/// use sqlvanta_core::sql::quote_literal;
/// assert_eq!(quote_literal("it's"), "'it''s'");
/// assert_eq!(quote_literal("a\\b"), "'a\\\\b'");
/// ```
pub fn quote_literal(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('\'');
    for c in value.chars() {
        match c {
            '\'' => out.push_str("''"),
            '\\' => out.push_str("\\\\"),
            '\0' => out.push_str("\\0"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\u{1a}' => out.push_str("\\Z"),
            c => out.push(c),
        }
    }
    out.push('\'');
    out
}

/// Hex literal for binary data: `X'DEADBEEF'` (or `''` for empty input).
pub fn hex_literal(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return "''".into();
    }
    let mut out = String::with_capacity(bytes.len() * 2 + 3);
    out.push_str("X'");
    for b in bytes {
        out.push_str(&format!("{b:02X}"));
    }
    out.push('\'');
    out
}

/// Validate a user-supplied identifier for objects the application creates.
/// MySQL allows almost anything inside backticks, so this only rejects what
/// MySQL itself rejects: empty names, names over 64 characters, names ending
/// in a space, and NUL characters.
pub fn validate_ident(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("Name cannot be empty".into());
    }
    if name.chars().count() > 64 {
        return Err("Name cannot be longer than 64 characters".into());
    }
    if name.ends_with(' ') {
        return Err("Name cannot end with a space".into());
    }
    if name.contains('\0') {
        return Err("Name cannot contain NUL characters".into());
    }
    Ok(())
}

/// Validate a column data type typed by the user, e.g. `varchar(255)` or
/// `decimal(10,2) unsigned`. Data types cannot be bound as parameters, so the
/// grammar is restricted to letters, digits, spaces, parentheses, commas and
/// quoted enum/set members.
pub fn validate_data_type(ty: &str) -> Result<(), String> {
    let t = ty.trim();
    if t.is_empty() {
        return Err("Data type cannot be empty".into());
    }
    let mut in_quote = false;
    let mut chars = t.chars().peekable();
    while let Some(c) = chars.next() {
        if in_quote {
            if c == '\'' {
                if chars.peek() == Some(&'\'') {
                    chars.next();
                } else {
                    in_quote = false;
                }
            }
            continue;
        }
        match c {
            '\'' => in_quote = true,
            c if c.is_ascii_alphanumeric() => {}
            ' ' | '(' | ')' | ',' | '_' => {}
            other => return Err(format!("Invalid character '{other}' in data type")),
        }
    }
    if in_quote {
        return Err("Unterminated quote in data type".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idents() {
        assert_eq!(quote_ident(""), "``");
        assert_eq!(quote_ident("a``b"), "`a````b`");
        assert_eq!(qualified("d", "t"), "`d`.`t`");
    }

    #[test]
    fn literals_cannot_break_out() {
        let evil = "x'); DROP TABLE users; --";
        let q = quote_literal(evil);
        assert_eq!(q, "'x''); DROP TABLE users; --'");
        let evil2 = "\\'; DROP";
        assert_eq!(quote_literal(evil2), "'\\\\''; DROP'");
    }

    #[test]
    fn hex() {
        assert_eq!(hex_literal(&[0xde, 0xad]), "X'DEAD'");
        assert_eq!(hex_literal(&[]), "''");
    }

    #[test]
    fn data_types() {
        assert!(validate_data_type("varchar(255)").is_ok());
        assert!(validate_data_type("decimal(10, 2) unsigned").is_ok());
        assert!(validate_data_type("enum('a','b''c')").is_ok());
        assert!(validate_data_type("int; drop table x").is_err());
        assert!(validate_data_type("enum('a").is_err());
        assert!(validate_data_type("").is_err());
    }

    #[test]
    fn ident_validation() {
        assert!(validate_ident("ok").is_ok());
        assert!(validate_ident("").is_err());
        assert!(validate_ident("trailing ").is_err());
        assert!(validate_ident(&"x".repeat(65)).is_err());
    }
}
