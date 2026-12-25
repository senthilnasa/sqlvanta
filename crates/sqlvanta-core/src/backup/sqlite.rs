//! SQL dump of a SQLite database: the stored `CREATE` statements and the rows,
//! read in one transaction.

use std::ffi::CString;
use std::fmt::Write as _;

use rusqlite::types::ValueRef;
use rusqlite::Connection;
use tokio::sync::mpsc;

use super::shared::{Dump, Inserts};
use super::{wanted, DumpPhase};
use crate::db::meta::ObjectKind;
use crate::engine::{Dialect, Session};
use crate::sql::classify::leading_keywords;
use crate::{Error, Result};

pub(super) const HEADER: &str = "PRAGMA foreign_keys = OFF;\nBEGIN TRANSACTION;\n\n";
pub(super) const FOOTER: &str = "COMMIT;\nPRAGMA foreign_keys = ON;\n";

fn q(name: &str) -> String {
    Dialect::Sqlite.quote_ident(name)
}

fn lit(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

struct Object {
    kind: String,
    name: String,
    table: String,
    sql: String,
}

struct Table {
    name: String,
    sql: String,
    /// Columns that are inserted, `rowid` first when it has to be kept.
    columns: Vec<String>,
}

/// What the reading thread sends.
enum Item {
    Table(String),
    Row(String),
}

/// Append a value as a SQL literal that gives back the same value and type.
fn literal(out: &mut String, value: ValueRef<'_>) {
    let hex = |out: &mut String, b: &[u8]| {
        out.push_str("X'");
        for x in b {
            let _ = write!(out, "{x:02X}");
        }
        out.push('\'');
    };
    match value {
        ValueRef::Null => out.push_str("NULL"),
        ValueRef::Integer(i) => {
            let _ = write!(out, "{i}");
        }
        ValueRef::Real(f) if f.is_nan() => out.push_str("NULL"),
        ValueRef::Real(f) if f.is_infinite() => out.push_str(if f > 0.0 { "9e999" } else { "-9e999" }),
        // Debug keeps every digit and always marks the number as a real.
        ValueRef::Real(f) => {
            let _ = write!(out, "{f:?}");
        }
        ValueRef::Text(t) => match std::str::from_utf8(t) {
            Ok(s) if !s.contains('\0') => {
                out.push_str(&lit(s));
            }
            _ => {
                out.push_str("CAST(");
                hex(out, t);
                out.push_str(" AS TEXT)");
            }
        },
        ValueRef::Blob(b) => hex(out, b),
    }
}

fn read_objects(c: &Connection, db: &str) -> Result<Vec<Object>> {
    let mut stmt = c.prepare(&format!(
        "SELECT type, name, tbl_name, sql FROM {}.sqlite_master WHERE sql IS NOT NULL AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' \
         ORDER BY rowid",
        q(db)
    ))?;
    let rows = stmt.query_map([], |r| Ok(Object { kind: r.get(0)?, name: r.get(1)?, table: r.get(2)?, sql: r.get(3)? }))?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

/// Whether `sql`, stored in `sqlite_master` for an object of `kind`, is exactly
/// one statement that creates such an object. The column is free text in a
/// crafted file, and the dump copies it into a script.
fn single_create(kind: &str, sql: &str) -> bool {
    let words = leading_keywords(sql, 3);
    let word = |i: usize| words.get(i).map(String::as_str).unwrap_or("");
    let expected = word(0) == "CREATE"
        && match kind {
            "table" => word(1) == "TABLE" || (word(1) == "VIRTUAL" && word(2) == "TABLE"),
            "index" => word(1) == "INDEX" || (word(1) == "UNIQUE" && word(2) == "INDEX"),
            "view" => word(1) == "VIEW",
            "trigger" => word(1) == "TRIGGER",
            _ => false,
        };
    // No `;` may end a statement before the end of the text, as SQLite itself
    // reads it (strings, comments, trigger bodies).
    expected
        && sql.match_indices(';').all(|(at, _)| {
            let rest = sql[at + 1..].trim();
            let complete = CString::new(&sql[..=at]).is_ok_and(|head| {
                // SAFETY: a NUL-terminated string that SQLite only reads.
                unsafe { rusqlite::ffi::sqlite3_complete(head.as_ptr()) != 0 }
            });
            !complete || rest.is_empty()
        })
}

/// The type `pragma_table_list` gives: `table`, `virtual` or `shadow`.
fn table_type(c: &Connection, db: &str, name: &str) -> Result<(String, bool)> {
    let mut stmt = c.prepare("SELECT type, wr FROM pragma_table_list WHERE schema = ?1 AND name = ?2")?;
    let mut rows = stmt.query([db, name])?;
    Ok(match rows.next()? {
        Some(r) => (r.get(0)?, r.get::<_, i64>(1)? != 0),
        None => ("table".into(), false),
    })
}

fn table_columns(c: &Connection, db: &str, name: &str, without_rowid: bool, virtual_table: bool) -> Result<Vec<String>> {
    let mut stmt = c.prepare("SELECT name, type, pk, hidden FROM pragma_table_xinfo(?1, ?2) ORDER BY cid")?;
    let rows =
        stmt.query_map([name, db], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?)))?;
    let all: Vec<_> = rows.collect::<std::result::Result<_, _>>()?;
    // An INTEGER PRIMARY KEY is the rowid itself.
    let pk: Vec<_> = all.iter().filter(|c| c.2 > 0).collect();
    let alias = !without_rowid && pk.len() == 1 && pk[0].1.eq_ignore_ascii_case("integer");
    let mut columns: Vec<String> = all.iter().filter(|c| c.3 == 0).map(|c| c.0.clone()).collect();
    let taken = |n: &str| all.iter().any(|c| c.0.eq_ignore_ascii_case(n));
    if !without_rowid && !alias && (virtual_table || !taken("rowid")) {
        columns.insert(0, "rowid".into());
    }
    Ok(columns)
}

