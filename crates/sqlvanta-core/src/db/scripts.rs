//! Object-browser scripts for every SQL engine: opening an existing object for
//! editing, templates for new ones, and renaming or clearing a database.

use super::meta::ObjectKind;
use super::{admin, ops, CancelToken, ExecOptions, ServerInfo};
use crate::engine::{Connection, Dialect};
use crate::sql::classify::leading_keywords;
use crate::sql::ident::validate_ident;
use crate::{Error, Result};

// ---------------------------------------------------------------------------
// Editing an existing object
// ---------------------------------------------------------------------------

const WHOLE_SCRIPT: &str = "-- Run the whole script: if the new definition fails, nothing is changed.\n";

/// The script "Alter" opens: run unchanged, it succeeds and changes nothing.
pub async fn edit_definition(c: &mut Connection, info: &ServerInfo, kind: ObjectKind, db: &str, name: &str) -> Result<String> {
    use ObjectKind::{Function, Procedure, Trigger, View};
    match c {
        Connection::MySql(m) => {
            let ddl = super::meta::show_create(m, kind, db, name).await?;
            Ok(admin::edit_script(kind, db, name, &ddl))
        }
        Connection::SqlServer(ms) if matches!(kind, View | Procedure | Function | Trigger) => {
            let ddl = ms.show_create(kind, db, name).await?;
            // CREATE OR ALTER arrived with SQL Server 2016 SP1.
            let or_alter = (info.major, info.patch) >= (13, 4001) || info.major > 13;
            mssql_alter_script(&ddl, name, or_alter).ok_or_else(|| Error::invalid(format!("Cannot read the definition of {name}")))
        }
        Connection::Sqlite(_) if matches!(kind, View | Trigger) => sqlite_edit(c, kind, db, name).await,
        Connection::Postgres(pg) if matches!(kind, View | Trigger) => {
            // With an empty search path the server writes every name in full,
            // so the script runs whatever the query tab's schema is.
            let before = pg.rows("SELECT current_setting('search_path')", &[]).await?;
            let before = before.first().and_then(|r| r[0].clone()).unwrap_or_default();
            pg.rows("SELECT set_config('search_path', 'pg_catalog', false)", &[]).await?;
            let script = postgres_edit(pg, kind, db, name).await;
            pg.rows("SELECT set_config('search_path', $1, false)", &[&before]).await?;
            script
        }
        _ => c.show_create(kind, db, name).await,
    }
}

async fn postgres_edit(pg: &mut crate::engine::postgres::PgConn, kind: ObjectKind, db: &str, name: &str) -> Result<String> {
    let d = Dialect::Postgres;
    if kind == ObjectKind::View {
        let ddl = pg.show_create(kind, db, name).await?;
        // CREATE OR REPLACE VIEW resets the options it does not repeat.
        let options = pg
            .rows(
                "SELECT array_to_string(c.reloptions, ', ') FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
                 WHERE n.nspname = $1 AND c.relname = $2 AND c.relkind = 'v'",
                &[&db, &name],
            )
            .await?;
        return Ok(match options.first().and_then(|r| r[0].clone()) {
            Some(o) if !o.is_empty() => ddl.replacen(" AS\n", &format!(" WITH ({o}) AS\n"), 1),
            _ => ddl,
        });
    }
    let rows = pg
        .rows(
            "SELECT c.relname::text, pg_get_triggerdef(t.oid), t.tgenabled::text, obj_description(t.oid, 'pg_trigger') \
             FROM pg_trigger t JOIN pg_class c ON c.oid = t.tgrelid JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = $1 AND t.tgname = $2 AND NOT t.tgisinternal ORDER BY t.oid",
            &[&db, &name],
        )
        .await?;
    if rows.is_empty() {
        return Err(Error::invalid(format!("Trigger {name} not found")));
    }
    let mut script = format!("{WHOLE_SCRIPT}BEGIN;\n");
    for r in rows {
        let text = |i: usize| r[i].clone().unwrap_or_default();
        let (trigger, table) = (d.quote_ident(name), d.qualified(db, &text(0)));
        script.push_str(&format!("DROP TRIGGER IF EXISTS {trigger} ON {table};\n{};\n", text(1)));
        // Creating it again would switch it on for every session.
        let state = match text(2).as_str() {
            "D" => Some("DISABLE TRIGGER"),
            "R" => Some("ENABLE REPLICA TRIGGER"),
            "A" => Some("ENABLE ALWAYS TRIGGER"),
            _ => None,
        };
        if let Some(state) = state {
            script.push_str(&format!("ALTER TABLE {table} {state} {trigger};\n"));
        }
        if let Some(comment) = &r[3] {
            script.push_str(&format!("COMMENT ON TRIGGER {trigger} ON {table} IS {};\n", d.quote_literal(comment)));
        }
    }
    script.push_str("COMMIT;\n");
    Ok(script)
}

