//! SQL dump of Oracle schemas: definitions from `DBMS_METADATA`, rows read in
//! one `READ ONLY` transaction, constraints and indexes after the data.
//!
//! Names of the dumped schema are written without it, so that the script can be
//! restored under another name (`CURRENT_SCHEMA`).

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc;

use super::shared::{dependency_order, Dump};
use super::{wanted, DumpPhase};
use crate::db::meta::{ColumnInfo, ObjectKind};
use crate::db::Cell;
use crate::engine::oracle::script::{terminated, Lobs};
use crate::engine::oracle::{self as ora, OraConn};
use crate::engine::{Dialect, Session};
use crate::{Error, Result};

pub(super) const HEADER: &str = "SET DEFINE OFF;\nSET SQLBLANKLINES ON;\n\
ALTER SESSION SET NLS_DATE_FORMAT = 'YYYY-MM-DD HH24:MI:SS' NLS_TIMESTAMP_FORMAT = 'YYYY-MM-DD HH24:MI:SSXFF' \
NLS_TIMESTAMP_TZ_FORMAT = 'YYYY-MM-DD HH24:MI:SSXFF TZR' NLS_NUMERIC_CHARACTERS = '.,' TIME_ZONE = '+00:00';\n\n";
pub(super) const FOOTER: &str = "COMMIT;\n";

fn q(name: &str) -> String {
    Dialect::Oracle.quote_ident(name)
}

fn lit(v: &str) -> String {
    Dialect::Oracle.quote_literal(v)
}

/// Remove `"OWNER".` from a definition, leaving strings and comments alone.
pub(crate) fn unqualify(sql: &str, owner: &str) -> String {
    let prefix = format!("\"{owner}\".");
    let b = sql.as_bytes();
    let n = b.len();
    let mut out = String::with_capacity(n);
    let (mut i, mut from) = (0, 0);
    let after = |start: usize, pat: &str| sql[start.min(n)..].find(pat).map_or(n, |p| start + p + pat.len());
    while i < n {
        match b[i] {
            b'\'' => i = after(i + 1, "'"),
            b'-' if b.get(i + 1) == Some(&b'-') => i = after(i + 2, "\n"),
            b'/' if b.get(i + 1) == Some(&b'*') => i = after(i + 2, "*/"),
            b'"' if sql[i..].starts_with(&prefix) => {
                out.push_str(&sql[from..i]);
                i += prefix.len();
                from = i;
            }
            b'"' => i = after(i + 1, "\""),
            _ => i += 1,
        }
    }
    out.push_str(&sql[from..]);
    out
}

/// A drop that does not fail when there is nothing to drop.
fn drop_if_exists(statement: &str, missing: i32) -> String {
    format!(
        "BEGIN\n  EXECUTE IMMEDIATE {};\nEXCEPTION WHEN OTHERS THEN IF SQLCODE <> {missing} THEN RAISE; END IF;\nEND;\n/\n",
        lit(statement)
    )
}

struct Table {
    name: String,
    temporary: bool,
    external: bool,
    columns: Vec<ColumnInfo>,
}

impl Table {
    /// The columns whose values can be written.
    fn copied(&self) -> Vec<&ColumnInfo> {
        self.columns.iter().filter(|c| c.generation_expression.is_empty() && writable(&c.data_type)).collect()
    }
}

/// Object types, collections and `BFILE` pointers have no literal.
fn writable(data_type: &str) -> bool {
    let t = data_type.split('(').next().unwrap_or(data_type).trim();
    matches!(t, "VARCHAR2" | "NVARCHAR2" | "CHAR" | "NCHAR" | "NUMBER" | "FLOAT" | "BINARY_FLOAT" | "BINARY_DOUBLE" | "DATE" | "RAW")
        || matches!(t, "LONG" | "LONG RAW" | "CLOB" | "NCLOB" | "BLOB" | "ROWID" | "UROWID" | "JSON" | "BOOLEAN" | "VECTOR" | "XMLTYPE")
        || t.starts_with("TIMESTAMP")
        || t.starts_with("INTERVAL")
}

