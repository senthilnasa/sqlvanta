//! Renaming views and triggers on PostgreSQL, SQL Server, SQLite and Oracle.
//! (MySQL views are renamed with `RENAME TABLE`, its triggers by
//! [`super::ops::rename_trigger`].)

use std::ops::Range;

use super::meta::ObjectKind;
use super::{CancelToken, ExecOptions};
use crate::engine::{unsupported, Connection, Dialect};
use crate::sql::ident::validate_ident;
use crate::{Error, Result};

/// Rename the view or trigger `from` of `db`. `table` is the table of a
/// trigger, when known (PostgreSQL trigger names are only unique per table).
pub async fn rename(c: &mut Connection, kind: ObjectKind, db: &str, table: Option<&str>, from: &str, to: &str) -> Result<()> {
    if !matches!(kind, ObjectKind::View | ObjectKind::Trigger) {
        return Err(Error::invalid("Only views and triggers are renamed this way"));
    }
    validate_ident(to).map_err(Error::invalid)?;
    match c.dialect() {
        Dialect::Postgres => {
            let sql = match kind {
                ObjectKind::View => pg_view_sql(db, from, to),
                _ => {
                    let table = pg_trigger_table(c, db, table, from).await?;
                    pg_trigger_sql(db, &table, from, to)
                }
            };
            run(c, &sql).await
        }
        Dialect::SqlServer => mssql(c, kind, db, from, to).await,
        Dialect::Sqlite => sqlite(c, kind, db, from, to).await,
        Dialect::Oracle => oracle(c, kind, db, from, to).await,
        Dialect::MySql => Err(unsupported(c.kind(), "renaming views and triggers this way")),
    }
}

/// Run one statement and return the first column of its rows.
async fn query(c: &mut Connection, sql: &str) -> Result<Vec<Vec<Option<String>>>> {
    let mut rows = Vec::new();
    for o in c.execute_script(sql, &ExecOptions::default(), &CancelToken::new(), |_, _| {}).await {
        if let Some(e) = o.error {
            return Err(Error::invalid(e));
        }
        for set in o.result_sets {
            rows.extend(set.rows.iter().map(|r| r.iter().map(|c| c.as_text()).collect()));
        }
    }
    Ok(rows)
}

async fn run(c: &mut Connection, sql: &str) -> Result<()> {
    query(c, sql).await.map(drop)
}

// ---------------------------------------------------------------------------
// PostgreSQL
// ---------------------------------------------------------------------------

fn pg_view_sql(db: &str, from: &str, to: &str) -> String {
    let d = Dialect::Postgres;
    format!("ALTER VIEW {} RENAME TO {}", d.qualified(db, from), d.quote_ident(to))
}

fn pg_trigger_sql(db: &str, table: &str, from: &str, to: &str) -> String {
    let d = Dialect::Postgres;
    format!("ALTER TRIGGER {} ON {} RENAME TO {}", d.quote_ident(from), d.qualified(db, table), d.quote_ident(to))
}

async fn pg_trigger_table(c: &mut Connection, db: &str, table: Option<&str>, name: &str) -> Result<String> {
    if let Some(t) = table {
        return Ok(t.to_string());
    }
    let tables: Vec<String> = c.list_objects(db).await?.triggers.into_iter().filter(|t| t.name == name).map(|t| t.table).collect();
    match tables.as_slice() {
        [t] => Ok(t.clone()),
        [] => Err(Error::invalid(format!("Trigger {name} not found"))),
        _ => Err(Error::invalid(format!("Several tables have a trigger {name}: rename it from the table's Triggers folder"))),
    }
}

// ---------------------------------------------------------------------------
// SQL Server
// ---------------------------------------------------------------------------