async fn sqlite_edit(c: &mut Connection, kind: ObjectKind, db: &str, name: &str) -> Result<String> {
    let ddl = c.show_create(kind, db, name).await?;
    let mut triggers = Vec::new();
    if kind == ObjectKind::View {
        // Dropping a view drops its INSTEAD OF triggers with it.
        let d = Dialect::Sqlite;
        let sql = format!(
            "SELECT name, sql FROM {}.sqlite_schema WHERE type = 'trigger' AND lower(tbl_name) = lower({})",
            d.quote_ident(db),
            d.quote_literal(name)
        );
        let out = run(c, &sql).await?;
        for row in out.iter().flat_map(|o| &o.result_sets).flat_map(|s| &s.rows) {
            triggers.push((row[0].as_text().unwrap_or_default(), row[1].as_text().unwrap_or_default()));
        }
    }
    sqlite_edit_script(kind, db, name, &ddl, &triggers).ok_or_else(|| Error::invalid(format!("Cannot read the definition of {name}")))
}

/// Drop and create in one transaction; `triggers` are those of a view.
fn sqlite_edit_script(kind: ObjectKind, db: &str, name: &str, ddl: &str, triggers: &[(String, String)]) -> Option<String> {
    let d = Dialect::Sqlite;
    let mut script = format!("{WHOLE_SCRIPT}BEGIN;\nDROP {} IF EXISTS {};\n", kind.keyword(), d.qualified(db, name));
    let mut create = |kind: ObjectKind, name: &str, ddl: &str| {
        // The stored text has no schema: without one it would be created in main.
        let at = definition_name(ddl, kind)?.name;
        let body = ddl[at.end..].trim_end().trim_end_matches(';');
        script.push_str(&format!("{}{}{body}\n;\n", &ddl[..at.start], d.qualified(db, name)));
        Some(())
    };
    create(kind, name, ddl)?;
    for (trigger, ddl) in triggers {
        create(ObjectKind::Trigger, trigger, ddl)?;
    }
    script.push_str("COMMIT;\n");
    Some(script)
}

/// The stored `CREATE` of a module as `CREATE OR ALTER` (or `ALTER`), under
/// the object's current `schema.name`.
fn mssql_alter_script(ddl: &str, name: &str, or_alter: bool) -> Option<String> {
    let kind = [ObjectKind::View, ObjectKind::Procedure, ObjectKind::Function, ObjectKind::Trigger]
        .into_iter()
        .find_map(|k| definition_name(ddl, k))?;
    let (schema, object) = name.split_once('.').unwrap_or(("dbo", name));
    let written = &ddl[kind.name.clone()];
    let parts: Vec<String> = tokens(written).into_iter().filter(|r| &written[r.clone()] != ".").map(|r| unquote(&written[r])).collect();
    // sp_rename leaves the old name in the stored text.
    let same = parts.len() == 2 && parts[0].eq_ignore_ascii_case(schema) && parts[1].eq_ignore_ascii_case(object);
    let new_name = if same {
        written.to_string()
    } else {
        format!("{}.{}", Dialect::SqlServer.quote_ident(schema), Dialect::SqlServer.quote_ident(object))
    };
    let verb = if or_alter { "CREATE OR ALTER" } else { "ALTER" };
    Some(format!("{}{verb}{}{new_name}{}", &ddl[..kind.verb.start], &ddl[kind.verb.end..kind.name.start], &ddl[kind.name.end..]))
}

/// Where a `CREATE <kind> name` statement has its verb and its name.
struct Definition {
    /// `CREATE`, with `OR ALTER` when written.
    verb: std::ops::Range<usize>,
    name: std::ops::Range<usize>,
}

fn definition_name(ddl: &str, kind: ObjectKind) -> Option<Definition> {
    let t = tokens(ddl);
    let is = |i: usize, word: &str| t.get(i).is_some_and(|r| ddl[r.clone()].eq_ignore_ascii_case(word));
    if !is(0, "CREATE") {
        return None;
    }
    let mut i = 1;
    let mut verb = t[0].clone();
    if is(1, "OR") && is(2, "ALTER") {
        verb.end = t[2].end;
        i = 3;
    }
    if is(i, "TEMP") || is(i, "TEMPORARY") {
        i += 1;
    }
    if !(is(i, kind.keyword()) || kind == ObjectKind::Procedure && is(i, "PROC")) {
        return None;
    }
    i += 1;
    if is(i, "IF") && is(i + 1, "NOT") {
        i += 3;
    }
    let mut name = t.get(i)?.clone();
    while is(i + 1, ".") {
        name.end = t.get(i + 2)?.end;
        i += 2;
    }
    Some(Definition { verb, name })
}

