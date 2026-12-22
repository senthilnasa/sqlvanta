//! Object operations behind the object browser: templates for new objects,
//! duplicate / rename / empty, table diagnostics, `FLUSH`, and keeping the old
//! definition of a routine, trigger or event when its replacement fails.

use mysql_async::prelude::*;
use mysql_async::Conn;

use super::ddl::{create_table_sql, load_design};
use super::meta::{self, ObjectKind};
use super::session::Flavor;
use crate::engine::Dialect;
use crate::sql::ident::validate_ident;
use crate::sql::{qualified, quote_ident, quote_literal};
use crate::{Error, Result};

fn check_name(name: &str) -> Result<()> {
    validate_ident(name).map_err(Error::invalid)
}

// ---------------------------------------------------------------------------
// Templates for new objects
// ---------------------------------------------------------------------------

/// `CREATE VIEW` template.
pub fn view_template(db: &str, name: &str) -> String {
    let n = qualified(db, name);
    format!(
        "DROP VIEW IF EXISTS {n};\n\nCREATE\n    -- ALGORITHM = {{UNDEFINED | MERGE | TEMPTABLE}}\n    \
         -- DEFINER = {{user | CURRENT_USER}}\n    -- SQL SECURITY {{DEFINER | INVOKER}}\n    VIEW {n}\n    AS\n\
         SELECT\n    1 AS `column_1` -- replace with your columns\n-- FROM table_name\n-- WHERE condition\n\
         -- WITH CHECK OPTION\n;\n"
    )
}

/// `CREATE PROCEDURE` or `CREATE FUNCTION` template.
pub fn routine_template(kind: ObjectKind, db: &str, name: &str) -> String {
    let n = qualified(db, name);
    let kw = kind.keyword();
    let (args, returns, body) = if kind == ObjectKind::Function {
        // MySQL with binary logging refuses a function without one of these.
        ("", "\n    RETURNS INT\n    DETERMINISTIC", "        DECLARE result INT DEFAULT 0;\n        RETURN result;\n")
    } else {
        ("", "", "        -- statements, separated by \";\"\n")
    };
    format!(
        "DELIMITER $$\n\nDROP {kw} IF EXISTS {n}$$\n\nCREATE\n    -- DEFINER = {{user | CURRENT_USER}}\n    \
         {kw} {n}({args}){returns}\n    -- LANGUAGE SQL\n    -- [NOT] DETERMINISTIC\n    \
         -- {{CONTAINS SQL | NO SQL | READS SQL DATA | MODIFIES SQL DATA}}\n    -- SQL SECURITY {{DEFINER | INVOKER}}\n    \
         -- COMMENT 'string'\n    BEGIN\n{body}    END$$\n\nDELIMITER ;\n"
    )
}

pub const TRIGGER_TIMES: [&str; 2] = ["BEFORE", "AFTER"];
pub const TRIGGER_EVENTS: [&str; 3] = ["INSERT", "UPDATE", "DELETE"];

/// `CREATE TRIGGER` template for one table.
pub fn trigger_template(db: &str, name: &str, table: &str, time: &str, event: &str) -> Result<String> {
    check_name(name)?;
    check_name(table)?;
    if !TRIGGER_TIMES.contains(&time) || !TRIGGER_EVENTS.contains(&event) {
        return Err(Error::invalid("Unknown trigger time or event"));
    }
    let (n, t) = (qualified(db, name), qualified(db, table));
    let hint = match event {
        "INSERT" => "SET NEW.column_name = value;  -- NEW is the row being inserted",
        "UPDATE" => "SET NEW.column_name = value;  -- OLD and NEW are the row before and after",
        _ => "INSERT INTO log_table (id) VALUES (OLD.id);  -- OLD is the row being deleted",
    };
    Ok(format!(
        "DELIMITER $$\n\nDROP TRIGGER IF EXISTS {n}$$\n\nCREATE\n    -- DEFINER = {{user | CURRENT_USER}}\n    \
         TRIGGER {n} {time} {event}\n    ON {t}\n    FOR EACH ROW BEGIN\n        -- {hint}\n    END$$\n\nDELIMITER ;\n"
    ))
}