/// `sp_rename` keeps the old name in the stored definition, so the object is
/// then altered to its own definition under the new name. Both in one
/// transaction; permissions and the triggers of a view stay.
async fn mssql(c: &mut Connection, kind: ObjectKind, db: &str, from: &str, to: &str) -> Result<()> {
    if to.contains('.') {
        return Err(Error::invalid("The new name cannot contain a dot"));
    }
    let d = Dialect::SqlServer;
    let lit = |v: &str| format!("N{}", d.quote_literal(v));
    let (schema, name) = from.split_once('.').unwrap_or(("dbo", from));
    let object = format!("{}.{}", d.quote_ident(schema), d.quote_ident(name));
    let dbq = d.quote_ident(db);
    let rows = query(
        c,
        &format!(
            "SELECT m.definition, m.uses_ansi_nulls, m.uses_quoted_identifier, \
             (SELECT COUNT(*) FROM {dbq}.sys.indexes i WHERE i.object_id = o.object_id AND i.index_id > 0) \
             FROM {dbq}.sys.objects o JOIN {dbq}.sys.schemas s ON s.schema_id = o.schema_id \
             JOIN {dbq}.sys.sql_modules m ON m.object_id = o.object_id \
             WHERE s.name = {} AND o.name = {} AND o.type = '{}'",
            lit(schema),
            lit(name),
            if kind == ObjectKind::View { "V" } else { "TR" }
        ),
    )
    .await?;
    let row = rows.first().ok_or_else(|| Error::invalid(format!("{} {from} not found", kind.keyword())))?;
    let definition = row[0].as_deref().ok_or_else(|| {
        Error::invalid(format!("The definition of {from} is encrypted or you lack the privileges to view it: it cannot be renamed"))
    })?;
    if kind == ObjectKind::View && row[3].as_deref() != Some("0") {
        return Err(Error::invalid("An indexed view would lose its indexes when renamed. Drop the indexes first"));
    }
    let new_name = format!("{}.{}", d.quote_ident(schema), d.quote_ident(to));
    let alter = alter_definition(definition, kind.keyword(), &new_name)
        .ok_or_else(|| Error::invalid(format!("Cannot read the definition of {from}")))?;
    // The definition is compiled with the settings it was created with.
    let off: Vec<&str> = [("ANSI_NULLS", &row[1]), ("QUOTED_IDENTIFIER", &row[2])]
        .into_iter()
        .filter(|(_, on)| matches!(on.as_deref(), Some("0" | "false")))
        .map(|(option, _)| option)
        .collect();
    let steps = [
        format!("EXEC {dbq}.sys.sp_rename {}, {}, N'OBJECT'", lit(&object), lit(to)),
        format!("EXEC {dbq}.sys.sp_executesql {}", lit(&alter)),
    ];
    for option in &off {
        run(c, &format!("SET {option} OFF")).await?;
    }
    let mut result = run(c, "BEGIN TRANSACTION").await;
    for step in &steps {
        if result.is_ok() {
            result = run(c, step).await;
        }
    }
    let end = if result.is_ok() { "COMMIT TRANSACTION" } else { "IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION" };
    let ended = run(c, end).await;
    for option in &off {
        run(c, &format!("SET {option} ON")).await?;
    }
    result.and(ended)
}

// ---------------------------------------------------------------------------
// SQLite
// ---------------------------------------------------------------------------

/// SQLite has no rename for views and triggers: drop and create again, with
/// the `INSTEAD OF` triggers that dropping a view takes along.
async fn sqlite(c: &mut Connection, kind: ObjectKind, db: &str, from: &str, to: &str) -> Result<()> {
    let d = Dialect::Sqlite;
    let ddl = c.show_create(kind, db, from).await?;
    let mut triggers = Vec::new();
    if kind == ObjectKind::View {
        let sql = format!(
            "SELECT sql FROM {}.sqlite_master WHERE type = 'trigger' AND lower(tbl_name) = lower({})",
            d.quote_ident(db),
            d.quote_literal(from)
        );
        triggers = query(c, &sql).await?.into_iter().filter_map(|mut r| r.swap_remove(0)).collect();
    }
    let steps = sqlite_statements(kind, db, from, to, &ddl, &triggers)?;
    // A savepoint also works inside a transaction that is already open.
    run(c, "SAVEPOINT sqlvanta_rename").await?;
    for step in &steps {
        if let Err(e) = run(c, step).await {
            run(c, "ROLLBACK TO sqlvanta_rename").await?;
            run(c, "RELEASE sqlvanta_rename").await?;
            return Err(e);
        }
    }
    run(c, "RELEASE sqlvanta_rename").await
}