/// Byte ranges of the words, quoted names and symbols of `sql`, without
/// comments and string literals.
fn tokens(sql: &str) -> Vec<std::ops::Range<usize>> {
    let b = sql.as_bytes();
    let word = |c: u8| c.is_ascii_alphanumeric() || b"_@#$".contains(&c) || c >= 0x80;
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let start = i;
        match b[i] {
            c if c.is_ascii_whitespace() => i += 1,
            b'-' if b.get(i + 1) == Some(&b'-') => i = sql[i..].find('\n').map_or(b.len(), |p| i + p + 1),
            b'/' if b.get(i + 1) == Some(&b'*') => {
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
            }
            q @ (b'\'' | b'"' | b'`' | b'[') => {
                let close = if q == b'[' { b']' } else { q };
                i += 1;
                while i < b.len() {
                    if b[i] == close {
                        if b.get(i + 1) != Some(&close) {
                            i += 1;
                            break;
                        }
                        i += 1;
                    }
                    i += 1;
                }
                if q != b'\'' {
                    out.push(start..i);
                }
            }
            c if word(c) => {
                while i < b.len() && word(b[i]) {
                    i += 1;
                }
                out.push(start..i);
            }
            _ => {
                i += 1;
                out.push(start..i);
            }
        }
    }
    out
}

fn unquote(word: &str) -> String {
    let close = match word.as_bytes().first() {
        Some(b'[') => "]",
        Some(b'"') => "\"",
        Some(b'`') => "`",
        _ => return word.to_string(),
    };
    let inner = word.get(1..word.len().saturating_sub(1)).unwrap_or_default();
    inner.replace(&close.repeat(2), close)
}

/// A script that drops a view or trigger and creates it again inside its own
/// transaction must not go on after a failure, even when "stop on error" is
/// off: `COMMIT` would keep the drop. `Some(true)`: roll back as well.
pub(crate) fn replace_failed(statements: &[&str], failed: usize) -> Option<bool> {
    let first = |s: &str| leading_keywords(s, 2);
    let drops = |s: &&str| matches!(first(s).as_slice(), [a, b] if a == "DROP" && (b == "VIEW" || b == "TRIGGER"));
    let begins = |s: &&str| first(s).first().is_some_and(|w| w == "BEGIN");
    let ends = |s: &&str| first(s).first().is_some_and(|w| w == "COMMIT" || w == "ROLLBACK" || w == "END");
    let (before, after) = statements.split_at(failed);
    if after.first().is_some_and(begins) {
        return after.iter().any(drops).then_some(false);
    }
    let open = &before[before.iter().rposition(begins)?..];
    (open.iter().any(drops) && !open.iter().any(ends)).then_some(true)
}

// ---------------------------------------------------------------------------
// New objects
// ---------------------------------------------------------------------------

/// The times a trigger of this engine can fire at.
pub fn trigger_times(dialect: Dialect) -> [&'static str; 2] {
    match dialect {
        Dialect::SqlServer => ["AFTER", "INSTEAD OF"],
        _ => ops::TRIGGER_TIMES,
    }
}

/// What a new object is made of. `table`, `time` and `event` are for triggers.
pub struct NewObject<'a> {
    pub kind: ObjectKind,
    pub db: &'a str,
    pub name: &'a str,
    pub table: &'a str,
    pub time: &'a str,
    pub event: &'a str,
}