pub const INTERVAL_UNITS: [&str; 7] = ["SECOND", "MINUTE", "HOUR", "DAY", "WEEK", "MONTH", "YEAR"];

/// When a new event runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventSchedule {
    pub once: bool,
    pub every: u32,
    pub unit: String,
    /// Run time (once) or first run (repeating); empty = now.
    pub starts: String,
    /// Last run of a repeating event; empty = never stops.
    pub ends: String,
}

impl Default for EventSchedule {
    fn default() -> Self {
        Self { once: false, every: 1, unit: "DAY".into(), starts: String::new(), ends: String::new() }
    }
}

impl EventSchedule {
    fn clause(&self) -> Result<String> {
        let time = |t: &str| if t.trim().is_empty() { "CURRENT_TIMESTAMP".to_string() } else { quote_literal(t.trim()) };
        if self.once {
            return Ok(match self.starts.trim() {
                "" => "AT CURRENT_TIMESTAMP + INTERVAL 1 MINUTE".into(),
                t => format!("AT {}", quote_literal(t)),
            });
        }
        if self.every == 0 || !INTERVAL_UNITS.contains(&self.unit.as_str()) {
            return Err(Error::invalid("The interval must be a positive number of a known unit"));
        }
        let mut s = format!("EVERY {} {}\n    STARTS {}", self.every, self.unit, time(&self.starts));
        if !self.ends.trim().is_empty() {
            s.push_str(&format!("\n    ENDS {}", time(&self.ends)));
        }
        Ok(s)
    }
}

/// `CREATE EVENT` template.
pub fn event_template(db: &str, name: &str, when: &EventSchedule) -> Result<String> {
    check_name(name)?;
    let n = qualified(db, name);
    Ok(format!(
        "-- Events run only while event_scheduler is ON.\nDELIMITER $$\n\nDROP EVENT IF EXISTS {n}$$\n\n\
         CREATE\n    -- DEFINER = {{user | CURRENT_USER}}\n    EVENT {n}\n\n    ON SCHEDULE {}\n\n    \
         -- ON COMPLETION [NOT] PRESERVE\n    -- {{ENABLE | DISABLE}}\n    -- COMMENT 'comment'\n\n    \
         DO BEGIN\n        -- DELETE FROM table_name WHERE created_at < NOW() - INTERVAL 30 DAY;\n    END$$\n\nDELIMITER ;\n",
        when.clause()?
    ))
}

// ---------------------------------------------------------------------------
// Database and table operations
// ---------------------------------------------------------------------------

fn without_fk_checks(statements: Vec<String>) -> Vec<String> {
    // FK checks are per session: the caller runs all statements on one.
    let mut v = vec!["SET FOREIGN_KEY_CHECKS = 0".to_string()];
    v.extend(statements);
    v.push("SET FOREIGN_KEY_CHECKS = 1".into());
    v
}

/// Empty every table of a database (MySQL / MariaDB).
pub fn truncate_database_sql(db: &str, tables: &[String]) -> Vec<String> {
    without_fk_checks(tables.iter().map(|t| super::admin::truncate_table_sql(db, t)).collect())
}

/// Drop the chosen objects and keep the database (MySQL / MariaDB).
pub fn drop_objects_sql(db: &str, objects: &[(ObjectKind, String)]) -> Vec<String> {
    let mut sorted = objects.to_vec();
    // Events and triggers first, tables last.
    sorted.sort_by_key(|o| std::cmp::Reverse(o.0));
    without_fk_checks(sorted.iter().map(|(k, n)| super::admin::drop_object_sql(*k, db, n)).collect())
}