fn sqlite_statements(kind: ObjectKind, db: &str, from: &str, to: &str, ddl: &str, triggers: &[String]) -> Result<Vec<String>> {
    let d = Dialect::Sqlite;
    let unreadable = || Error::invalid(format!("Cannot read the definition of {from}"));
    let keyword = kind.keyword();
    let create = replace_name(ddl, keyword, &d.qualified(db, to)).ok_or_else(unreadable)?;
    let mut steps = vec![format!("DROP {keyword} {}", d.qualified(db, from)), create];
    for trigger in triggers {
        let on = replace_name(trigger, "ON", &d.quote_ident(to)).ok_or_else(unreadable)?;
        // The trigger must be created in the same database as its view.
        let name = name_after(&on, "TRIGGER").ok_or_else(unreadable)?;
        let bare = last_part(&on[name.clone()]).to_string();
        steps.push(format!("{}{}.{bare}{}", &on[..name.start], d.quote_ident(db), &on[name.end..]));
    }
    Ok(steps)
}

// ---------------------------------------------------------------------------
// Oracle
// ---------------------------------------------------------------------------

async fn oracle(c: &mut Connection, kind: ObjectKind, db: &str, from: &str, to: &str) -> Result<()> {
    let to = Dialect::Oracle.new_name(to);
    if kind == ObjectKind::View {
        // RENAME only works on the objects of one's own schema.
        let rows = query(c, "SELECT SYS_CONTEXT('USERENV', 'SESSION_USER'), SYS_CONTEXT('USERENV', 'CURRENT_SCHEMA') FROM dual").await?;
        if !rows.first().is_some_and(|r| r.iter().all(|v| v.as_deref() == Some(db))) {
            return Err(Error::invalid(format!("Oracle renames views only in your own schema: connect as {db}")));
        }
    }
    run(c, &oracle_sql(kind, db, from, &to)).await
}

fn oracle_sql(kind: ObjectKind, db: &str, from: &str, to: &str) -> String {
    let d = Dialect::Oracle;
    match kind {
        ObjectKind::View => format!("RENAME {} TO {}", d.quote_ident(from), d.quote_ident(to)),
        _ => format!("ALTER TRIGGER {} RENAME TO {}", d.qualified(db, from), d.quote_ident(to)),
    }
}

// ---------------------------------------------------------------------------
// Finding names in stored definitions
// ---------------------------------------------------------------------------

/// Byte ranges of the tokens of `sql` outside comments: words, quoted names,
/// strings and single punctuation characters.
fn tokens(sql: &str) -> Vec<Range<usize>> {
    let b = sql.as_bytes();
    let word = |c: u8| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'$' | b'#' | b'@') || c >= 0x80;
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let start = i;
        match b[i] {
            b'-' if b.get(i + 1) == Some(&b'-') => {
                i = sql[i..].find('\n').map_or(b.len(), |p| i + p + 1);
                continue;
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                // T-SQL block comments nest.
                let mut depth = 0;
                while i < b.len() {
                    if b[i..].starts_with(b"/*") {
                        depth += 1;
                        i += 2;
                    } else if b[i..].starts_with(b"*/") {
                        depth -= 1;
                        i += 2;
                        if depth == 0 {
                            break;
                        }
                    } else {
                        i += 1;
                    }
                }
                continue;
            }
            q @ (b'\'' | b'"' | b'`' | b'[') => {
                let close = if q == b'[' { b']' } else { q };
                i += 1;
                while i < b.len() {
                    if b[i] == close {
                        // A doubled closing quote stands for itself.
                        if b.get(i + 1) != Some(&close) {
                            i += 1;
                            break;
                        }
                        i += 1;
                    }
                    i += 1;
                }
            }
            c if word(c) => {
                while i < b.len() && word(b[i]) {
                    i += 1;
                }
            }
            c => {
                i += 1;
                if c.is_ascii_whitespace() {
                    continue;
                }
            }
        }
        out.push(start..i);
    }
    out
}

