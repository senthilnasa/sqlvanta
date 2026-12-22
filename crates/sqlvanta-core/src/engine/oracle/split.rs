//! Split an Oracle script into statements, the way SQL*Plus and SQL Developer
//! do: SQL ends at `;`, PL/SQL (blocks and stored code) ends at a line that
//! holds only `/`. The few client commands that scripts commonly carry
//! (`SET SERVEROUTPUT`, `PROMPT`, `SPOOL`, ...) are dropped, and
//! `EXEC proc` becomes a block.

use crate::sql::splitter::Statement;

/// Words that may open a `SET` or other line that only SQL*Plus understands.
const SQLPLUS_SET: &[&str] = &[
    "SERVEROUTPUT",
    "DEFINE",
    "ECHO",
    "FEEDBACK",
    "HEADING",
    "LINESIZE",
    "PAGESIZE",
    "TRIMSPOOL",
    "TIMING",
    "SQLBLANKLINES",
    "VERIFY",
    "TERMOUT",
    "SCAN",
    "LONG",
    "WRAP",
    "TAB",
    "NUMWIDTH",
    "COLSEP",
    "NEWPAGE",
];

fn is_word(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c == b'$' || c == b'#' || c >= 0x80
}

/// Skip a string, quoted name or comment at `i`; `None` when there is none.
fn skip(b: &[u8], i: usize) -> Option<usize> {
    let n = b.len();
    let find =
        |from: usize, pat: &[u8]| b[from.min(n)..].windows(pat.len()).position(|w| w == pat).map(|p| from + p + pat.len()).unwrap_or(n);
    match b[i] {
        b'-' if b.get(i + 1) == Some(&b'-') => Some(b[i..].iter().position(|c| *c == b'\n').map(|p| i + p).unwrap_or(n)),
        b'/' if b.get(i + 1) == Some(&b'*') => Some(find(i + 2, b"*/")),
        b'\'' => {
            // q'[...]' and nq'{...}': a quote of the writer's choosing.
            let q = i > 0 && matches!(b[i - 1], b'q' | b'Q') && {
                let before = i.checked_sub(2).map(|p| b[p]);
                match before {
                    Some(b'n' | b'N') => i < 3 || !is_word(b[i - 3]),
                    Some(c) => !is_word(c),
                    None => true,
                }
            };
            if q {
                let open = *b.get(i + 1)?;
                let close = match open {
                    b'[' => b']',
                    b'{' => b'}',
                    b'<' => b'>',
                    b'(' => b')',
                    c => c,
                };
                return Some(find(i + 2, &[close, b'\'']));
            }
            let mut j = i + 1;
            while j < n {
                if b[j] == b'\'' {
                    if b.get(j + 1) == Some(&b'\'') {
                        j += 2;
                        continue;
                    }
                    return Some(j + 1);
                }
                j += 1;
            }
            Some(n)
        }
        b'"' => Some(find(i + 1, b"\"")),
        _ => None,
    }
}

/// Upper-case words from `i`, comments skipped, at most `max`.
fn words_from(script: &str, mut i: usize, max: usize) -> Vec<String> {
    let b = script.as_bytes();
    let mut out = Vec::new();
    while i < b.len() && out.len() < max {
        if b[i].is_ascii_whitespace() {
            i += 1;
        } else if let Some(j) = skip(b, i) {
            i = j;
        } else if is_word(b[i]) {
            let s = i;
            while i < b.len() && is_word(b[i]) {
                i += 1;
            }
            out.push(script[s..i].to_ascii_uppercase());
        } else {
            out.push(script[i..i + 1].to_string());
            i += 1;
        }
    }
    out
}

/// Whether the statement that starts at `i` is PL/SQL, so only `/` ends it.
pub(super) fn is_plsql(script: &str, i: usize) -> bool {
    let w = words_from(script, i, 8);
    let at = |k: usize| w.get(k).map(String::as_str).unwrap_or("");
    match at(0) {
        "BEGIN" | "DECLARE" => true,
        "<" => at(1) == "<",
        "WITH" => matches!(at(1), "FUNCTION" | "PROCEDURE"),
        "CREATE" => {
            let mut k = 1;
            if at(k) == "OR" && at(k + 1) == "REPLACE" {
                k += 2;
            }
            while matches!(at(k), "EDITIONABLE" | "NONEDITIONABLE" | "AND" | "RESOLVE" | "COMPILE" | "NOFORCE" | "FORCE") {
                k += 1;
            }
            matches!(at(k), "PROCEDURE" | "FUNCTION" | "PACKAGE" | "TRIGGER" | "TYPE" | "JAVA")
        }
        _ => false,
    }
}

/// Whether the line holding byte `i` is a `/` on its own.
fn slash_line(script: &str, i: usize) -> bool {
    let start = script[..i].rfind('\n').map(|p| p + 1).unwrap_or(0);
    let end = script[i..].find('\n').map(|p| i + p).unwrap_or(script.len());
    script[start..end].trim() == "/"
}