pub fn change_engine_sql(db: &str, table: &str, engine: &str) -> Result<String> {
    if engine.is_empty() || !engine.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Err(Error::invalid(format!("Invalid engine '{engine}'")));
    }
    Ok(format!("ALTER TABLE {} ENGINE={engine}", qualified(db, table)))
}

pub fn rename_event_sql(db: &str, from: &str, to: &str) -> Result<String> {
    check_name(to)?;
    Ok(format!("ALTER EVENT {} RENAME TO {}", qualified(db, from), qualified(db, to)))
}

/// What "Duplicate table" copies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DuplicateOptions {
    /// Columns to copy; `None` = all.
    pub columns: Option<Vec<String>>,
    /// Indexes to copy; `None` = all.
    pub indexes: Option<Vec<String>>,
    pub triggers: bool,
    pub data: bool,
}

/// Copy a table's structure, and optionally data and triggers, to a new
/// table of the same database. Foreign keys are not copied.
pub async fn duplicate_table(conn: &mut Conn, db: &str, from: &str, to: &str, o: &DuplicateOptions) -> Result<()> {
    check_name(to)?;
    let design = load_design(conn, db, from).await?;
    if o.columns.is_none() && o.indexes.is_none() {
        conn.query_drop(format!("CREATE TABLE {} LIKE {}", qualified(db, to), qualified(db, from))).await?;
    } else {
        let mut d = design.clone();
        d.name = to.to_string();
        d.original_name = None;
        d.foreign_keys.clear();
        d.options.auto_increment.clear();
        if let Some(cols) = &o.columns {
            d.columns.retain(|c| cols.contains(&c.name));
            d.checks.clear();
        }
        // Constraint names are unique per database: let the server pick.
        d.checks.iter_mut().for_each(|c| c.name.clear());
        let kept: Vec<String> = d.columns.iter().map(|c| c.name.clone()).collect();
        d.indexes.retain(|i| o.indexes.as_ref().is_none_or(|w| w.contains(&i.name)) && i.parts.iter().all(|p| kept.contains(&p.column)));
        for c in &mut d.columns {
            if c.auto_increment && !d.indexes.iter().any(|i| i.parts.first().is_some_and(|p| p.column == c.name)) {
                c.auto_increment = false;
            }
        }
        conn.query_drop(create_table_sql(db, &d)?).await?;
    }
    if o.data {
        let cols: Vec<String> = design
            .columns
            .iter()
            .filter(|c| c.generated.is_empty() && o.columns.as_ref().is_none_or(|w| w.contains(&c.name)))
            .map(|c| quote_ident(&c.name))
            .collect();
        if !cols.is_empty() {
            let list = cols.join(", ");
            conn.query_drop(format!("INSERT INTO {} ({list}) SELECT {list} FROM {}", qualified(db, to), qualified(db, from))).await?;
        }
    }
    if o.triggers {
        let triggers = meta::list_objects(conn, db).await?.triggers;
        for t in triggers.iter().filter(|t| t.table == from) {
            let ddl = meta::show_create(conn, ObjectKind::Trigger, db, &t.name).await?;
            let name: String = format!("{to}_{}", t.name).chars().take(64).collect();
            let sql = replace_ident_after(&ddl, "TRIGGER", &qualified(db, &name))
                .and_then(|s| replace_ident_after(&s, "ON", &qualified(db, to)))
                .ok_or_else(|| Error::invalid(format!("Cannot copy trigger {}", t.name)))?;
            in_database(conn, db, &sql).await?;
        }
    }
    Ok(())
}