/// A `CREATE` script that runs as it is, ready to be filled in. MySQL events
/// have their own template ([`ops::event_template`]).
pub fn new_object_script(dialect: Dialect, o: &NewObject) -> Result<String> {
    use ObjectKind::{Function, Procedure, Trigger, View};
    validate_ident(o.name).map_err(Error::invalid)?;
    if o.kind == Trigger {
        validate_ident(o.table).map_err(Error::invalid)?;
        if !trigger_times(dialect).contains(&o.time) || !ops::TRIGGER_EVENTS.contains(&o.event) {
            return Err(Error::invalid("Unknown trigger time or event"));
        }
    }
    let q = |n: &str| dialect.quote_ident(n);
    let NewObject { kind, db, name, table, time, event } = *o;
    let script = match (dialect, kind) {
        (Dialect::MySql, View) => ops::view_template(db, name),
        (Dialect::MySql, Procedure | Function) => ops::routine_template(kind, db, name),
        (Dialect::MySql, Trigger) => ops::trigger_template(db, name, table, time, event)?,
        (Dialect::Postgres | Dialect::Sqlite, View) => {
            format!("CREATE VIEW {} AS\nSELECT 1 AS column_1\n-- FROM table_name\n-- WHERE condition\n;\n", dialect.qualified(db, name))
        }
        (Dialect::Postgres, Procedure) => format!(
            "CREATE PROCEDURE {}()\nLANGUAGE plpgsql\nAS $$\nBEGIN\n    NULL; -- statements\nEND\n$$;\n",
            dialect.qualified(db, name)
        ),
        (Dialect::Postgres, Function) => format!(
            "CREATE FUNCTION {}()\nRETURNS integer\nLANGUAGE plpgsql\nAS $$\nBEGIN\n    RETURN 0;\nEND\n$$;\n",
            dialect.qualified(db, name)
        ),
        (Dialect::Postgres, Trigger) => {
            let function = dialect.qualified(db, &format!("{name}_fn"));
            // What an unchanged function has to return to leave the statement alone.
            let row = match (time, event) {
                ("BEFORE", "DELETE") => "OLD",
                ("BEFORE", _) => "NEW",
                _ => "NULL",
            };
            format!(
                "-- A PostgreSQL trigger runs a function: create both.\n\
                 CREATE FUNCTION {function}()\nRETURNS trigger\nLANGUAGE plpgsql\nAS $$\nBEGIN\n    -- statements; OLD and NEW are the row before and after\n    \
                 RETURN {row};\nEND\n$$;\n\n\
                 CREATE TRIGGER {}\n{time} {event} ON {}\nFOR EACH ROW\nEXECUTE PROCEDURE {function}();\n",
                q(name),
                dialect.qualified(db, table)
            )
        }
        (Dialect::Sqlite, Trigger) => format!(
            "CREATE TRIGGER {}\n{time} {event} ON {}\nFOR EACH ROW\nBEGIN\n    SELECT 1; -- statements\nEND;\n",
            dialect.qualified(db, name),
            q(table)
        ),
        (Dialect::Sqlite, _) => return Err(Error::invalid("SQLite has no stored procedures or functions")),
        // SQL Server takes no database here; a plain name is in dbo.
        (Dialect::SqlServer, _) => {
            let (schema, object) = name.split_once('.').unwrap_or(("dbo", name));
            let n = format!("{}.{}", q(schema), q(object));
            match kind {
                View => format!("CREATE VIEW {n}\nAS\nSELECT 1 AS column_1\n-- FROM table_name\n-- WHERE condition\n"),
                Procedure => format!(
                    "CREATE PROCEDURE {n}\n    -- @id INT\nAS\nBEGIN\n    SET NOCOUNT ON;\n    SELECT 1 AS column_1; -- statements\nEND\n"
                ),
                Function => format!("CREATE FUNCTION {n} (@value INT)\nRETURNS INT\nAS\nBEGIN\n    RETURN @value;\nEND\n"),
                Trigger => {
                    // A trigger lives in the schema of its table.
                    let (table_schema, t) = table.split_once('.').unwrap_or(("dbo", table));
                    format!(
                        "CREATE TRIGGER {}.{}\nON {}.{}\n{time} {event}\nAS\nBEGIN\n    SET NOCOUNT ON;\n    \
                         -- statements; the tables inserted and deleted hold the changed rows\nEND\n",
                        q(table_schema),
                        q(object),
                        q(table_schema),
                        q(t)
                    )
                }
                _ => return Err(Error::invalid("Write the statement in a query tab")),
            }
        }
        // PL/SQL ends at a line with only "/".
        (Dialect::Oracle, _) => {
            let n = dialect.qualified(db, &dialect.new_name(name));
            match kind {
                View => format!("CREATE VIEW {n} AS\nSELECT 1 AS column_1 FROM dual\n-- WHERE condition\n;\n"),
                Procedure => format!("CREATE PROCEDURE {n}\nAS\nBEGIN\n    NULL; -- statements\nEND;\n/\n"),
                Function => format!("CREATE FUNCTION {n}\nRETURN NUMBER\nAS\nBEGIN\n    RETURN 0;\nEND;\n/\n"),
                Trigger => format!(
                    "CREATE TRIGGER {n}\n{time} {event} ON {}\nFOR EACH ROW\nBEGIN\n    NULL; -- statements; :OLD and :NEW are the row\nEND;\n/\n",
                    dialect.qualified(db, table)
                ),
                _ => return Err(Error::invalid("Write the statement in a query tab")),
            }
        }
        _ => return Err(Error::invalid("Write the statement in a query tab")),
    };
    Ok(script)
}

// ---------------------------------------------------------------------------
// Whole databases (a PostgreSQL "database" in the browser is a schema)
// ---------------------------------------------------------------------------

