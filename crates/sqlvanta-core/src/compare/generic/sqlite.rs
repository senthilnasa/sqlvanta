//! SQLite: attached database to attached database, from the stored `CREATE`
//! statements, so collations, checks and partial indexes survive unchanged.
//!
//! Changes `ALTER TABLE` cannot make rebuild the table the way the designer
//! does (create, copy, drop, rename), with the source's own definition.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use rusqlite::Connection as Db;

use super::{canonical, children, tokens, topo, Builder, Mode, Part, Step, Tok};
use crate::compare::schema::{ApplyFailure, ApplyReport, DiffKind, SchemaCompareOptions, SchemaDiff};
use crate::db::CancelToken;
use crate::engine::sqlite::table_parts;
use crate::engine::{Backend, Dialect, Session};
use crate::{Error, Result};

// Phases, in execution order.
const DROP_TRIGGER: u16 = 10;
const DROP_VIEW: u16 = 20;
const DROP_INDEX: u16 = 30;
const TABLE: u16 = 60;
const INDEX: u16 = 75;
const VIEW: u16 = 80;
const TRIGGER: u16 = 90;
const DROP_TABLE: u16 = 95;

fn q(name: &str) -> String {
    Dialect::Sqlite.quote_ident(name)
}

fn qt(db: &str, name: &str) -> String {
    format!("{}.{}", q(db), q(name))
}

fn lit(v: &str) -> String {
    Dialect::Sqlite.quote_literal(v)
}

/// A column or table constraint of a `CREATE TABLE`.
#[derive(Clone)]
struct Def {
    text: String,
    /// Column name, or what identifies the constraint.
    key: String,
    /// "Column", "Key", "Foreign key" or "Check".
    kind: &'static str,
    cmp: String,
}

#[derive(Default)]
struct Table {
    sql: String,
    defs: Vec<Def>,
    options: String,
    /// Columns that hold values (not generated), lower case.
    stored: Vec<String>,
    generated: Vec<String>,
    is_virtual: bool,
    indexes: BTreeMap<String, String>,
    /// Last number given out by `AUTOINCREMENT`.
    sequence: Option<i64>,
}

#[derive(Default)]
struct Side {
    tables: BTreeMap<String, Table>,
    views: BTreeMap<String, String>,
    /// Name → (table, statement).
    triggers: BTreeMap<String, (String, String)>,
}

/// `DEFAULT (1)` and `DEFAULT 1` are the same.
fn normal(text: &str) -> String {
    let words: Vec<String> = canonical(text, false).split(' ').map(str::to_string).collect();
    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    while i < words.len() {
        if words[i] == "(" && out.last().is_some_and(|w| w == "default") && words.get(i + 2).is_some_and(|w| w == ")") {
            out.push(words[i + 1].clone());
            i += 3;
            continue;
        }
        out.push(words[i].clone());
        i += 1;
    }
    out.join(" ")
}

fn definition(text: String) -> Def {
    let toks = tokens(&text);
    let toks: Vec<&Tok> = toks.iter().map(|t| &t.0).filter(|t| !matches!(t, Tok::Comment(_))).collect();
    let word = |i: usize| match toks.get(i) {
        Some(Tok::Word { text, quoted: false }) => text.to_ascii_uppercase(),
        _ => String::new(),
    };
    let name = |i: usize| match toks.get(i) {
        Some(Tok::Word { text, .. }) => text.to_lowercase(),
        Some(Tok::Str(s)) => s.trim_matches('\'').to_lowercase(),
        _ => String::new(),
    };
    let cmp = normal(&text);
    let (start, named) = if word(0) == "CONSTRAINT" { (2, Some(name(1))) } else { (0, None) };
    let kind = match word(start).as_str() {
        "PRIMARY" | "UNIQUE" => "Key",
        "FOREIGN" => "Foreign key",
        "CHECK" => "Check",
        _ => "Column",
    };
    // The column list identifies a key without a name.
    let columns = || cmp.split_once('(').and_then(|(_, r)| r.split_once(')')).map_or(String::new(), |(c, _)| c.to_string());
    let key = match (kind, named) {
        ("Column", _) => name(0),
        ("Key", _) if word(start) == "PRIMARY" => "primary key".into(),
        (_, Some(n)) => n,
        ("Key", None) => format!("unique ({})", columns()),
        ("Foreign key", None) => format!("foreign key ({})", columns()),
        _ => cmp.clone(),
    };
    Def { text, key, kind, cmp }
}