/// The value of one column as written in an `INSERT`.
fn value(lobs: &mut Lobs, column: &ColumnInfo, cell: &Cell) -> String {
    let t = column.data_type.as_str();
    match cell {
        Cell::Null => "NULL".into(),
        Cell::Text(s) if matches!(t, "BINARY_FLOAT" | "BINARY_DOUBLE") => match s.to_ascii_lowercase().as_str() {
            "inf" => "BINARY_DOUBLE_INFINITY".into(),
            "-inf" => "-BINARY_DOUBLE_INFINITY".into(),
            "nan" => "BINARY_DOUBLE_NAN".into(),
            _ => format!("TO_BINARY_DOUBLE({})", lit(s)),
        },
        other => {
            let numeric = matches!(t, "NUMBER" | "FLOAT");
            let v = lobs.literal(other, numeric);
            match t {
                "XMLTYPE" => format!("XMLTYPE({v})"),
                "VECTOR" => format!("TO_VECTOR({v})"),
                _ => v,
            }
        }
    }
}

fn name_of(r: &[Option<String>], i: usize) -> String {
    r.get(i).cloned().flatten().unwrap_or_default()
}

/// The names a query of one owner returns.
async fn names(conn: &OraConn, sql: &str, owner: &str) -> Result<Vec<String>> {
    Ok(conn.rows(sql, vec![ora::text(owner)]).await?.iter().map(|r| name_of(r, 0)).collect())
}

/// `DBMS_METADATA.GET_DDL` without the schema, or a warning.
async fn ddl(conn: &OraConn, dump: &mut Dump<'_, '_>, kind: &'static str, owner: &str, name: &str) -> Result<Option<String>> {
    let (o, n) = (owner.to_string(), name.to_string());
    match conn.call(move |c| ora::get_ddl(c, kind, &o, &n)).await {
        Ok(text) => {
            let text = unqualify(&text, owner);
            Ok(Some(match text.strip_prefix("CREATE OR REPLACE ") {
                Some(rest) if dump.opts.no_replace => format!("CREATE {rest}"),
                _ => text,
            }))
        }
        Err(e) => {
            let what = format!("{} {owner}.{name} ({e})", kind.to_ascii_lowercase().replace('_', " "));
            dump.skip(what)?;
            Ok(None)
        }
    }
}

/// Write a definition that already ends with `;` or a `/` line.
fn statement(dump: &mut Dump<'_, '_>, text: &str) -> Result<()> {
    let text = text.trim_end();
    let ended = text.ends_with(';') || text.ends_with("\n/");
    dump.w(&format!("{text}{}\n\n", if ended { "" } else { ";" }))
}

/// A view, materialized view or piece of stored code.
struct Code {
    kind: &'static str,
    name: String,
}

pub(super) async fn dump(session: &Session, dump: &mut Dump<'_, '_>) -> Result<()> {
    let oracle = session.as_oracle().ok_or_else(|| Error::invalid("Not an Oracle connection"))?;
    let mut conn = oracle.conn().await?;
    conn.run("ALTER SESSION SET TIME_ZONE = '+00:00'").await?;
    conn.run(
        "BEGIN DBMS_METADATA.SET_TRANSFORM_PARAM(DBMS_METADATA.SESSION_TRANSFORM, 'CONSTRAINTS', FALSE, 'TABLE'); \
         DBMS_METADATA.SET_TRANSFORM_PARAM(DBMS_METADATA.SESSION_TRANSFORM, 'REF_CONSTRAINTS', FALSE, 'TABLE'); END;",
    )
    .await?;
    let opts = dump.opts;
    if opts.drop_database {
        return Err(Error::invalid("An Oracle dump cannot drop its schema: that is the user manager's DROP USER"));
    }
    let databases = opts.databases.clone();
    for owner in &databases {
        if conn.rows("SELECT 1 FROM all_users WHERE username = :1", vec![ora::text(owner)]).await?.is_empty() {
            return Err(Error::invalid(format!("The schema '{owner}' does not exist")));
        }
    }
    // Foreign keys come last: they may point into a schema written later.
    let mut foreign_keys: Vec<(String, String)> = Vec::new();
    for owner in &databases {
        dump.check()?;
        dump.database = owner.clone();
        schema(&mut conn, dump, owner, &mut foreign_keys).await?;
        dump.stats.databases += 1;
    }
    if !foreign_keys.is_empty() {
        dump.file("foreign_keys", "")?;
        let mut current = "";
        for (owner, sql) in &foreign_keys {
            if opts.use_database && owner != current {
                dump.w(&format!("ALTER SESSION SET CURRENT_SCHEMA = {};\n\n", q(owner)))?;
                current = owner;
            }
            statement(dump, sql)?;
        }
    }
    Ok(())
}