/// Databases and schemas of the server itself.
pub fn is_system_database(dialect: Dialect, db: &str) -> bool {
    let db = db.to_ascii_lowercase();
    match dialect {
        Dialect::Postgres => db == "information_schema" || db.starts_with("pg_"),
        Dialect::SqlServer => ["master", "model", "msdb", "tempdb"].contains(&db.as_str()),
        _ => false,
    }
}

/// Rename a PostgreSQL schema or a SQL Server database.
pub fn rename_database_sql(dialect: Dialect, from: &str, to: &str) -> Result<String> {
    validate_ident(to).map_err(Error::invalid)?;
    let (f, t) = (dialect.quote_ident(from), dialect.quote_ident(to));
    match dialect {
        Dialect::Postgres => Ok(format!("ALTER SCHEMA {f} RENAME TO {t}")),
        // It needs the database to itself; others are not thrown off.
        Dialect::SqlServer => Ok(format!(
            "USE [master];\nBEGIN TRY\n    ALTER DATABASE {f} MODIFY NAME = {t};\nEND TRY\nBEGIN CATCH\n    \
             IF ERROR_NUMBER() = 5030\n        THROW 50000, N'The database is in use. Close the query tabs and other programs \
             connected to it, then rename it again.', 1;\n    THROW;\nEND CATCH"
        )),
        _ => Err(Error::invalid("Renaming a database is not available on this engine")),
    }
}

/// Delete every row of every table. `tables` are used on PostgreSQL; SQL
/// Server reads its own catalog inside the database.
pub fn truncate_database_sql(dialect: Dialect, db: &str, tables: &[String]) -> Vec<String> {
    match dialect {
        Dialect::MySql => ops::truncate_database_sql(db, tables),
        // One statement, so foreign keys among the tables are no obstacle. A
        // table of another schema that refers to them makes it fail.
        Dialect::Postgres if !tables.is_empty() => {
            let list: Vec<String> = tables.iter().map(|t| dialect.qualified(db, t)).collect();
            vec![format!("TRUNCATE TABLE {} RESTART IDENTITY", list.join(", "))]
        }
        Dialect::SqlServer => vec![format!("USE {};\n{MSSQL_EMPTY_TABLES}", dialect.quote_ident(db))],
        _ => Vec::new(),
    }
}

/// SQL Server refuses `TRUNCATE` on a table with a foreign key pointing at it,
/// so rows are deleted with the enabled keys and triggers switched off, and
/// exactly those are switched on again. All in one transaction.
const MSSQL_EMPTY_TABLES: &str = "SET NOCOUNT ON;
SET XACT_ABORT ON;
DECLARE @off NVARCHAR(MAX) = N'', @delete NVARCHAR(MAX) = N'', @on NVARCHAR(MAX) = N'', @reseed NVARCHAR(MAX) = N'';
SELECT @delete += N'DELETE FROM ' + QUOTENAME(SCHEMA_NAME(t.schema_id)) + N'.' + QUOTENAME(t.name) + N';'
FROM sys.tables t WHERE t.is_ms_shipped = 0 AND t.temporal_type <> 1;
SELECT @off += N'ALTER TABLE ' + QUOTENAME(SCHEMA_NAME(t.schema_id)) + N'.' + QUOTENAME(t.name)
        + N' NOCHECK CONSTRAINT ' + QUOTENAME(k.name) + N';',
    @on += N'ALTER TABLE ' + QUOTENAME(SCHEMA_NAME(t.schema_id)) + N'.' + QUOTENAME(t.name)
        + CASE WHEN k.is_not_trusted = 0 THEN N' WITH CHECK' ELSE N'' END + N' CHECK CONSTRAINT ' + QUOTENAME(k.name) + N';'
FROM sys.foreign_keys k JOIN sys.tables t ON t.object_id = k.parent_object_id WHERE k.is_disabled = 0;
SELECT @off += N'DISABLE TRIGGER ' + QUOTENAME(SCHEMA_NAME(t.schema_id)) + N'.' + QUOTENAME(r.name)
        + N' ON ' + QUOTENAME(SCHEMA_NAME(t.schema_id)) + N'.' + QUOTENAME(t.name) + N';',
    @on += N'ENABLE TRIGGER ' + QUOTENAME(SCHEMA_NAME(t.schema_id)) + N'.' + QUOTENAME(r.name)
        + N' ON ' + QUOTENAME(SCHEMA_NAME(t.schema_id)) + N'.' + QUOTENAME(t.name) + N';'