/// Duplicate statements for PostgreSQL, SQL Server and SQLite.
pub fn duplicate_other_sql(dialect: Dialect, db: &str, from: &str, to: &str, data: bool) -> Result<Vec<String>> {
    check_name(to)?;
    let (f, t) = (dialect.qualified(db, from), dialect.qualified(db, to));
    // A dotted SQL Server name keeps its schema.
    let none = if data { "" } else { " WHERE 1 = 0" };
    Ok(match dialect {
        Dialect::MySql => return Err(Error::invalid("Use duplicate_table for MySQL")),
        Dialect::Postgres => {
            let mut v = vec![format!("CREATE TABLE {t} (LIKE {f} INCLUDING ALL)")];
            if data {
                v.push(format!("INSERT INTO {t} SELECT * FROM {f}"));
            }
            v
        }
        Dialect::SqlServer => vec![format!("SELECT * INTO {t} FROM {f}{none}")],
        Dialect::Sqlite => vec![format!("CREATE TABLE {t} AS SELECT * FROM {f}{none}")],
        // Columns and data only: keys and indexes are not copied.
        Dialect::Oracle => vec![format!("CREATE TABLE {} AS SELECT * FROM {f}{none}", dialect.qualified(db, &dialect.new_name(to)))],
    })
}

/// Rename a trigger (drop and create again); the old one is put back when the
/// new one cannot be created.
pub async fn rename_trigger(conn: &mut Conn, db: &str, from: &str, to: &str) -> Result<()> {
    check_name(to)?;
    let ddl = meta::show_create(conn, ObjectKind::Trigger, db, from).await?;
    let new = replace_ident_after(&ddl, "TRIGGER", &qualified(db, to)).ok_or_else(|| Error::invalid("Cannot read the trigger"))?;
    conn.query_drop(format!("DROP TRIGGER {}", qualified(db, from))).await?;
    if let Err(e) = in_database(conn, db, &new).await {
        in_database(conn, db, &ddl).await?;
        return Err(e);
    }
    Ok(())
}

/// Run one statement with `db` as the default database, then switch back.
async fn in_database(conn: &mut Conn, db: &str, sql: &str) -> Result<()> {
    let before: Option<Option<String>> = conn.query_first("SELECT DATABASE()").await?;
    conn.query_drop(format!("USE {}", quote_ident(db))).await?;
    let r = conn.query_drop(sql).await;
    if let Some(Some(b)) = before {
        let _ = conn.query_drop(format!("USE {}", quote_ident(&b))).await;
    }
    Ok(r?)
}

// ---------------------------------------------------------------------------
// Keeping the old definition of a replaced object
// ---------------------------------------------------------------------------

/// Byte ranges of the words of `sql`, skipping comments and string literals.
/// A (possibly qualified) quoted name is one word.
fn words(sql: &str) -> Vec<std::ops::Range<usize>> {
    let b = sql.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'#' => i = sql[i..].find('\n').map_or(b.len(), |p| i + p + 1),
            b'-' if sql[i..].starts_with("-- ") => i = sql[i..].find('\n').map_or(b.len(), |p| i + p + 1),
            // Version comments (`/*!50032 ... */`) are code: only skip their marker.
            b'/' if sql[i..].starts_with("/*!") => i += 3 + sql[i + 3..].bytes().take_while(u8::is_ascii_digit).count(),
            b'/' if sql[i..].starts_with("/*") => i = sql[i + 2..].find("*/").map_or(b.len(), |p| i + 2 + p + 2),
            b'\'' | b'"' => {
                let q = b[i];
                i += 1;
                while i < b.len() && b[i] != q {
                    i += if b[i] == b'\\' { 2 } else { 1 };
                }
                i += 1;
            }
            c if c == b'`' || c == b'_' || c == b'$' || c.is_ascii_alphanumeric() || c >= 0x80 => {
                let start = i;
                while i < b.len() {
                    let c = b[i];
                    if c == b'`' {
                        i += 1;
                        while i < b.len() {
                            if b[i] == b'`' {
                                i += 1;
                                if b.get(i) != Some(&b'`') {
                                    break;
                                }
                            }
                            i += 1;
                        }
                    } else if c == b'_' || c == b'$' || c == b'.' || c.is_ascii_alphanumeric() || c >= 0x80 {
                        i += 1;
                    } else {
                        break;
                    }
                }
                out.push(start..i);
            }
            _ => i += 1,
        }
    }
    out
}