async fn schema(conn: &mut OraConn, dump: &mut Dump<'_, '_>, owner: &str, foreign_keys: &mut Vec<(String, String)>) -> Result<()> {
    let opts = dump.opts;
    let context = if opts.use_database { format!("ALTER SESSION SET CURRENT_SCHEMA = {};\n\n", q(owner)) } else { String::new() };
    if !dump.sink.out.split() {
        dump.w(&context)?;
    }
    let chosen = |kind, name: &str, table: Option<&str>| wanted(opts, kind, name, table);

    // ------------------------------------------------------------- tables
    let rows = conn
        .rows(
            "SELECT t.table_name, t.temporary, (SELECT COUNT(*) FROM all_external_tables e WHERE e.owner = t.owner AND \
             e.table_name = t.table_name) FROM all_tables t WHERE t.owner = :1 AND t.secondary = 'N' AND t.nested = 'NO' \
             AND t.table_name NOT LIKE 'BIN$%' AND t.table_name NOT LIKE 'AQ$%' AND (t.iot_type IS NULL OR t.iot_type = 'IOT') \
             AND NOT EXISTS (SELECT 1 FROM all_mviews v WHERE v.owner = t.owner AND v.mview_name = t.table_name) \
             ORDER BY t.table_name",
            vec![ora::text(owner)],
        )
        .await?;
    if let Some(list) = &opts.tables {
        let views = names(conn, "SELECT view_name FROM all_views WHERE owner = :1", owner).await?;
        if let Some(t) = list.iter().find(|t| !rows.iter().any(|r| name_of(r, 0) == **t) && !views.contains(t)) {
            return Err(Error::invalid(format!("Table '{t}' does not exist")));
        }
    }
    let mut tables = Vec::new();
    for r in rows.iter().filter(|r| chosen(ObjectKind::Table, &name_of(r, 0), None)) {
        let name = name_of(r, 0);
        let mut columns = conn.columns(owner, &name).await?;
        columns.extend(conn.invisible_columns(owner, &name).await?);
        let lost: Vec<&str> =
            columns.iter().filter(|c| c.generation_expression.is_empty() && !writable(&c.data_type)).map(|c| c.name.as_str()).collect();
        if !lost.is_empty() && opts.data {
            dump.skip(format!("the values of {owner}.{name} ({}): their type has no SQL literal", lost.join(", ")))?;
        }
        tables.push(Table { temporary: name_of(r, 1) == "Y", external: name_of(r, 2) != "0", name, columns });
    }
    let whole = opts.objects.is_none() && opts.tables.is_none();

    // ------------------------------------------- sequences, synonyms, types
    // Identity columns own their sequences.
    let mut sequences = names(conn, "SELECT sequence_name FROM all_sequences WHERE sequence_owner = :1 ORDER BY 1", owner).await?;
    sequences.retain(|s| !s.starts_with("ISEQ$$_") && chosen(ObjectKind::Sequence, s, None) && opts.tables.is_none());
    let mut synonyms = names(conn, "SELECT synonym_name FROM all_synonyms WHERE owner = :1 ORDER BY 1", owner).await?;
    synonyms.retain(|s| chosen(ObjectKind::Synonym, s, None) && opts.tables.is_none());
    let mut code = Vec::new();
    let mut bodies = Vec::new();
    for r in conn
        .rows(
            "SELECT object_type, object_name FROM all_objects WHERE owner = :1 AND object_type IN \
             ('TYPE', 'TYPE BODY', 'VIEW', 'MATERIALIZED VIEW', 'PROCEDURE', 'FUNCTION', 'PACKAGE', 'PACKAGE BODY') \
             AND object_name NOT LIKE 'SYS\\_%' ESCAPE '\\' ORDER BY object_type, object_name",
            vec![ora::text(owner)],
        )
        .await?
    {
        let (kind, name) = (name_of(&r, 0), name_of(&r, 1));
        let (ddl_kind, object, on) = match kind.as_str() {
            "TYPE" => ("TYPE_SPEC", None, opts.routines),
            "TYPE BODY" => ("TYPE_BODY", None, opts.routines),
            "VIEW" => ("VIEW", Some(ObjectKind::View), opts.views),
            "MATERIALIZED VIEW" => ("MATERIALIZED_VIEW", Some(ObjectKind::MaterializedView), opts.views),
            "PROCEDURE" => ("PROCEDURE", Some(ObjectKind::Procedure), opts.routines),
            "FUNCTION" => ("FUNCTION", Some(ObjectKind::Function), opts.routines),
            "PACKAGE" => ("PACKAGE_SPEC", Some(ObjectKind::Package), opts.routines),
            _ => ("PACKAGE_BODY", Some(ObjectKind::Package), opts.routines),
        };
        let wanted = match object {
            Some(k) => chosen(k, &name, None) && (opts.tables.is_none() || k == ObjectKind::View),
            None => whole,
        };
        if !on || !wanted {
            continue;
        }
        let code_item = Code { kind: ddl_kind, name };
        if ddl_kind.ends_with("BODY") {
            bodies.push(code_item);
        } else {
            code.push(code_item);
        }
    }
    let code = in_order(conn, owner, code).await?;
    let (types, code): (Vec<Code>, Vec<Code>) = code.into_iter().partition(|c| c.kind == "TYPE_SPEC");
    let mut triggers = Vec::new();
    if opts.triggers {
        for r in conn
            .rows(
                "SELECT trigger_name, table_name FROM all_triggers WHERE owner = :1 AND trigger_name NOT LIKE 'BIN$%' \
                 AND base_object_type IN ('TABLE', 'VIEW', 'SCHEMA') ORDER BY 1",
                vec![ora::text(owner)],
            )
            .await?
        {
            let (name, table) = (name_of(&r, 0), name_of(&r, 1));
            if chosen(ObjectKind::Trigger, &name, Some(&table)) {
                triggers.push(name);
            }
        }
    }

    if opts.structure {
        dump.file(&format!("{owner}_structure"), &context)?;
        if opts.add_drop {
            for c in code.iter().rev() {
                let (word, missing) = match c.kind {
                    "VIEW" => ("VIEW", -942),
                    "MATERIALIZED_VIEW" => ("MATERIALIZED VIEW", -12003),
                    "PROCEDURE" => ("PROCEDURE", -4043),
                    "FUNCTION" => ("FUNCTION", -4043),
                    _ => ("PACKAGE", -4043),
                };
                dump.w(&drop_if_exists(&format!("DROP {word} {}", q(&c.name)), missing))?;
            }
            for t in tables.iter().rev() {
                dump.w(&drop_if_exists(&format!("DROP TABLE {} CASCADE CONSTRAINTS PURGE", q(&t.name)), -942))?;
            }
            for t in types.iter().rev() {
                dump.w(&drop_if_exists(&format!("DROP TYPE {} FORCE", q(&t.name)), -4043))?;
            }
            for s in &sequences {
                dump.w(&drop_if_exists(&format!("DROP SEQUENCE {}", q(s)), -2289))?;
            }
            for s in &synonyms {
                dump.w(&drop_if_exists(&format!("DROP SYNONYM {}", q(s)), -1434))?;
            }
        }
        for (kind, list) in [("SEQUENCE", &sequences), ("SYNONYM", &synonyms)] {
            for name in list {
                if let Some(text) = ddl(conn, dump, kind, owner, name).await? {
                    statement(dump, &text)?;
                }
            }
        }
        for t in &types {
            if let Some(text) = ddl(conn, dump, t.kind, owner, &t.name).await? {
                statement(dump, &text)?;
            }
        }
        for t in &tables {
            if let Some(text) = ddl(conn, dump, "TABLE", owner, &t.name).await? {
                // The rows bring their own identity values; `ALWAYS` comes back later.
                statement(dump, &text.replace("GENERATED ALWAYS AS IDENTITY", "GENERATED BY DEFAULT AS IDENTITY"))?;
            }
        }
    }

    // --------------------------------------------------------------- rows
    if opts.data {
        data(conn, dump, owner, &tables, &context).await?;
    }
    dump.stats.tables += tables.len();

    if opts.structure {
        dump.file(&format!("{owner}_after_data"), &context)?;
        for t in &tables {
            for c in &t.columns {
                let mode = match c.extra.as_str() {
                    "auto_increment identity always" => "ALWAYS",
                    "auto_increment identity by default" => "BY DEFAULT",
                    _ => continue,
                };
                // Carries on after the highest value restored.
                dump.w(&format!(
                    "ALTER TABLE {} MODIFY {} GENERATED {mode} AS IDENTITY (START WITH LIMIT VALUE);\n",
                    q(&t.name),
                    q(&c.name)
                ))?;
            }
        }
        // The definitions come without `NOT NULL`; identity columns have it
        // by themselves.
        let mut mandatory = BTreeSet::new();
        for t in &tables {
            let found = conn
                .rows(
                    "SELECT constraint_name, search_condition_vc, generated, validated FROM all_constraints WHERE owner = :1 \
                     AND table_name = :2 AND constraint_type = 'C' AND status = 'ENABLED' ORDER BY generated DESC, constraint_name",
                    vec![ora::text(owner), ora::text(&t.name)],
                )
                .await?;
            for r in found {
                let (name, condition) = (name_of(&r, 0), name_of(&r, 1));
                let Some(column) = ora::not_null_column(&condition) else { continue };
                let Some(c) = t.columns.iter().find(|c| c.name == column && !c.nullable) else { continue };
                if c.extra.contains("identity") || !mandatory.insert((t.name.clone(), column.to_string())) {
                    continue;
                }
                let name = if name_of(&r, 2) == "USER NAME" { name } else { String::new() };
                let sql = ora::set_not_null(&t.name, column, &name, name_of(&r, 3) == "VALIDATED");
                statement(dump, &sql)?;
            }
        }
        // Keys first, so that their indexes are not created twice.
        for t in &tables {
            let constraints = conn
                .rows(
                    "SELECT constraint_name, constraint_type, search_condition_vc FROM all_constraints WHERE owner = :1 \
                     AND table_name = :2 AND constraint_type IN ('P', 'U', 'C', 'R') AND constraint_name NOT LIKE 'BIN$%' \
                     ORDER BY CASE constraint_type WHEN 'P' THEN 0 WHEN 'U' THEN 1 ELSE 2 END, constraint_name",
                    vec![ora::text(owner), ora::text(&t.name)],
                )
                .await?;
            for r in constraints {
                let (name, kind, condition) = (name_of(&r, 0), name_of(&r, 1), name_of(&r, 2));
                // `NOT NULL` is written above; a disabled one, or a second
                // check of the same kind, is a constraint like any other.
                if kind == "C"
                    && ora::not_null_column(&condition).is_some_and(|column| {
                        let identity = t.columns.iter().any(|c| c.name == column && c.extra.contains("identity"));
                        identity || mandatory.remove(&(t.name.clone(), column.to_string()))
                    })
                {
                    continue;
                }
                let ddl_kind = if kind == "R" { "REF_CONSTRAINT" } else { "CONSTRAINT" };
                let Some(text) = ddl(conn, dump, ddl_kind, owner, &name).await? else { continue };
                if kind == "R" {
                    foreign_keys.push((owner.to_string(), text));
                } else {
                    statement(dump, &text)?;
                }
            }
        }
        for (i, c) in code.iter().enumerate() {
            let phase = if c.kind.contains("VIEW") { DumpPhase::Views } else { DumpPhase::Routines };
            dump.progress(phase, &c.name, i, code.len());
            if let Some(text) = ddl(conn, dump, c.kind, owner, &c.name).await? {
                statement(dump, &text)?;
                if c.kind.contains("VIEW") {
                    dump.stats.views += 1;
                } else {
                    dump.stats.routines += 1;
                }
            }
        }
        // Indexes after routines: a function-based index needs its function.
        for t in &tables {
            let indexes = conn
                .rows(
                    "SELECT i.index_name FROM all_indexes i WHERE i.table_owner = :1 AND i.table_name = :2 AND i.owner = :1 \
                     AND i.index_type NOT IN ('LOB', 'IOT - TOP') AND NOT EXISTS (SELECT 1 FROM all_constraints c \
                     WHERE c.owner = i.owner AND c.table_name = i.table_name AND c.index_name = i.index_name) ORDER BY 1",
                    vec![ora::text(owner), ora::text(&t.name)],
                )
                .await?;
            for r in indexes {
                if let Some(text) = ddl(conn, dump, "INDEX", owner, &name_of(&r, 0)).await? {
                    statement(dump, &text)?;
                }
            }
        }
        comments(conn, dump, owner, &tables, &code).await?;
        for b in &bodies {
            if let Some(text) = ddl(conn, dump, b.kind, owner, &b.name).await? {
                statement(dump, &text)?;
                dump.stats.routines += usize::from(b.kind == "TYPE_BODY");
            }
        }
        // Triggers last, so that they do not fire while the rows go in.
        for (i, name) in triggers.iter().enumerate() {
            dump.progress(DumpPhase::Triggers, name, i, triggers.len());
            if let Some(text) = ddl(conn, dump, "TRIGGER", owner, name).await? {
                statement(dump, &text)?;
                dump.stats.triggers += 1;
            }
        }
    }
    Ok(())
}