/// Read the schema, then stream the rows to the writer.
fn read(c: &Connection, db: &str, tables: &[Table], tx: &mpsc::Sender<Result<Item>>) -> Result<()> {
    for t in tables {
        if tx.blocking_send(Ok(Item::Table(t.name.clone()))).is_err() {
            return Ok(());
        }
        if t.columns.is_empty() {
            continue;
        }
        let list = t.columns.iter().map(|n| q(n)).collect::<Vec<_>>().join(", ");
        let mut stmt = c.prepare(&format!("SELECT {list} FROM {}.{}", q(db), q(&t.name)))?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let mut tuple = String::from("(");
            for i in 0..t.columns.len() {
                if i > 0 {
                    tuple.push(',');
                }
                literal(&mut tuple, row.get_ref(i)?);
            }
            tuple.push(')');
            if tx.blocking_send(Ok(Item::Row(tuple))).is_err() {
                return Ok(());
            }
        }
    }
    Ok(())
}

pub(super) async fn dump(session: &Session, dump: &mut Dump<'_, '_>) -> Result<()> {
    let lite = session.as_sqlite().ok_or_else(|| Error::invalid("Not a SQLite connection"))?;
    let conn = lite.separate().await?;
    let db = dump.opts.databases[0].clone();
    if dump.opts.databases.len() != 1 || db != "main" {
        return Err(Error::invalid("A SQLite dump covers the database file of the connection (main)"));
    }
    dump.database = db.clone();
    dump.stats.databases = 1;
    let opts = dump.opts;
    if opts.single_transaction {
        conn.execute_batch("BEGIN")?;
    }
    let objects = read_objects(&conn, &db)?;
    if let Some(list) = &opts.tables {
        if let Some(t) = list.iter().find(|t| !objects.iter().any(|o| &o.name == *t && matches!(o.kind.as_str(), "table" | "view"))) {
            return Err(Error::invalid(format!("Table '{t}' does not exist")));
        }
    }
    let (objects, odd): (Vec<_>, Vec<_>) = objects.into_iter().partition(|o| single_create(&o.kind, &o.sql));
    for o in odd {
        dump.stats.warnings.push(format!("{} {} skipped: its stored definition is not one CREATE statement", o.kind, o.name));
    }
    let mut tables = Vec::new();
    for o in objects.iter().filter(|o| o.kind == "table" && wanted(opts, ObjectKind::Table, &o.name, None)) {
        let (kind, without_rowid) = table_type(&conn, &db, &o.name)?;
        if kind == "shadow" {
            continue;
        }
        let virtual_table = kind == "virtual";
        tables.push(Table {
            name: o.name.clone(),
            sql: o.sql.clone(),
            columns: table_columns(&conn, &db, &o.name, without_rowid, virtual_table)?,
        });
    }
    let autoincrement: Vec<(String, i64)> = if opts.data {
        match conn.prepare(&format!("SELECT name, seq FROM {}.sqlite_sequence", q(&db))) {
            Ok(mut s) => s.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<std::result::Result<_, _>>()?,
            Err(_) => Vec::new(),
        }
    } else {
        Vec::new()
    };
    let views: Vec<&Object> =
        objects.iter().filter(|o| o.kind == "view" && opts.views && wanted(opts, ObjectKind::View, &o.name, None)).collect();
    let triggers: Vec<&Object> = objects
        .iter()
        .filter(|o| o.kind == "trigger" && opts.triggers && wanted(opts, ObjectKind::Trigger, &o.name, Some(&o.table)))
        .collect();

    if opts.structure {
        dump.file("structure", "")?;
        if opts.add_drop {
            for t in &triggers {
                dump.w(&format!("DROP TRIGGER IF EXISTS {};\n", q(&t.name)))?;
            }
            for v in views.iter().rev() {
                dump.w(&format!("DROP VIEW IF EXISTS {};\n", q(&v.name)))?;
            }
            for t in tables.iter().rev() {
                dump.w(&format!("DROP TABLE IF EXISTS {};\n", q(&t.name)))?;
            }
        }
        for t in &tables {
            dump.w(&format!("{};\n", t.sql))?;
        }
        dump.w("\n")?;
    }

    let total = tables.len();
    if opts.data {
        let (tx, mut rx) = mpsc::channel(512);
        let list: Vec<Table> =
            tables.iter().map(|t| Table { name: t.name.clone(), sql: String::new(), columns: t.columns.clone() }).collect();
        let name = db.clone();
        let reader = tokio::task::spawn_blocking(move || {
            if let Err(e) = read(&conn, &name, &list, &tx) {
                let _ = tx.blocking_send(Err(e));
            }
        });
        let mut done = 0;
        let mut current: Option<(String, Inserts)> = None;
        while let Some(item) = rx.recv().await {
            match item? {
                Item::Table(name) => {
                    if let Some((_, mut i)) = current.take() {
                        i.flush(dump)?;
                        done += 1;
                    }
                    dump.check()?;
                    dump.progress(DumpPhase::Tables, &name, done, total);
                    dump.file(&format!("data_{name}"), "")?;
                    let t = tables.iter().find(|t| t.name == name);
                    let cols = t.map(|t| t.columns.iter().map(|c| q(c)).collect::<Vec<_>>().join(", ")).unwrap_or_default();
                    let head = format!("INSERT INTO {} ({cols}) VALUES", q(&name));
                    current = Some((name, Inserts::new(opts, head, ";\n", 1_000_000)));
                }
                Item::Row(tuple) => {
                    if let Some((name, inserts)) = &mut current {
                        inserts.push(dump, &tuple)?;
                        dump.row(name, done, total)?;
                    }
                }
            }
        }
        if let Some((_, mut i)) = current.take() {
            i.flush(dump)?;
        }
        reader.await.map_err(|e| Error::invalid(e.to_string()))?;
        for (name, seq) in &autoincrement {
            if tables.iter().any(|t| &t.name == name) {
                dump.w(&format!(
                    "DELETE FROM sqlite_sequence WHERE name = {0};\nINSERT INTO sqlite_sequence (name, seq) VALUES ({0}, {seq});\n",
                    lit(name)
                ))?;
            }
        }
    }
    dump.stats.tables = total;

    if opts.structure {
        dump.file("schema_after_data", "")?;
        for o in objects.iter().filter(|o| o.kind == "index" && tables.iter().any(|t| t.name == o.table)) {
            dump.w(&format!("{};\n", o.sql))?;
        }
        for (i, v) in views.iter().enumerate() {
            dump.progress(DumpPhase::Views, &v.name, i, views.len());
            dump.w(&format!("{};\n", v.sql))?;
            dump.stats.views += 1;
        }
        for (i, t) in triggers.iter().enumerate() {
            dump.progress(DumpPhase::Triggers, &t.name, i, triggers.len());
            dump.w(&format!("{};\n", t.sql))?;
            dump.stats.triggers += 1;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::single_create;

    #[test]
    fn stored_definitions_are_one_statement_of_their_kind() {
        assert!(single_create("view", "CREATE VIEW v AS SELECT ';' AS a -- ;\n"));
        assert!(single_create("table", "CREATE TABLE \"a;b\"(x)"));
        let trigger = "CREATE TRIGGER t AFTER INSERT ON a BEGIN UPDATE a SET x = CASE WHEN 1 THEN 2 END; SELECT 1; END";
        assert!(single_create("trigger", trigger));
        assert!(!single_create("trigger", &format!("{trigger}; DROP TABLE a")));
        assert!(!single_create("view", "CREATE VIEW v AS SELECT 1; ATTACH DATABASE 'x' AS p"));
        assert!(!single_create("view", "DROP TABLE a"));
        assert!(!single_create("table", "CREATE VIEW v AS SELECT 1"));
        // A block the line splitter would not close.
        assert!(!single_create("trigger", "CREATE TRIGGER t AFTER INSERT ON a BEGIN SELECT x$case; END; DROP TABLE a"));
    }
}