/// Replace the name that follows the first `keyword`.
pub fn replace_ident_after(ddl: &str, keyword: &str, replacement: &str) -> Option<String> {
    let w = words(ddl);
    let at = w.iter().position(|r| ddl[r.clone()].eq_ignore_ascii_case(keyword))?;
    let name = w.get(at + 1)?.clone();
    Some(format!("{}{replacement}{}", &ddl[..name.start], &ddl[name.end..]))
}

/// The last part of a possibly qualified, possibly quoted name, and its
/// database when written.
fn split_name(word: &str) -> (Option<String>, String) {
    let mut parts = vec![String::new()];
    let mut chars = word.chars().peekable();
    let mut quoted = false;
    while let Some(c) = chars.next() {
        match c {
            '`' if quoted && chars.peek() == Some(&'`') => {
                chars.next();
                parts.last_mut().unwrap().push('`');
            }
            '`' => quoted = !quoted,
            '.' if !quoted => parts.push(String::new()),
            c => parts.last_mut().unwrap().push(c),
        }
    }
    let name = parts.pop().unwrap_or_default();
    (parts.pop(), name)
}

const REPLACEABLE: [ObjectKind; 4] = [ObjectKind::Procedure, ObjectKind::Function, ObjectKind::Trigger, ObjectKind::Event];

/// `DROP PROCEDURE|FUNCTION|TRIGGER|EVENT [IF EXISTS] name`.
fn parse_drop(sql: &str) -> Option<(ObjectKind, Option<String>, String)> {
    let w = words(sql);
    let text = |i: usize| w.get(i).map(|r| &sql[r.clone()]);
    if !text(0)?.eq_ignore_ascii_case("DROP") {
        return None;
    }
    let kind = REPLACEABLE.into_iter().find(|k| text(1).is_some_and(|t| t.eq_ignore_ascii_case(k.keyword())))?;
    let mut i = 2;
    // Skip `/*!50032 IF EXISTS */` or `IF EXISTS`.
    if text(i)?.eq_ignore_ascii_case("IF") {
        i += 2;
    }
    let (db, name) = split_name(text(i)?);
    Some((kind, db, name))
}

/// Definition of an object that a script is about to drop.
pub struct Saved {
    kind: ObjectKind,
    db: String,
    name: String,
    ddl: String,
}

impl Saved {
    /// Read the definition when `sql` drops a routine, trigger or event.
    pub async fn before(conn: &mut Conn, sql: &str) -> Option<Saved> {
        let (kind, db, name) = parse_drop(sql)?;
        let db = match db {
            Some(d) => d,
            None => conn.query_first::<Option<String>, _>("SELECT DATABASE()").await.ok()???,
        };
        let ddl = meta::show_create(conn, kind, &db, &name).await.ok()?;
        Some(Saved { kind, db, name, ddl })
    }

    /// Does `sql` create the saved object again?
    pub fn is_replaced_by(&self, sql: &str) -> bool {
        let w = words(sql);
        let text: Vec<&str> = w.iter().map(|r| &sql[r.clone()]).collect();
        if !text.first().is_some_and(|t| t.eq_ignore_ascii_case("CREATE")) {
            return false;
        }
        let Some(at) = text.iter().position(|t| t.eq_ignore_ascii_case(self.kind.keyword())) else { return false };
        let at = if text.get(at + 1).is_some_and(|t| t.eq_ignore_ascii_case("IF")) { at + 3 } else { at };
        text.get(at + 1).is_some_and(|t| split_name(t).1.eq_ignore_ascii_case(&self.name))
    }

    pub async fn restore(&self, conn: &mut Conn) -> Result<()> {
        in_database(conn, &self.db, &self.ddl).await
    }
}

// ---------------------------------------------------------------------------
// Table diagnostics
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Diagnostic {
    Analyze,
    Check,
    Optimize,
    Repair,
}

impl Diagnostic {
    pub const ALL: [Diagnostic; 4] = [Diagnostic::Optimize, Diagnostic::Check, Diagnostic::Analyze, Diagnostic::Repair];