/// Each object after what it depends on.
async fn in_order(conn: &OraConn, owner: &str, code: Vec<Code>) -> Result<Vec<Code>> {
    let at: HashMap<&str, usize> = code.iter().enumerate().map(|(i, c)| (c.name.as_str(), i)).collect();
    let rows = conn
        .rows(
            "SELECT name, referenced_name FROM all_dependencies WHERE owner = :1 AND referenced_owner = :1 AND name <> referenced_name",
            vec![ora::text(owner)],
        )
        .await?;
    // Synonyms of the schema stand for their target.
    let synonyms: HashMap<String, String> = conn
        .rows("SELECT synonym_name, table_name FROM all_synonyms WHERE owner = :1 AND table_owner = :1", vec![ora::text(owner)])
        .await?
        .iter()
        .map(|r| (name_of(r, 0), name_of(r, 1)))
        .collect();
    let edges: BTreeSet<(usize, usize)> = rows
        .iter()
        .filter_map(|r| {
            let (name, on) = (name_of(r, 0), name_of(r, 1));
            let on = synonyms.get(&on).cloned().unwrap_or(on);
            Some((*at.get(name.as_str())?, *at.get(on.as_str())?))
        })
        .collect();
    let order = dependency_order(code.len(), &edges.into_iter().collect::<Vec<_>>());
    let mut slots: Vec<Option<Code>> = code.into_iter().map(Some).collect();
    Ok(order.into_iter().filter_map(|i| slots[i].take()).collect())
}