/// End of the client command starting at `i`, and the SQL it stands for.
fn client_command(script: &str, i: usize) -> Option<(usize, Option<String>)> {
    let end = script[i..].find('\n').map(|p| i + p).unwrap_or(script.len());
    let line = script[i..end].trim_end_matches(['\r', ' ', '\t', ';']);
    let mut it = line.split_whitespace();
    let first = it.next()?.to_ascii_uppercase();
    let second = it.next().unwrap_or("").to_ascii_uppercase();
    let drop = match first.as_str() {
        "SET" => SQLPLUS_SET.contains(&second.as_str()),
        "PROMPT" | "SPOOL" | "REM" | "REMARK" | "WHENEVER" => true,
        "SHOW" => matches!(second.as_str(), "ERR" | "ERRORS"),
        _ => false,
    };
    if drop {
        return Some((end, None));
    }
    if matches!(first.as_str(), "EXEC" | "EXECUTE") && second != "IMMEDIATE" && !second.is_empty() {
        let call = line[first.len()..].trim();
        return Some((end, Some(format!("BEGIN {call}; END;"))));
    }
    None
}

pub fn split(script: &str) -> Vec<Statement> {
    let b = script.as_bytes();
    let n = b.len();
    let mut out: Vec<Statement> = Vec::new();
    let mut i = 0;
    // Line number of `counted`.
    let (mut line, mut counted) = (1usize, 0usize);
    let mut push = |out: &mut Vec<Statement>, sql: String, start: usize, end: usize| {
        line += script[counted..start].matches('\n').count();
        counted = start;
        out.push(Statement { sql, start, end, line });
    };
    while i < n {
        if b[i].is_ascii_whitespace() || b[i] == b';' {
            i += 1;
            continue;
        }
        if b[i] == b'/' && slash_line(script, i) {
            i += 1;
            continue;
        }
        if matches!(b[i], b'-' | b'/') {
            if let Some(j) = skip(b, i) {
                i = j;
                continue;
            }
        }
        // A statement starts here.
        if let Some((end, sql)) = client_command(script, i) {
            if let Some(sql) = sql {
                push(&mut out, sql, i, end);
            }
            i = end;
            continue;
        }
        let start = i;
        let plsql = is_plsql(script, start);
        let mut j = i;
        let mut next = n;
        let mut end = n;
        while j < n {
            if let Some(k) = skip(b, j) {
                j = k;
                continue;
            }
            if b[j] == b'/' && slash_line(script, j) {
                end = j;
                next = j + 1;
                break;
            }
            if b[j] == b';' && !plsql {
                end = j;
                next = j + 1;
                break;
            }
            j += 1;
        }
        let sql = script[start..end].trim_end();
        if !sql.is_empty() {
            push(&mut out, sql.to_string(), start, start + sql.len());
        }
        i = next;
    }
    out
}

/// The statement holding byte `cursor`, or the one before it.
pub fn statement_at(script: &str, cursor: usize) -> Option<Statement> {
    split(script).into_iter().take_while(|s| s.start <= cursor).last()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sqls(s: &str) -> Vec<String> {
        split(s).into_iter().map(|s| s.sql).collect()
    }

    #[test]
    fn semicolons_strings_and_comments() {
        assert_eq!(sqls("select 'a;b' from dual; -- x;\nselect \"c;d\" from t;"), ["select 'a;b' from dual", "select \"c;d\" from t"]);
        assert_eq!(
            sqls("select q'[it's; ]' from dual;select nq'{;}' from dual"),
            ["select q'[it's; ]' from dual", "select nq'{;}' from dual"]
        );
        assert!(sqls("/* only ; */\n-- and\n/\n;").is_empty());
    }

    #[test]
    fn blocks_end_at_a_slash() {
        let s =
            "BEGIN\n  dbms_output.put_line('a/b;');\nEND;\n/\nselect 1 from dual;\ncreate or replace procedure p is\nbegin null; end;\n/\n";
        let v = sqls(s);
        assert_eq!(v.len(), 3, "{v:?}");
        assert!(v[0].ends_with("END;") && v[2].ends_with("end;"));
        assert_eq!(sqls("create table t (a int);\ncreate view v as select 1 x from dual\n/\n").len(), 2);
        let trigger = "CREATE OR REPLACE EDITIONABLE TRIGGER t BEFORE INSERT ON x FOR EACH ROW BEGIN :new.a := 1; END;\n/";
        assert_eq!(sqls(trigger).len(), 1);
    }

    #[test]
    fn client_commands() {
        let s = "SET SERVEROUTPUT ON\nset define off;\nPROMPT hi; there\nexec dbms_output.put_line('x');\nset transaction read only;\nshow errors\n";
        assert_eq!(sqls(s), ["BEGIN dbms_output.put_line('x'); END;", "set transaction read only"]);
    }

    #[test]
    fn lines_and_cursor() {
        let s = "select 1 from dual;\n\nselect 2\nfrom dual;\n";
        let v = split(s);
        assert_eq!((v[0].line, v[1].line), (1, 3));
        assert_eq!(statement_at(s, 25).unwrap().sql, "select 2\nfrom dual");
        assert_eq!(statement_at(s, 3).unwrap().sql, "select 1 from dual");
    }
}