    pub fn label(self) -> &'static str {
        match self {
            Diagnostic::Analyze => "Analyze",
            Diagnostic::Check => "Check",
            Diagnostic::Optimize => "Optimize",
            Diagnostic::Repair => "Repair",
        }
    }

    /// Options of the statement: `(keyword, what it does)`.
    pub fn options(self) -> &'static [(&'static str, &'static str)] {
        match self {
            Diagnostic::Check => &[
                ("QUICK", "Do not scan the rows to check for wrong links"),
                ("FAST", "Only tables that were not closed properly"),
                ("CHANGED", "Only tables changed since the last check"),
                ("MEDIUM", "Scan rows and verify deleted links and key checksums"),
                ("EXTENDED", "Full key lookup for every row (slow)"),
            ],
            Diagnostic::Repair => &[
                ("QUICK", "Repair only the index tree"),
                ("EXTENDED", "Build the index row by row"),
                ("USE_FRM", "MyISAM: rebuild from the .frm file"),
            ],
            _ => &[],
        }
    }

    /// `local` adds `LOCAL` (not written to the binary log); not for CHECK.
    pub fn sql(self, db: &str, tables: &[String], options: &[&str], local: bool) -> String {
        let local = if local && self != Diagnostic::Check { " LOCAL" } else { "" };
        let names: Vec<String> = tables.iter().map(|t| qualified(db, t)).collect();
        let mut s = format!("{}{local} TABLE {}", self.label().to_uppercase(), names.join(", "));
        for (kw, _) in self.options().iter().filter(|o| options.contains(&o.0)) {
            s.push(' ');
            s.push_str(kw);
        }
        s
    }
}

/// One line of a diagnostics result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagnosticRow {
    pub table: String,
    pub op: String,
    pub kind: String,
    pub text: String,
}

pub async fn run_diagnostic(conn: &mut Conn, sql: &str) -> Result<Vec<DiagnosticRow>> {
    let rows: Vec<(String, String, String, Option<String>)> = conn.query(sql).await?;
    Ok(rows.into_iter().map(|(table, op, kind, text)| DiagnosticRow { table, op, kind, text: text.unwrap_or_default() }).collect())
}

// ---------------------------------------------------------------------------
// Flush
// ---------------------------------------------------------------------------

/// `(FLUSH keyword, what it does)`.
pub const FLUSH_ITEMS: [(&str, &str); 9] = [
    ("LOGS", "Close and reopen all log files"),
    ("HOSTS", "Empty the host cache, unblocking hosts"),
    ("PRIVILEGES", "Reload the grant tables"),
    ("STATUS", "Reset most status variables"),
    ("TABLES", "Close all open tables"),
    ("TABLES WITH READ LOCK", "Close tables and lock all databases for reading until unlocked"),
    ("DES_KEY_FILE", "Reload the DES keys"),
    ("QUERY CACHE", "Defragment the query cache"),
    ("USER_RESOURCES", "Reset the per-hour user limits"),
];

/// Why the server does not have this `FLUSH` item.
pub fn flush_unsupported(item: &str, flavor: Flavor, major: u16, minor: u16) -> Option<&'static str> {
    if flavor != Flavor::MySql || major < 8 {
        return None;
    }
    match item {
        "DES_KEY_FILE" => Some("removed in MySQL 8.0"),
        "QUERY CACHE" => Some("MySQL 8.0 has no query cache"),
        "HOSTS" if major > 8 || minor >= 4 => Some("removed in MySQL 8.4"),
        _ => None,
    }
}