async fn comments(conn: &OraConn, dump: &mut Dump<'_, '_>, owner: &str, tables: &[Table], code: &[Code]) -> Result<()> {
    let mut targets: Vec<(&str, &str)> = tables.iter().map(|t| (t.name.as_str(), "TABLE")).collect();
    targets.extend(
        code.iter()
            .filter(|c| c.kind.contains("VIEW"))
            .map(|c| (c.name.as_str(), if c.kind == "VIEW" { "TABLE" } else { "MATERIALIZED VIEW" })),
    );
    for (name, word) in targets {
        let p = || vec![ora::text(owner), ora::text(name)];
        let table = conn.rows("SELECT comments FROM all_tab_comments WHERE owner = :1 AND table_name = :2", p()).await?;
        // A materialized view has a default comment of Oracle's own.
        if let Some(text) = table.first().and_then(|r| r[0].clone()).filter(|t| !t.starts_with("snapshot table for snapshot")) {
            dump.w(&format!("COMMENT ON {word} {} IS {};\n", q(name), lit(&text)))?;
        }
        let columns = conn
            .rows("SELECT column_name, comments FROM all_col_comments WHERE owner = :1 AND table_name = :2 AND comments IS NOT NULL", p())
            .await?;
        for r in columns {
            dump.w(&format!("COMMENT ON COLUMN {}.{} IS {};\n", q(name), q(&name_of(&r, 0)), lit(&name_of(&r, 1))))?;
        }
    }
    Ok(())
}