/// The (possibly qualified) name that follows the first `keyword`.
fn name_after(sql: &str, keyword: &str) -> Option<Range<usize>> {
    let t = tokens(sql);
    let is = |i: usize, word: &str| t.get(i).is_some_and(|r| sql[r.clone()].eq_ignore_ascii_case(word));
    let mut at = (0..t.len()).find(|&i| is(i, keyword))? + 1;
    if is(at, "IF") && is(at + 1, "NOT") && is(at + 2, "EXISTS") {
        at += 3;
    }
    let mut name = t.get(at)?.clone();
    while is(at + 1, ".") {
        at += 2;
        name.end = t.get(at)?.end;
    }
    Some(name)
}

fn replace_name(sql: &str, keyword: &str, replacement: &str) -> Option<String> {
    let name = name_after(sql, keyword)?;
    Some(format!("{}{replacement}{}", &sql[..name.start], &sql[name.end..]))
}

/// The last part of a qualified name, as written.
fn last_part(name: &str) -> &str {
    tokens(name).last().map_or(name, |r| &name[r.clone()])
}

/// A stored `CREATE [OR ALTER]` definition as `ALTER`, under another name.
fn alter_definition(definition: &str, keyword: &str, new_name: &str) -> Option<String> {
    let renamed = replace_name(definition, keyword, new_name)?;
    let t = tokens(&renamed);
    let word = |i: usize| t.get(i).map(|r| renamed[r.clone()].to_ascii_uppercase()).unwrap_or_default();
    let create = (0..t.len()).find(|&i| word(i) == "CREATE")?;
    let end = if word(create + 1) == "OR" && word(create + 2) == "ALTER" { t[create + 2].end } else { t[create].end };
    Some(format!("{}ALTER{}", &renamed[..t[create].start], &renamed[end..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_statements() {
        assert_eq!(pg_view_sql("s", "v", "w\"x"), "ALTER VIEW \"s\".\"v\" RENAME TO \"w\"\"x\"");
        assert_eq!(pg_trigger_sql("s", "t", "a", "b"), "ALTER TRIGGER \"a\" ON \"s\".\"t\" RENAME TO \"b\"");
        assert_eq!(oracle_sql(ObjectKind::View, "APP", "V", "W"), "RENAME \"V\" TO \"W\"");
        assert_eq!(oracle_sql(ObjectKind::Trigger, "APP", "A", "B"), "ALTER TRIGGER \"APP\".\"A\" RENAME TO \"B\"");
    }

    #[test]
    fn definitions_get_the_new_name() {
        let d = "-- CREATE VIEW old\n/* view /* nested */ x */ CREATE   VIEW [dbo] . [o]]ld] AS SELECT 'create view' AS c";
        assert_eq!(
            alter_definition(d, "VIEW", "[dbo].[new]").unwrap(),
            "-- CREATE VIEW old\n/* view /* nested */ x */ ALTER   VIEW [dbo].[new] AS SELECT 'create view' AS c"
        );
        assert_eq!(
            alter_definition("create or alter trigger t ON dbo.x AFTER INSERT AS RETURN", "TRIGGER", "[dbo].[u]").unwrap(),
            "ALTER trigger [dbo].[u] ON dbo.x AFTER INSERT AS RETURN"
        );
    }

    #[test]
    fn sqlite_recreates_the_view_and_its_triggers() {
        let triggers = ["CREATE TRIGGER tr INSTEAD OF INSERT ON v BEGIN SELECT 1; END".to_string()];
        let s = sqlite_statements(ObjectKind::View, "main", "v", "w", "CREATE VIEW \"v\" AS SELECT 1", &triggers).unwrap();
        assert_eq!(
            s,
            [
                "DROP VIEW \"main\".\"v\"",
                "CREATE VIEW \"main\".\"w\" AS SELECT 1",
                "CREATE TRIGGER \"main\".tr INSTEAD OF INSERT ON \"w\" BEGIN SELECT 1; END",
            ]
        );
    }
}