fn load(c: &mut Db, db: &str) -> Result<Side> {
    let mut side = Side::default();
    let shadow: HashSet<String> = {
        let mut st = c.prepare("SELECT name FROM pragma_table_list WHERE schema = ?1 AND type = 'shadow'")?;
        let rows = st.query_map([db], |r| r.get::<_, String>(0))?;
        rows.collect::<std::result::Result<_, _>>()?
    };
    let rows: Vec<(String, String, String, String)> = {
        let sql = format!(
            "SELECT type, name, tbl_name, sql FROM {}.sqlite_master WHERE sql IS NOT NULL AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' \
             ORDER BY type = 'table' DESC, name",
            q(db)
        );
        let mut st = c.prepare(&sql)?;
        let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
        rows.collect::<std::result::Result<_, _>>()?
    };
    for (kind, name, table, sql) in rows {
        let sql = sql.replace("\r\n", "\n");
        match kind.as_str() {
            "table" if !shadow.contains(&name) => {
                let is_virtual = canonical(&sql, false).starts_with("create virtual");
                let mut t = Table { is_virtual, ..Default::default() };
                if !is_virtual {
                    let (defs, options) =
                        table_parts(&sql).ok_or_else(|| Error::invalid(format!("Cannot read the definition of {name}")))?;
                    t.defs = defs.into_iter().map(definition).collect();
                    t.options = options.trim_end_matches(';').trim().to_string();
                    let mut st = c.prepare("SELECT name, hidden FROM pragma_table_xinfo(?1, ?2)")?;
                    let cols = st.query_map(rusqlite::params![name, db], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
                    for col in cols {
                        let (col, hidden) = col?;
                        match hidden {
                            0 => t.stored.push(col.to_lowercase()),
                            2 | 3 => t.generated.push(col.to_lowercase()),
                            _ => {}
                        }
                    }
                }
                t.sql = sql;
                side.tables.insert(name, t);
            }
            "index" => {
                if let Some(t) = side.tables.get_mut(&table) {
                    t.indexes.insert(name, sql);
                }
            }
            "view" => {
                side.views.insert(name, sql);
            }
            "trigger" => {
                side.triggers.insert(name, (table, sql));
            }
            _ => {}
        }
    }
    let has_sequence: i64 =
        c.query_row(&format!("SELECT count(*) FROM {}.sqlite_master WHERE name = 'sqlite_sequence'", q(db)), [], |r| r.get(0))?;
    if has_sequence > 0 {
        let mut st = c.prepare(&format!("SELECT name, seq FROM {}.sqlite_sequence", q(db)))?;
        let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
        for row in rows {
            let (name, seq) = row?;
            if let Some(t) = side.tables.get_mut(&name) {
                t.sequence = Some(seq);
            }
        }
    }
    Ok(side)
}

/// Put `db.` and a quoted name into a `CREATE ...` statement.
fn qualify(sql: &str, db: &str, name: &str) -> String {
    let toks = tokens(sql);
    let is = |i: usize, words: &[&str]| matches!(toks.get(i), Some((Tok::Word { text, quoted: false }, ..)) if words.iter().any(|w| text.eq_ignore_ascii_case(w)));
    let Some(mut i) = (0..toks.len()).find(|&i| is(i, &["TABLE", "INDEX", "VIEW", "TRIGGER"])) else {
        return sql.to_string();
    };
    i += 1;
    if is(i, &["IF"]) {
        i += 3;
    }
    let mut end = i;
    if matches!(toks.get(i + 1), Some((Tok::Sym('.'), ..))) {
        end = i + 2;
    }
    let (Some(a), Some(b)) = (toks.get(i), toks.get(end)) else { return sql.to_string() };
    format!("{}{}{}", &sql[..a.1], qt(db, name), &sql[b.2..])
}

fn create_sql(name: &str, defs: &[Def], options: &str) -> String {
    let body = defs.iter().map(|d| format!("    {}", d.text)).collect::<Vec<_>>().join(",\n");
    let options = if options.is_empty() { String::new() } else { format!(" {options}") };
    format!("CREATE TABLE {name} (\n{body}\n){options}")
}

fn table_text(t: &Table) -> String {
    let mut s = format!("{};\n", t.sql);
    for i in t.indexes.values() {
        s.push_str(&format!("{i};\n"));
    }
    s
}

fn has_primary_key(t: &[Def]) -> bool {
    t.iter().any(|d| d.cmp.contains("primary key"))
}

/// The source's definitions, plus what only the target has when it is kept.
fn merged(s: &Table, t: &Table, keep: bool) -> Vec<Def> {
    let mut columns: Vec<Def> = s.defs.iter().filter(|d| d.kind == "Column").cloned().collect();
    let mut constraints: Vec<Def> = s.defs.iter().filter(|d| d.kind != "Column").cloned().collect();
    if keep {
        for d in &t.defs {
            let present = s.defs.iter().any(|x| (x.kind == "Column") == (d.kind == "Column") && x.key == d.key);
            if present || (d.key == "primary key" && has_primary_key(&s.defs)) {
                continue;
            }
            if d.kind == "Column" {
                columns.push(d.clone());
            } else {
                constraints.push(d.clone());
            }
        }
    }
    columns.extend(constraints);
    columns
}

enum Change {
    None,
    /// Columns `ALTER TABLE ... ADD COLUMN` can append.
    Add(Vec<Def>),
    Rebuild,
}

/// Whether `ADD COLUMN` accepts this definition on a table with rows.
fn addable(d: &Def) -> bool {
    let words: Vec<&str> = d.cmp.split(' ').collect();
    let default = words.iter().position(|w| *w == "default").and_then(|i| words.get(i + 1));
    let not_null = words.windows(2).any(|w| w == ["not", "null"]);
    !words.iter().any(|w| matches!(*w, "primary" | "unique" | "stored"))
        && !default.is_some_and(|v| *v == "(" || v.starts_with("current_"))
        && !(not_null && default.is_none_or(|v| *v == "null"))
}

fn change(source: &[Def], wanted: &[Def], old: &[Def], options_differ: bool) -> Change {
    let columns = |v: &[Def]| v.iter().filter(|d| d.kind == "Column").cloned().collect::<Vec<_>>();
    let constraints = |v: &[Def]| v.iter().filter(|d| d.kind != "Column").map(|d| (d.key.clone(), d.cmp.clone())).collect::<BTreeSet<_>>();
    let (new_cols, old_cols) = (columns(wanted), columns(old));
    if options_differ || constraints(wanted) != constraints(old) {
        return Change::Rebuild;
    }
    let same = |a: &Def| old_cols.iter().any(|b| a.key == b.key && a.cmp == b.cmp);
    let present = |a: &Def| old_cols.iter().any(|b| a.key == b.key);
    if old_cols.iter().any(|o| !new_cols.iter().any(|n| n.key == o.key)) || new_cols.iter().any(|n| present(n) && !same(n)) {
        return Change::Rebuild;
    }
    // Order counts for the source's columns only; kept ones may stay put.
    let of_source = |v: &[Def]| {
        v.iter().filter(|d| source.iter().any(|s| s.kind == "Column" && s.key == d.key)).map(|d| d.key.clone()).collect::<Vec<_>>()
    };
    let new_order = of_source(&new_cols);
    let old_order = of_source(&old_cols);
    let added: Vec<Def> = new_cols.iter().filter(|n| !present(n)).cloned().collect();
    if !new_order.starts_with(&old_order) {
        return Change::Rebuild;
    }
    if added.is_empty() {
        return Change::None;
    }
    // Appended columns must come after every existing one.
    let appended = new_order.len() >= old_order.len() && added.iter().all(|a| !old_order.contains(&a.key));
    if appended && added.iter().all(addable) {
        Change::Add(added)
    } else {
        Change::Rebuild
    }
}

fn names<'a, V>(a: &'a BTreeMap<String, V>, b: &'a BTreeMap<String, V>) -> BTreeSet<&'a String> {
    a.keys().chain(b.keys()).collect()
}

/// A view after the views it mentions.
fn view_order(views: &BTreeMap<String, String>) -> std::collections::HashMap<String, u32> {
    let nodes: Vec<String> = views.keys().cloned().collect();
    let mut edges = Vec::new();
    for (name, sql) in views {
        for (t, ..) in tokens(sql) {
            let Tok::Word { text, .. } = t else { continue };
            if let Some(other) = nodes.iter().find(|n| n.eq_ignore_ascii_case(&text) && *n != name) {
                edges.push((name.clone(), other.clone()));
            }
        }
    }
    topo(&nodes, &edges)
}

pub(super) async fn compare(src: &Session, src_db: &str, dst: &Session, dst_db: &str, opts: &SchemaCompareOptions) -> Result<SchemaDiff> {
    let (Backend::Sqlite(sa), Backend::Sqlite(sb)) = (&src.backend, &dst.backend) else {
        return Err(Error::invalid("Not an SQLite connection"));
    };
    let (ca, cb) = tokio::try_join!(sa.conn(), sb.conn())?;
    let (from, to) = (src_db.to_string(), dst_db.to_string());
    let a = ca.locked(move |c| load(c, &from)).await?;
    let b = cb.locked(move |c| load(c, &to)).await?;
    Ok(build(&a, &b, src_db, dst_db, opts))
}

fn build(a: &Side, b: &Side, src_db: &str, dst_db: &str, opts: &SchemaCompareOptions) -> SchemaDiff {
    let mut out = Builder::default();
    let db = dst_db;
    // Triggers of rebuilt tables and re-created views, with the items that
    // need them back, per script.
    let mut lost: Vec<(Mode, String, usize)> = Vec::new();
    if opts.tables {
        for name in names(&a.tables, &b.tables) {
            table(&mut out, db, name, a.tables.get(name), b.tables.get(name), &mut lost);
        }
    }

    if opts.views {
        let (order, old_order) = (view_order(&a.views), view_order(&b.views));
        for name in names(&a.views, &b.views) {
            let (s, t) = (a.views.get(name), b.views.get(name));
            let item = out.item(DiffKind::View, name, s.map(|v| format!("{v};")), t.map(|v| format!("{v};")));
            let same = matches!((s, t), (Some(s), Some(t)) if canonical(s, !opts.ignore_comments) == canonical(t, !opts.ignore_comments));
            if same {
                continue;
            }
            if t.is_some() {
                let rank = (DROP_VIEW, u32::MAX - old_order[name]);
                let mode = if s.is_some() { Mode::Both } else { Mode::Full };
                out.step(mode, rank, item, format!("DROP VIEW IF EXISTS {}", qt(db, name)));
                lost.push((mode, name.clone(), item));
            }
            if let Some(s) = s {
                out.step(Mode::Both, (VIEW, order[name]), item, qualify(s, db, name));
            }
        }
    }

    if opts.triggers {
        for name in names(&a.triggers, &b.triggers) {
            let (s, t) = (a.triggers.get(name), b.triggers.get(name));
            let item = out.item(DiffKind::Trigger, name, s.map(|x| format!("{};", x.1)), t.map(|x| format!("{};", x.1)));
            let same =
                matches!((s, t), (Some(s), Some(t)) if canonical(&s.1, !opts.ignore_comments) == canonical(&t.1, !opts.ignore_comments));
            if !same {
                if t.is_some() {
                    let mode = if s.is_some() { Mode::Both } else { Mode::Full };
                    out.step(mode, (DROP_TRIGGER, 0), item, format!("DROP TRIGGER IF EXISTS {}", qt(db, name)));
                }
                if let Some(s) = s {
                    out.step(Mode::Both, (TRIGGER, 0), item, qualify(&s.1, db, name));
                }
            }
        }
    }

    // Triggers that went with a rebuilt table or view.
    for (mode, table, owner) in lost {
        for (name, (_, sql)) in b.triggers.iter().filter(|(_, (on, _))| on.eq_ignore_ascii_case(&table)) {
            match a.triggers.get(name) {
                // Triggers not being compared stay as they are.
                _ if !opts.triggers => out.step(mode, (TRIGGER, 0), owner, qualify(sql, db, name)),
                Some(source) => out.step(mode, (TRIGGER, 0), owner, qualify(&source.1, db, name)),
                // Only in the target: stays unless drops are wanted.
                None if mode != Mode::Full => out.step(Mode::Safe, (TRIGGER, 0), owner, qualify(sql, db, name)),
                None => {}
            }
        }
    }
    out.finish(Dialect::Sqlite, src_db, dst_db)
}

fn table(out: &mut Builder, db: &str, name: &str, s: Option<&Table>, t: Option<&Table>, lost: &mut Vec<(Mode, String, usize)>) {
    let item = out.item(DiffKind::Table, name, s.map(table_text), t.map(table_text));
    let mut list = Vec::new();
    for kind in ["Column", "Key", "Foreign key", "Check"] {
        let parts = |t: Option<&Table>| {
            t.map(|t| {
                t.defs
                    .iter()
                    .filter(|d| d.kind == kind)
                    .map(|d| Part { key: d.key.clone(), name: d.key.clone(), text: d.text.clone(), cmp: d.cmp.clone() })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
        };
        children(&mut list, kind, &parts(s), &parts(t));
    }
    let index_parts = |t: Option<&Table>| {
        t.map(|t| {
            t.indexes
                .iter()
                .map(|(n, sql)| Part { key: n.to_lowercase(), name: n.clone(), text: sql.clone(), cmp: normal(sql) })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default()
    };
    children(&mut list, "Index", &index_parts(s), &index_parts(t));
    out.items[item].children = list;

    let target = qt(db, name);
    let create_index = |out: &mut Builder, mode: Mode, index: &str, sql: &str| {
        out.step(mode, (INDEX, 0), item, qualify(sql, db, index));
    };
    let (s, t) = match (s, t) {
        (Some(s), None) => {
            out.step(Mode::Both, (TABLE, 0), item, qualify(&s.sql, db, name));
            for (i, sql) in &s.indexes {
                create_index(out, Mode::Both, i, sql);
            }
            return;
        }
        (None, Some(_)) => {
            let loss = format!("drops table {name} and its rows");
            out.lossy_step(Mode::Full, (DROP_TABLE, 0), item, format!("DROP TABLE IF EXISTS {target}"), Some(&loss));
            return;
        }
        (None, None) => return,
        (Some(s), Some(t)) => (s, t),
    };

    if s.is_virtual || t.is_virtual {
        if normal(&s.sql) != normal(&t.sql) {
            let loss = format!("drops the virtual table {name} and its contents");
            out.lossy_step(Mode::Both, (TABLE, 0), item, format!("DROP TABLE {target}"), Some(&loss));
            out.step(Mode::Both, (TABLE, 0), item, qualify(&s.sql, db, name));
        }
        return;
    }

    for (mode, keep) in [(Mode::Safe, true), (Mode::Full, false)] {
        let wanted = merged(s, t, keep);
        let how = change(&s.defs, &wanted, &t.defs, normal(&s.options) != normal(&t.options));
        if let Change::Rebuild = how {
            rebuild(out, db, name, item, mode, &wanted, s, t);
            lost.push((mode, name.to_string(), item));
            for (i, sql) in &s.indexes {
                create_index(out, mode, i, sql);
            }
            if keep {
                for (i, sql) in t.indexes.iter().filter(|(i, _)| !s.indexes.contains_key(*i)) {
                    create_index(out, mode, i, sql);
                }
            }
            continue;
        }
        if let Change::Add(columns) = how {
            for d in columns {
                out.step(mode, (TABLE, 0), item, format!("ALTER TABLE {target} ADD COLUMN {}", d.text));
            }
        }
        for index in names(&s.indexes, &t.indexes) {
            let (x, y) = (s.indexes.get(index), t.indexes.get(index));
            if matches!((x, y), (Some(x), Some(y)) if normal(x) == normal(y)) {
                continue;
            }
            if y.is_some() && (x.is_some() || !keep) {
                out.step(mode, (DROP_INDEX, 0), item, format!("DROP INDEX IF EXISTS {}", qt(db, index)));
            }
            if let Some(x) = x {
                create_index(out, mode, index, x);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn rebuild(out: &mut Builder, db: &str, name: &str, item: usize, mode: Mode, wanted: &[Def], s: &Table, t: &Table) {
    let temp = format!("__sv_rebuild_{name}");
    let step = (TABLE, 0);
    out.step(mode, step, item, create_sql(&qt(db, &temp), wanted, &s.options));
    // Values of the columns both have.
    let mut columns: Vec<String> = wanted
        .iter()
        .filter(|d| d.kind == "Column" && t.stored.contains(&d.key) && !s.generated.contains(&d.key))
        .map(|d| q(&d.key))
        .collect();
    let without_rowid = |o: &str| normal(o).contains("without rowid");
    if !has_primary_key(wanted) && !has_primary_key(&t.defs) && !without_rowid(&s.options) && !without_rowid(&t.options) {
        columns.insert(0, "rowid".into());
    }
    let mut lost: Vec<&str> =
        t.defs.iter().filter(|d| d.kind == "Column" && !wanted.iter().any(|w| w.key == d.key)).map(|d| d.key.as_str()).collect();
    lost.extend(t.stored.iter().filter(|c| s.generated.contains(c)).map(String::as_str));
    let loss = (!lost.is_empty()).then(|| format!("drops the values of {name}.{}", lost.join(", ")));
    if !columns.is_empty() {
        let list = columns.join(", ");
        let copy = format!("INSERT INTO {} ({list}) SELECT {list} FROM {}", qt(db, &temp), qt(db, name));
        out.lossy_step(mode, step, item, copy, loss.as_deref());
    }
    out.step(mode, step, item, format!("DROP TABLE {}", qt(db, name)));
    out.step(mode, step, item, format!("ALTER TABLE {} RENAME TO {}", qt(db, &temp), q(name)));
    // Numbers that were given out are not used again.
    if let Some(seq) = t.sequence.filter(|_| wanted.iter().any(|d| d.cmp.contains("autoincrement"))) {
        let table = format!("{}.sqlite_sequence", q(db));
        out.step(
            mode,
            step,
            item,
            format!(
                "INSERT INTO {table} (name, seq) SELECT {0}, {seq} WHERE NOT EXISTS (SELECT 1 FROM {table} WHERE name = {0})",
                lit(name)
            ),
        );
        out.step(mode, step, item, format!("UPDATE {table} SET seq = max(seq, {seq}) WHERE name = {}", lit(name)));
    }
}

/// Views that cannot be read and rows that break a foreign key.
fn problems(c: &Db, db: &str) -> (BTreeSet<String>, i64) {
    let mut broken = BTreeSet::new();
    let views: Vec<String> = c
        .prepare(&format!("SELECT name FROM {}.sqlite_master WHERE type = 'view'", q(db)))
        .and_then(|mut st| st.query_map([], |r| r.get(0)).and_then(Iterator::collect))
        .unwrap_or_default();
    for v in views {
        if let Err(e) = c.prepare(&format!("SELECT * FROM {} LIMIT 0", qt(db, &v))) {
            broken.insert(format!("view {v}: {e}"));
        }
    }
    let violations =
        c.query_row("SELECT count(*) FROM pragma_foreign_key_check(NULL, ?1)", [db], |r| r.get::<_, i64>(0)).unwrap_or_default();
    (broken, violations)
}

/// Run the steps in one transaction, with the database locked throughout.
pub(super) async fn apply(target: &Session, db: &str, steps: &[&Step], cancel: &CancelToken) -> Result<ApplyReport> {
    let Backend::Sqlite(session) = &target.backend else {
        return Err(Error::invalid("Not an SQLite connection"));
    };
    let conn = session.conn().await?;
    let steps: Vec<Step> = steps.iter().map(|s| (*s).clone()).collect();
    let (db, cancel) = (db.to_string(), cancel.clone());
    conn.locked(move |c| {
        let pragma = |c: &Db, name: &str| c.query_row(&format!("PRAGMA {name}"), [], |r| r.get::<_, i64>(0));
        let (foreign_keys, legacy) = (pragma(c, "foreign_keys")?, pragma(c, "legacy_alter_table")?);
        c.execute_batch("PRAGMA foreign_keys=OFF; PRAGMA legacy_alter_table=ON")?;
        let mut report = ApplyReport::default();
        let outcome = (|| -> Result<()> {
            let (broken, violations) = problems(c, &db);
            c.execute_batch("BEGIN IMMEDIATE")?;
            for step in &steps {
                if cancel.is_cancelled() {
                    report.cancelled = true;
                    break;
                }
                match c.execute_batch(&step.sql) {
                    Ok(()) => report.statements_executed += 1,
                    Err(e) => {
                        report.failures.push(ApplyFailure { item: step.owners[0], sql: step.sql.clone(), error: e.to_string() });
                        break;
                    }
                }
            }
            if !report.cancelled && report.failures.is_empty() {
                let (now_broken, now_violations) = problems(c, &db);
                let mut error = now_broken.difference(&broken).cloned().collect::<Vec<_>>().join("; ");
                if now_violations > violations {
                    error = format!("{} row(s) would break a foreign key. {error}", now_violations - violations);
                }
                if !error.is_empty() {
                    report.failures.push(ApplyFailure { item: 0, sql: "COMMIT".into(), error });
                } else if let Err(e) = c.execute_batch("COMMIT") {
                    report.failures.push(ApplyFailure { item: 0, sql: "COMMIT".into(), error: e.to_string() });
                }
            }
            Ok(())
        })();
        report.rolled_back = report.cancelled || !report.failures.is_empty();
        if !c.is_autocommit() {
            c.execute_batch("ROLLBACK")?;
        }
        c.execute_batch(&format!("PRAGMA legacy_alter_table={legacy}; PRAGMA foreign_keys={foreign_keys}"))?;
        outcome.map(|()| report)
    })
    .await
}