/// What the reading thread sends.
enum Item {
    Table(usize),
    Insert(String),
}

async fn data(conn: &OraConn, dump: &mut Dump<'_, '_>, owner: &str, tables: &[Table], context: &str) -> Result<()> {
    let tables: Vec<(usize, String, Vec<ColumnInfo>)> = tables
        .iter()
        .enumerate()
        .filter(|(_, t)| !t.temporary && !t.external && !t.copied().is_empty())
        .map(|(i, t)| (i, t.name.clone(), t.copied().into_iter().cloned().collect()))
        .collect();
    let total = tables.len();
    let snapshot = dump.opts.single_transaction;
    if snapshot {
        begin_snapshot(conn, owner, &tables).await?;
    }
    let (tx, mut rx) = mpsc::channel::<Item>(16);
    let (o, list) = (owner.to_string(), Arc::new(tables));
    let l = list.clone();
    let reader = conn.call(move |c| {
        for (at, (_, name, columns)) in l.iter().enumerate() {
            if tx.blocking_send(Item::Table(at)).is_err() {
                return Ok(());
            }
            let mut exprs: Vec<String> = columns.iter().map(ora::select_expr).collect();
            // The driver reads an empty LOB as NULL: ask which it is.
            let lobs: Vec<usize> =
                (0..columns.len()).filter(|i| matches!(columns[*i].data_type.as_str(), "CLOB" | "NCLOB" | "BLOB")).collect();
            exprs.extend(lobs.iter().map(|i| format!("NVL2(t.{}, 1, 0)", q(&columns[*i].name))));
            let sql = format!("SELECT {} FROM {} t", exprs.join(", "), Dialect::Oracle.qualified(&o, name));
            let names: Vec<String> = columns.iter().map(|c| q(&c.name)).collect();
            let head = format!("INSERT INTO {} ({}) VALUES", q(name), names.join(", "));
            let mut alive = true;
            ora::for_each_row(c, &sql, |row| {
                let (cells, present) = row.split_at(columns.len());
                let mut large = Lobs::default();
                let mut values: Vec<String> = cells.iter().zip(columns).map(|(v, c)| value(&mut large, c, v)).collect();
                for (i, there) in lobs.iter().zip(present) {
                    if cells[*i] == Cell::Null && there.display() == "1" {
                        values[*i] = if columns[*i].data_type == "BLOB" { "EMPTY_BLOB()" } else { "EMPTY_CLOB()" }.into();
                    }
                }
                alive = tx.blocking_send(Item::Insert(terminated(&large.wrap(format!("{head} ({})", values.join(", ")))))).is_ok();
                alive
            })?;
            if !alive {
                return Ok(());
            }
        }
        Ok(())
    });
    let writer = async {
        let mut current: Option<usize> = None;
        let mut rows = 0;
        while let Some(item) = rx.recv().await {
            match item {
                Item::Table(at) => {
                    if rows > 0 {
                        dump.w("COMMIT;\n\n")?;
                    }
                    rows = 0;
                    current = Some(at);
                    dump.check()?;
                    let name = &list[at].1;
                    dump.progress(DumpPhase::Tables, name, at, total);
                    dump.file(&format!("{owner}_data_{name}"), context)?;
                }
                Item::Insert(sql) => {
                    let Some(at) = current else { continue };
                    dump.w(&sql)?;
                    dump.w("\n")?;
                    rows += 1;
                    dump.row(&list[at].1, at, total)?;
                }
            }
        }
        if rows > 0 {
            dump.w("COMMIT;\n\n")?;
        }
        // Dropping the receiver stops the reader when the writing failed.
        drop(rx);
        Ok::<(), Error>(())
    };
    let (read, written) = tokio::join!(reader, writer);
    if snapshot {
        conn.run("COMMIT").await?;
    }
    written?;
    read
}