pub fn flush_sql(item: &str, local: bool) -> Result<String> {
    if !FLUSH_ITEMS.iter().any(|i| i.0 == item) {
        return Err(Error::invalid(format!("Unknown FLUSH item '{item}'")));
    }
    Ok(format!("FLUSH{} {item}", if local { " LOCAL" } else { "" }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn templates_split_into_statements() {
        let split = |s: &str| crate::sql::split_statements(s).len();
        assert_eq!(split(&view_template("d", "v")), 2);
        assert_eq!(split(&routine_template(ObjectKind::Procedure, "d", "p")), 2);
        assert_eq!(split(&routine_template(ObjectKind::Function, "d", "f")), 2);
        assert_eq!(split(&trigger_template("d", "tr", "t", "AFTER", "DELETE").unwrap()), 2);
        assert_eq!(split(&event_template("d", "e", &EventSchedule::default()).unwrap()), 2);
        assert!(trigger_template("d", "tr", "t", "DURING", "DELETE").is_err());
        let once = EventSchedule { once: true, starts: "2030-01-01 00:00:00".into(), ..Default::default() };
        assert!(event_template("d", "e", &once).unwrap().contains("AT '2030-01-01 00:00:00'"));
        let bad = EventSchedule { every: 0, ..Default::default() };
        assert!(event_template("d", "e", &bad).is_err());
    }

    #[test]
    fn drop_then_create_is_recognised() {
        let (k, db, n) = parse_drop("/* x */ DROP PROCEDURE /*!50032 IF EXISTS */ `d`.`a``b`").unwrap();
        assert_eq!((k, db.as_deref(), n.as_str()), (ObjectKind::Procedure, Some("d"), "a`b"));
        assert!(parse_drop("DROP TABLE t").is_none());
        let s = Saved { kind: ObjectKind::Trigger, db: "d".into(), name: "tr".into(), ddl: String::new() };
        assert!(s.is_replaced_by("CREATE\n -- DEFINER = x\n TRIGGER `d`.`tr` BEFORE INSERT ON t FOR EACH ROW SET @a = 1"));
        assert!(s.is_replaced_by("CREATE DEFINER=`r`@`%` TRIGGER tr BEFORE INSERT ON t FOR EACH ROW SET @a = 1"));
        assert!(!s.is_replaced_by("CREATE TRIGGER other BEFORE INSERT ON t FOR EACH ROW SET @a = 1"));
    }

    #[test]
    fn names_in_ddl_are_replaced() {
        let ddl = "CREATE DEFINER=`root`@`%` TRIGGER `trg` BEFORE INSERT ON `on` FOR EACH ROW SET @x = 'ON y'";
        let s = replace_ident_after(ddl, "TRIGGER", "`d`.`n`").unwrap();
        let s = replace_ident_after(&s, "ON", "`d`.`t2`").unwrap();
        assert_eq!(s, "CREATE DEFINER=`root`@`%` TRIGGER `d`.`n` BEFORE INSERT ON `d`.`t2` FOR EACH ROW SET @x = 'ON y'");
    }

    #[test]
    fn diagnostics_and_flush_sql() {
        let t = ["a".to_string(), "b".to_string()];
        assert_eq!(Diagnostic::Check.sql("d", &t, &["QUICK", "FAST"], true), "CHECK TABLE `d`.`a`, `d`.`b` QUICK FAST");
        assert_eq!(Diagnostic::Repair.sql("d", &t[..1], &["USE_FRM"], true), "REPAIR LOCAL TABLE `d`.`a` USE_FRM");
        assert_eq!(flush_sql("LOGS", true).unwrap(), "FLUSH LOCAL LOGS");
        assert!(flush_sql("LOGS; DROP", false).is_err());
        assert!(flush_unsupported("QUERY CACHE", Flavor::MySql, 8, 0).is_some());
        assert!(flush_unsupported("QUERY CACHE", Flavor::MariaDb, 11, 4).is_none());
    }

    #[test]
    fn bulk_drop_order() {
        let v = drop_objects_sql("d", &[(ObjectKind::Table, "t".into()), (ObjectKind::Trigger, "g".into())]);
        assert!(v[1].starts_with("DROP TRIGGER") && v[2].starts_with("DROP TABLE"), "{v:?}");
    }
}