FROM sys.triggers r JOIN sys.tables t ON t.object_id = r.parent_id WHERE r.is_disabled = 0;
SELECT @reseed += N'DBCC CHECKIDENT (N''' + REPLACE(QUOTENAME(SCHEMA_NAME(t.schema_id)) + N'.' + QUOTENAME(t.name), N'''', N'''''')
    + N''', RESEED, ' + CONVERT(NVARCHAR(40), CONVERT(DECIMAL(38, 0), i.seed_value) - CONVERT(DECIMAL(38, 0), i.increment_value))
    + N') WITH NO_INFOMSGS;'
FROM sys.identity_columns i JOIN sys.tables t ON t.object_id = i.object_id
WHERE t.is_ms_shipped = 0 AND t.temporal_type <> 1 AND i.last_value IS NOT NULL
    AND NOT (i.system_type_id = 48 AND CONVERT(INT, i.seed_value) < CONVERT(INT, i.increment_value));
DECLARE @all NVARCHAR(MAX) = N'BEGIN TRANSACTION;' + @off + @delete + @on + @reseed + N'COMMIT;';
EXEC sys.sp_executesql @all;";

/// `DROP` of one view, routine, sequence or synonym (not a PostgreSQL trigger,
/// which needs its table).
pub fn drop_sql(dialect: Dialect, kind: ObjectKind, db: &str, name: &str) -> String {
    let kw = kind.keyword();
    match dialect {
        Dialect::MySql => admin::drop_object_sql(kind, db, name),
        // `IF EXISTS` needs Oracle 23.
        Dialect::Oracle => format!("DROP {kw} {}", dialect.qualified(db, name)),
        // Only tables may be named with their database.
        Dialect::SqlServer if kind != ObjectKind::Table => {
            let (schema, object) = name.split_once('.').unwrap_or(("dbo", name));
            format!("DROP {kw} IF EXISTS {}.{}", dialect.quote_ident(schema), dialect.quote_ident(object))
        }
        _ => format!("DROP {kw} IF EXISTS {}", dialect.qualified(db, name)),
    }
}

/// `DROP` of the trigger `name` of `table`. PostgreSQL names a trigger per
/// table, so it needs both.
pub fn drop_trigger_sql(dialect: Dialect, db: &str, table: &str, name: &str) -> String {
    match dialect {
        Dialect::Postgres => format!("DROP TRIGGER IF EXISTS {} ON {}", dialect.quote_ident(name), dialect.qualified(db, table)),
        _ => drop_sql(dialect, ObjectKind::Trigger, db, name),
    }
}

/// "Empty database" on PostgreSQL and SQL Server: drop the chosen objects in
/// one transaction. Anything that is not chosen and depends on them makes it
/// fail, and then nothing is dropped.
pub async fn drop_objects(c: &mut Connection, db: &str, objects: &[(ObjectKind, String)]) -> Result<()> {
    let dialect = match c {
        Connection::Postgres(_) => Dialect::Postgres,
        Connection::SqlServer(_) => Dialect::SqlServer,
        _ => return Err(Error::invalid("Not available on this engine")),
    };
    if dialect == Dialect::SqlServer {
        run(c, &format!("USE {}", dialect.quote_ident(db))).await?;
    }
    let pending = drop_statements(c, dialect, db, objects).await?;
    drop_in_some_order(c, dialect, pending).await
}

async fn drop_statements(c: &mut Connection, dialect: Dialect, db: &str, objects: &[(ObjectKind, String)]) -> Result<Vec<String>> {
    let pg = dialect == Dialect::Postgres;
    let of = |kind: ObjectKind| objects.iter().filter(move |o| o.0 == kind).map(|o| o.1.as_str());
    let literal = |n: &str| format!("{}{}", if pg { "" } else { "N" }, dialect.quote_literal(n));
    let tables: Vec<String> = of(ObjectKind::Table).map(|t| dialect.qualified(db, t)).collect();
    let mut pending = Vec::new();
    for (kind, name) in objects {
        match kind {
            ObjectKind::Table => {}
            ObjectKind::MaterializedView => pending.push(format!("DROP MATERIALIZED VIEW IF EXISTS {}", dialect.qualified(db, name))),
            ObjectKind::Trigger if pg => {
                let sql = format!(
                    "SELECT format('DROP TRIGGER IF EXISTS %I ON %I.%I', t.tgname, n.nspname, r.relname) FROM pg_trigger t \
                     JOIN pg_class r ON r.oid = t.tgrelid JOIN pg_namespace n ON n.oid = r.relnamespace \
                     WHERE n.nspname = {} AND t.tgname = {} AND NOT t.tgisinternal",
                    literal(db),
                    literal(name)
                );
                pending.extend(first_column(c, &sql).await?);
            }
            // Overloads are dropped one by one, by their argument types.
            ObjectKind::Procedure | ObjectKind::Function if pg => {
                let sql = format!(
                    "SELECT format('DROP %s IF EXISTS %s', CASE p.prokind WHEN 'p' THEN 'PROCEDURE' WHEN 'a' THEN 'AGGREGATE' \
                     ELSE 'FUNCTION' END, p.oid::regprocedure) FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace \
                     WHERE n.nspname = {} AND p.proname = {}",
                    literal(db),
                    literal(name)
                );
                pending.extend(first_column(c, &sql).await?);
            }
            _ => pending.push(drop_sql(dialect, *kind, db, name)),
        }
    }
    if !tables.is_empty() {
        if !pg {
            // Only keys of the chosen tables: a kept table is not changed.
            let ids: Vec<String> = tables.iter().map(|t| format!("OBJECT_ID({})", literal(t))).collect();
            let sql = format!(
                "SELECT N'ALTER TABLE ' + QUOTENAME(OBJECT_SCHEMA_NAME(parent_object_id)) + N'.' + \
                 QUOTENAME(OBJECT_NAME(parent_object_id)) + N' DROP CONSTRAINT ' + QUOTENAME(name) \
                 FROM sys.foreign_keys WHERE parent_object_id IN ({})",
                ids.join(", ")
            );
            let mut keys = first_column(c, &sql).await?;
            keys.append(&mut pending);
            pending = keys;
        }
        // One statement, so foreign keys among them do not matter.
        pending.push(format!("DROP TABLE IF EXISTS {}", tables.join(", ")));
    }
    Ok(pending)
}

/// Run `pending` in one transaction. Objects depend on each other in no fixed
/// order, so a statement that fails is moved to the end and all start again:
/// SQL Server rolls the whole transaction back on some of these errors.
async fn drop_in_some_order(c: &mut Connection, dialect: Dialect, mut pending: Vec<String>) -> Result<()> {
    let pg = dialect == Dialect::Postgres;
    // How far a round got, and what failed there since it last got further.
    let (mut furthest, mut tried) = (0, Vec::new());
    loop {
        run(c, if pg { "BEGIN" } else { "BEGIN TRANSACTION" }).await?;
        let mut failed = None;
        for (i, st) in pending.iter().enumerate() {
            if let Err(e) = run(c, st).await {
                failed = Some((i, e));
                break;
            }
        }
        let Some((i, error)) = failed else { return run(c, "COMMIT").await.map(drop) };
        run(c, if pg { "ROLLBACK" } else { "IF @@TRANCOUNT > 0 ROLLBACK" }).await?;
        if i > furthest {
            furthest = i;
            tried.clear();
        }
        let st = pending.remove(i);
        if tried.contains(&st) {
            return Err(error);
        }
        tried.push(st.clone());
        pending.push(st);
    }
}

async fn run(c: &mut Connection, sql: &str) -> Result<Vec<super::StatementOutcome>> {
    let opts = ExecOptions { row_limit: 0, ..Default::default() };
    let out = c.execute_script(sql, &opts, &CancelToken::new(), |_, _| {}).await;
    match out.iter().find_map(|o| o.error.clone()) {
        Some(e) => Err(Error::invalid(e)),
        None => Ok(out),
    }
}

async fn first_column(c: &mut Connection, sql: &str) -> Result<Vec<String>> {
    let out = run(c, sql).await?;
    let rows = out.iter().flat_map(|o| &o.result_sets).flat_map(|s| &s.rows);
    Ok(rows.filter_map(|r| r.first().and_then(|v| v.as_text())).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sql_server_definitions_become_create_or_alter() {
        let ddl = "-- old\n/* CREATE VIEW x /* nested */ */\ncreate\r\n  View [hr].[v] AS SELECT 'CREATE' AS a";
        assert_eq!(
            mssql_alter_script(ddl, "hr.v", true).unwrap(),
            "-- old\n/* CREATE VIEW x /* nested */ */\nCREATE OR ALTER\r\n  View [hr].[v] AS SELECT 'CREATE' AS a"
        );
        // A renamed or unqualified object gets its current schema and name.
        assert_eq!(mssql_alter_script("CREATE PROC old AS SELECT 1", "new", true).unwrap(), "CREATE OR ALTER PROC [dbo].[new] AS SELECT 1");
        assert_eq!(
            mssql_alter_script("CREATE OR ALTER TRIGGER dbo . t ON dbo.u AFTER INSERT AS RETURN", "t", false).unwrap(),
            "ALTER TRIGGER dbo . t ON dbo.u AFTER INSERT AS RETURN"
        );
        assert!(mssql_alter_script("SELECT 1", "t", true).is_none());
    }

    #[test]
    fn sqlite_views_keep_their_schema_and_triggers() {
        let triggers = [("t".to_string(), "CREATE TRIGGER t INSTEAD OF INSERT ON v BEGIN SELECT 1; END".to_string())];
        let s = sqlite_edit_script(ObjectKind::View, "aux", "v", "CREATE VIEW v AS SELECT 1 -- one", &triggers).unwrap();
        let sql: Vec<String> = Dialect::Sqlite.split_statements(&s).into_iter().map(|s| s.sql).collect();
        assert_eq!(sql.len(), 5, "{s}");
        assert!(sql[1].starts_with("DROP VIEW IF EXISTS \"aux\".\"v\""), "{s}");
        assert!(sql[2].starts_with("CREATE VIEW \"aux\".\"v\" AS SELECT 1 -- one"), "{s}");
        assert!(sql[3].starts_with("CREATE TRIGGER \"aux\".\"t\" INSTEAD OF"), "{s}");
        assert_eq!(sql[4], "COMMIT");
    }

    #[test]
    fn a_failed_replacement_is_not_committed() {
        let s = ["BEGIN", "DROP VIEW v", "CREATE VIEW v AS x", "COMMIT", "SELECT 1"];
        assert_eq!(replace_failed(&s, 2), Some(true));
        assert_eq!(replace_failed(&s, 0), Some(false));
        assert_eq!(replace_failed(&s, 4), None);
        assert_eq!(replace_failed(&["BEGIN", "DROP TABLE t", "SELECT x"], 2), None);
    }

    fn create(d: Dialect, kind: ObjectKind, name: &str) -> String {
        let o = NewObject { kind, db: "shop", name, table: "users", time: trigger_times(d)[0], event: "DELETE" };
        new_object_script(d, &o).unwrap()
    }

    #[test]
    fn oracle_templates_are_one_statement_each() {
        for kind in [ObjectKind::View, ObjectKind::Procedure, ObjectKind::Function, ObjectKind::Trigger] {
            let s = create(Dialect::Oracle, kind, "thing");
            let st = Dialect::Oracle.split_statements(&s);
            assert_eq!(st.len(), 1, "{s}");
            assert!(st[0].sql.contains("\"shop\".\"THING\""), "{s}");
            assert_eq!(st[0].sql.ends_with("END;"), kind != ObjectKind::View, "{s}");
        }
    }

    #[test]
    fn templates_quote_names_and_check_triggers() {
        assert!(create(Dialect::SqlServer, ObjectKind::View, "a]b").contains("[dbo].[a]]b]"));
        assert!(create(Dialect::Postgres, ObjectKind::Trigger, "a\"b").contains("\"shop\".\"a\"\"b_fn\""));
        let bad = NewObject { kind: ObjectKind::Trigger, db: "d", name: "t", table: "u", time: "BEFORE", event: "DELETE" };
        assert!(new_object_script(Dialect::SqlServer, &bad).is_err());
        assert!(new_object_script(Dialect::Sqlite, &NewObject { kind: ObjectKind::Procedure, ..bad }).is_err());
    }

    #[test]
    fn current_statement_keeps_module_bodies_together() {
        let pg = create(Dialect::Postgres, ObjectKind::Function, "f");
        assert_eq!(Dialect::Postgres.statement_at(&pg, pg.find("RETURN 0").unwrap()).unwrap().sql, pg.trim().trim_end_matches(';'));
        let ms = create(Dialect::SqlServer, ObjectKind::Procedure, "p");
        assert_eq!(Dialect::SqlServer.statement_at(&ms, ms.find("SELECT 1").unwrap()).unwrap().sql, ms.trim());
        let plain = "SELECT 1;\nSELECT 2;";
        assert_eq!(Dialect::SqlServer.statement_at(plain, 12).unwrap().sql, "SELECT 2");
    }

    #[test]
    fn whole_database_statements() {
        assert_eq!(rename_database_sql(Dialect::Postgres, "a", "b\"c").unwrap(), "ALTER SCHEMA \"a\" RENAME TO \"b\"\"c\"");
        assert!(rename_database_sql(Dialect::Sqlite, "a", "b").is_err());
        assert_eq!(
            truncate_database_sql(Dialect::Postgres, "s", &["a".into(), "b".into()]),
            ["TRUNCATE TABLE \"s\".\"a\", \"s\".\"b\" RESTART IDENTITY"]
        );
        assert!(truncate_database_sql(Dialect::Postgres, "s", &[]).is_empty());
        assert_eq!(drop_sql(Dialect::SqlServer, ObjectKind::View, "d", "hr.v"), "DROP VIEW IF EXISTS [hr].[v]");
        assert!(is_system_database(Dialect::SqlServer, "Master") && is_system_database(Dialect::Postgres, "pg_catalog"));
        assert!(!is_system_database(Dialect::Postgres, "public"));
    }
}