/// Start the read-only transaction. A table whose definition has only just
/// changed cannot be read in it (ORA-01466), so that is checked first.
async fn begin_snapshot(conn: &OraConn, owner: &str, tables: &[(usize, String, Vec<ColumnInfo>)]) -> Result<()> {
    let probes: Vec<String> =
        tables.iter().map(|(_, name, _)| format!("SELECT 1 FROM {} WHERE ROWNUM = 1", Dialect::Oracle.qualified(owner, name))).collect();
    for attempt in 0.. {
        conn.run("SET TRANSACTION READ ONLY").await?;
        let mut failed = None;
        for sql in &probes {
            if let Err(e) = conn.rows(sql.as_str(), Vec::new()).await {
                failed = Some(e);
                break;
            }
        }
        match failed {
            None => break,
            Some(e) if attempt < 4 && e.server_code() == Some(1466) => {
                conn.run("COMMIT").await?;
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            Some(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_names_are_removed_outside_strings() {
        let sql = "CREATE VIEW \"A\".\"V\" AS SELECT '\"A\".' x -- \"A\".\nFROM \"A\".\"T\", \"B\".\"A\" /* \"A\". */";
        assert_eq!(unqualify(sql, "A"), "CREATE VIEW \"V\" AS SELECT '\"A\".' x -- \"A\".\nFROM \"T\", \"B\".\"A\" /* \"A\". */");
    }
}
