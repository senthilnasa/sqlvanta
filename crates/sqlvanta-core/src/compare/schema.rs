//! Structural comparison of two MySQL / MariaDB databases.
//!
//! The diff is oriented *source → target*: the statements it produces
//! transform the **target** database so that it matches the **source**.

use std::collections::{BTreeMap, BTreeSet};

use mysql_async::prelude::*;
use serde::{Deserialize, Serialize};

use super::generic::{self, Plan};
use crate::backup::{collapse_whitespace, show_create_full, strip_auto_increment_option, strip_db_qualifier, strip_definer};
use crate::db::ddl::{alter_table_sql, TableDesign};
use crate::db::meta::{self, ObjectKind};
use crate::db::{CancelToken, Session};
use crate::sql::splitter::before_delimiter;
use crate::sql::{comment_text, qualified, quote_ident, quote_literal};
use crate::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DiffStatus {
    OnlyInSource,
    OnlyInTarget,
    Different,
    Same,
}

/// What a [`DiffItem`] is. Types, synonyms, sequences, schemas and materialized
/// views exist only on PostgreSQL and SQL Server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DiffKind {
    Schema,
    Type,
    Synonym,
    Sequence,
    Table,
    View,
    MaterializedView,
    Function,
    Procedure,
    /// Oracle package: specification and body.
    Package,
    Trigger,
    Event,
}

impl DiffKind {
    pub fn keyword(self) -> &'static str {
        match self {
            DiffKind::Schema => "SCHEMA",
            DiffKind::Type => "TYPE",
            DiffKind::Synonym => "SYNONYM",
            DiffKind::Sequence => "SEQUENCE",
            DiffKind::Table => "TABLE",
            DiffKind::View => "VIEW",
            DiffKind::MaterializedView => "MATERIALIZED VIEW",
            DiffKind::Function => "FUNCTION",
            DiffKind::Procedure => "PROCEDURE",
            DiffKind::Package => "PACKAGE",
            DiffKind::Trigger => "TRIGGER",
            DiffKind::Event => "EVENT",
        }
    }

    pub fn plural(self) -> &'static str {
        match self {
            DiffKind::Schema => "Schemas",
            DiffKind::Type => "Types",
            DiffKind::Synonym => "Synonyms",
            DiffKind::Sequence => "Sequences",
            DiffKind::Table => "Tables",
            DiffKind::View => "Views",
            DiffKind::MaterializedView => "Materialized Views",
            DiffKind::Function => "Functions",
            DiffKind::Procedure => "Stored Procedures",
            DiffKind::Package => "Packages",
            DiffKind::Trigger => "Triggers",
            DiffKind::Event => "Events",
        }
    }
}

impl From<ObjectKind> for DiffKind {
    fn from(k: ObjectKind) -> Self {
        match k {
            ObjectKind::Table => DiffKind::Table,
            ObjectKind::View => DiffKind::View,
            ObjectKind::Procedure => DiffKind::Procedure,
            ObjectKind::Function => DiffKind::Function,
            ObjectKind::Trigger => DiffKind::Trigger,
            ObjectKind::Event => DiffKind::Event,
            // Oracle kinds; schema comparison is not offered there.
            ObjectKind::MaterializedView => DiffKind::View,
            ObjectKind::Package => DiffKind::Procedure,
            ObjectKind::Sequence | ObjectKind::Synonym => DiffKind::Table,
        }
    }
}

/// One object of the comparison.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffItem {
    pub kind: DiffKind,
    pub name: String,
    pub status: DiffStatus,
    /// Statements to run on the target when drops are not wanted. They never
    /// remove anything that exists only in the target. Each is a single
    /// executable statement without a delimiter.
    pub statements: Vec<String>,
    /// Statements to run when drops are wanted: makes the target equal to the
    /// source, removing what the source does not have.
    pub with_drops: Vec<String>,
    /// The item only removes an object from the target; skipped unless
    /// drops are requested.
    pub destructive: bool,
    /// Human readable one-line description of the difference.
    pub summary: String,
    /// `CREATE` statement on each side, where the object exists.
    pub source_sql: Option<String>,
    pub target_sql: Option<String>,
    /// Columns, indexes, keys, checks and options of a table.
    pub children: Vec<ChildDiff>,
}

/// One part of a table (column, index...) on both sides.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChildDiff {
    /// "Column", "Index", "Foreign key", "Check" or "Option".
    pub kind: String,
    pub name: String,
    pub status: DiffStatus,
    pub source: Option<String>,
    pub target: Option<String>,
}

impl DiffItem {
    /// The statements that apply with drops on or off.
    pub fn sql(&self, include_drops: bool) -> &[String] {
        if include_drops {
            &self.with_drops
        } else {
            &self.statements
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SchemaCompareOptions {
    pub tables: bool,
    pub views: bool,
    pub routines: bool,
    pub triggers: bool,
    pub events: bool,
    pub ignore_definer: bool,
    /// Character sets and collations of tables and columns.
    pub ignore_charset: bool,
    pub ignore_comments: bool,
    pub ignore_auto_increment: bool,
    pub ignore_row_format: bool,
}

impl Default for SchemaCompareOptions {
    fn default() -> Self {
        Self {
            tables: true,
            views: true,
            routines: true,
            triggers: true,
            events: true,
            ignore_definer: true,
            ignore_charset: false,
            ignore_comments: false,
            ignore_auto_increment: true,
            ignore_row_format: true,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchemaDiff {
    pub source_db: String,
    pub target_db: String,
    /// In execution order: object drops, tables, views, routines, triggers,
    /// events, then table drops.
    pub items: Vec<DiffItem>,
    /// Objects that could not be read (no privilege...) and were skipped.
    pub warnings: Vec<String>,
    /// Ordered statements (PostgreSQL, SQL Server, SQLite). `None` for MySQL,
    /// whose items run one after the other.
    #[serde(skip)]
    pub plan: Option<Plan>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffCounts {
    pub only_in_source: usize,
    pub only_in_target: usize,
    pub different: usize,
    pub same: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplyFailure {
    pub item: usize,
    pub sql: String,
    pub error: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplyReport {
    pub items_applied: usize,
    pub statements_executed: usize,
    pub failures: Vec<ApplyFailure>,
    pub cancelled: bool,
    /// A failure undid the whole transaction.
    #[serde(default)]
    pub rolled_back: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyncOptions {
    /// Also remove objects, columns, indexes, keys and checks that exist only
    /// in the target.
    pub include_drops: bool,
    /// Stop at the first failing statement.
    pub stop_on_error: bool,
    /// Run `SET FOREIGN_KEY_CHECKS = 0` on the target first.
    pub disable_fk_checks: bool,
}

impl Default for SyncOptions {
    fn default() -> Self {
        Self { include_drops: false, stop_on_error: true, disable_fk_checks: true }
    }
}

impl SchemaDiff {
    pub fn counts(&self) -> DiffCounts {
        let mut c = DiffCounts::default();
        for i in &self.items {
            match i.status {
                DiffStatus::OnlyInSource => c.only_in_source += 1,
                DiffStatus::OnlyInTarget => c.only_in_target += 1,
                DiffStatus::Different => c.different += 1,
                DiffStatus::Same => c.same += 1,
            }
        }
        c
    }

    /// True when nothing differs.
    pub fn is_identical(&self) -> bool {
        self.items.iter().all(|i| i.status == DiffStatus::Same)
    }

    pub(crate) fn chosen(&self, selected: Option<&[usize]>, include_drops: bool) -> Vec<(usize, &DiffItem)> {
        self.items
            .iter()
            .enumerate()
            .filter(|(i, it)| {
                it.status != DiffStatus::Same
                    && !it.sql(include_drops).is_empty()
                    && selected.map(|s| s.contains(i)).unwrap_or(true)
                    && (include_drops || !it.destructive)
            })
            .collect()
    }

    /// Why applying item `item` can lose data (empty when it cannot).
    pub fn data_loss(&self, item: usize, include_drops: bool) -> Vec<String> {
        if let Some(p) = &self.plan {
            return p.losses(item, include_drops).into_iter().map(str::to_string).collect();
        }
        let Some(it) = self.items.get(item) else { return Vec::new() };
        it.sql(include_drops).iter().filter(|s| s.starts_with("DROP TABLE") || s.contains("DROP COLUMN")).map(|s| s.to_string()).collect()
    }

    /// SQL script that makes the target match the source.
    pub fn sync_script(&self, include_drops: bool) -> String {
        self.sync_script_for(None, include_drops)
    }

    /// Like [`sync_script`](Self::sync_script) but only for the items at the
    /// given indices of `items`.
    pub fn sync_script_for(&self, selected: Option<&[usize]>, include_drops: bool) -> String {
        let chosen = self.chosen(selected, include_drops);
        if let Some(p) = &self.plan {
            let items: Vec<usize> = chosen.iter().map(|(i, _)| *i).collect();
            return generic::script(self, p, &items, include_drops);
        }
        let mut s = format!(
            "-- SQLvanta schema synchronisation\n-- Source: {}\n-- Target: {}\n\n",
            comment_text(&self.source_db),
            comment_text(&self.target_db)
        );
        if chosen.is_empty() {
            s.push_str("-- Nothing to do: the schemas are identical.\n");
            return s;
        }
        s.push_str(&crate::engine::Dialect::MySql.script_setup());
        s.push_str(&format!("USE {};\nSET FOREIGN_KEY_CHECKS = 0;\n\n", quote_ident(&self.target_db)));
        for (_, it) in chosen {
            let line = format!("{} {}: {}", it.kind.keyword(), quote_ident(&it.name), it.summary);
            s.push_str(&format!("-- {}\n", comment_text(&line)));
            let program = matches!(it.kind, DiffKind::Procedure | DiffKind::Function | DiffKind::Trigger | DiffKind::Event);
            if program {
                s.push_str("DELIMITER ;;\n");
                for st in it.sql(include_drops) {
                    s.push_str(st);
                    s.push(before_delimiter(st));
                    s.push_str(";;\n");
                }
                s.push_str("DELIMITER ;\n");
            } else {
                for st in it.sql(include_drops) {
                    s.push_str(st);
                    s.push_str(";\n");
                }
            }
            s.push('\n');
        }
        s.push_str("SET FOREIGN_KEY_CHECKS = 1;\n");
        s
    }

    /// Run the chosen items on the target. `selected` are indices into
    /// `items` (`None` = everything that differs).
    pub async fn apply(
        &self,
        target: &Session,
        selected: Option<&[usize]>,
        opts: SyncOptions,
        cancel: &CancelToken,
    ) -> Result<ApplyReport> {
        let chosen = self.chosen(selected, opts.include_drops);
        let mut report = ApplyReport::default();
        let mut conn = target.dedicated().await?;
        conn.query_drop(crate::sql::BACKSLASH_ESCAPES_ON).await?;
        conn.query_drop(format!("USE {}", quote_ident(&self.target_db))).await?;
        if opts.disable_fk_checks {
            conn.query_drop("SET FOREIGN_KEY_CHECKS = 0").await?;
        }
        'items: for (idx, item) in chosen {
            if cancel.is_cancelled() {
                report.cancelled = true;
                break;
            }
            let mut failed = false;
            for st in item.sql(opts.include_drops) {
                match conn.query_drop(st).await {
                    Ok(()) => report.statements_executed += 1,
                    Err(e) => {
                        let err = Error::from(e);
                        if err.is_connection_lost() {
                            return Err(err);
                        }
                        report.failures.push(ApplyFailure { item: idx, sql: st.clone(), error: err.to_string() });
                        failed = true;
                        // The item may have changed the mode for its own text.
                        let _ = conn.query_drop("SET SQL_MODE = COALESCE(@sqlvanta_sql_mode, @@sql_mode)").await;
                        if opts.stop_on_error {
                            break 'items;
                        }
                        break;
                    }
                }
            }
            if !failed {
                report.items_applied += 1;
            }
        }
        let _ = conn.query_drop("SET FOREIGN_KEY_CHECKS = 1").await;
        let _ = conn.disconnect().await;
        Ok(report)
    }
}

/// Everything needed from one side.
struct Side {
    designs: BTreeMap<String, TableDesign>,
    views: BTreeMap<String, String>,
    procedures: BTreeMap<String, String>,
    functions: BTreeMap<String, String>,
    triggers: BTreeMap<String, String>,
    events: BTreeMap<String, String>,
    /// Table name -> (row format, next auto increment value).
    extras: BTreeMap<String, (String, u64)>,
    /// (kind, name) -> the `sql_mode` a routine, trigger or event was made
    /// with, when it changes how its text is read.
    modes: BTreeMap<(&'static str, String), String>,
    warnings: Vec<String>,
}

/// Comparable form of a view or routine text.
fn normalize(text: &str, db: &str, opts: &SchemaCompareOptions) -> String {
    let mut t = strip_db_qualifier(text, db);
    if opts.ignore_definer {
        t = strip_definer(&t);
    }
    if opts.ignore_comments {
        t = strip_comment_clauses(&t);
    }
    collapse_whitespace(&t)
}

/// Remove `COMMENT '...'` clauses that are outside of other strings.
fn strip_comment_clauses(text: &str) -> String {
    let b = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    // End of the quoted string that starts at `i`.
    let skip = |i: usize| {
        let q = b[i];
        let mut j = i + 1;
        while j < b.len() {
            if b[j] == b'\\' && q != b'`' {
                j += 2;
                continue;
            }
            if b[j] == q {
                if b.get(j + 1) == Some(&q) {
                    j += 2;
                    continue;
                }
                return j + 1;
            }
            j += 1;
        }
        b.len()
    };
    let mut i = 0;
    while i < b.len() {
        if matches!(b[i], b'\'' | b'"' | b'`') {
            let end = skip(i).min(b.len());
            out.extend_from_slice(&b[i..end]);
            i = end;
        } else if b.len() >= i + 8 && b[i..i + 8].eq_ignore_ascii_case(b"COMMENT ") {
            let mut j = i + 8;
            while j < b.len() && (b[j] == b' ' || b[j] == b'=') {
                j += 1;
            }
            if j < b.len() && b[j] == b'\'' {
                i = skip(j).min(b.len());
            } else {
                out.push(b[i]);
                i += 1;
            }
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

async fn load_side(session: &Session, db: &str, opts: &SchemaCompareOptions) -> Result<Side> {
    let mut conn = session.conn().await?;
    let flavor = session.info.flavor;
    let objects = meta::list_objects(&mut conn, db).await?;
    let mut side = Side {
        designs: BTreeMap::new(),
        views: BTreeMap::new(),
        procedures: BTreeMap::new(),
        functions: BTreeMap::new(),
        triggers: BTreeMap::new(),
        events: BTreeMap::new(),
        extras: BTreeMap::new(),
        modes: BTreeMap::new(),
        warnings: Vec::new(),
    };
    if opts.tables {
        let rows: Vec<(String, Option<String>, Option<u64>)> =
            conn.exec("SELECT TABLE_NAME, ROW_FORMAT, AUTO_INCREMENT FROM information_schema.TABLES WHERE TABLE_SCHEMA = ?", (db,)).await?;
        side.extras = rows.into_iter().map(|(n, f, a)| (n, (f.unwrap_or_default(), a.unwrap_or(0)))).collect();
        let cols = meta::all_columns(&mut conn, db).await?;
        let idx = meta::all_indexes(&mut conn, db).await?;
        let fks = meta::all_foreign_keys(&mut conn, db).await?;
        for t in &objects.tables {
            let tcols = cols.get(&t.name).cloned().unwrap_or_default();
            let tidx = idx.get(&t.name).cloned().unwrap_or_default();
            let tfks: Vec<_> = fks.iter().filter(|f| f.table == t.name).cloned().collect();
            let checks = meta::check_constraints(&mut conn, db, &t.name).await?;
            side.designs.insert(t.name.clone(), TableDesign::from_meta(flavor, db, t, &tcols, &tidx, &tfks, &checks));
        }
    }
    let fetch = |kind: ObjectKind, names: Vec<String>| -> Vec<(ObjectKind, String)> { names.into_iter().map(|n| (kind, n)).collect() };
    let mut wanted: Vec<(ObjectKind, String)> = Vec::new();
    if opts.tables {
        wanted.extend(fetch(ObjectKind::Table, objects.tables.iter().map(|t| t.name.clone()).collect()));
    }
    if opts.views {
        wanted.extend(fetch(ObjectKind::View, objects.views.clone()));
    }
    if opts.routines {
        wanted.extend(fetch(ObjectKind::Procedure, objects.procedures.iter().map(|r| r.name.clone()).collect()));
        wanted.extend(fetch(ObjectKind::Function, objects.functions.iter().map(|r| r.name.clone()).collect()));
    }
    if opts.triggers {
        wanted.extend(fetch(ObjectKind::Trigger, objects.triggers.iter().map(|r| r.name.clone()).collect()));
    }
    if opts.events {
        wanted.extend(fetch(ObjectKind::Event, objects.events.iter().map(|r| r.name.clone()).collect()));
    }
    for (kind, name) in wanted {
        // Table CREATE text is only needed for tables missing on the other
        // side, but it is cheap enough to read lazily later; here only the
        // programmable objects are read eagerly.
        if kind == ObjectKind::Table {
            continue;
        }
        match show_create_full(&mut conn, kind, db, &name).await {
            Ok((text, mode)) => {
                // Read in the default mode, such a body would end elsewhere.
                if let Some(mode) = mode.filter(|m| m.contains("NO_BACKSLASH_ESCAPES") || m.contains("ANSI_QUOTES")) {
                    side.modes.insert((kind.keyword(), name.clone()), mode);
                }
                let map = match kind {
                    ObjectKind::View => &mut side.views,
                    ObjectKind::Procedure => &mut side.procedures,
                    ObjectKind::Function => &mut side.functions,
                    ObjectKind::Trigger => &mut side.triggers,
                    _ => &mut side.events,
                };
                map.insert(name, text);
            }
            Err(e) => side.warnings.push(format!("{} {db}.{name} skipped: {e}", kind.keyword())),
        }
    }
    drop(conn);
    Ok(side)
}

/// Give items of `new` that exist in `old` (by name) their original name so
/// that [`alter_table_sql`] treats them as the same object.
fn align(mut new: TableDesign, old: &TableDesign) -> TableDesign {
    new.original_name = Some(old.name.clone());
    for c in &mut new.columns {
        c.original_name = old.columns.iter().any(|o| o.name == c.name).then(|| c.name.clone());
    }
    for i in &mut new.indexes {
        i.original_name = old.indexes.iter().any(|o| o.name == i.name).then(|| i.name.clone());
    }
    for f in &mut new.foreign_keys {
        f.original_name = old.foreign_keys.iter().any(|o| o.name == f.name).then(|| f.name.clone());
    }
    for c in &mut new.checks {
        c.original_name = old.checks.iter().any(|o| o.name == c.name).then(|| c.name.clone());
    }
    new
}

fn replace_view_stmt(text: &str) -> String {
    // "CREATE ALGORITHM=... VIEW" -> "CREATE OR REPLACE ALGORITHM=... VIEW"
    match text.strip_prefix("CREATE ") {
        Some(rest) if !rest.starts_with("OR REPLACE") => format!("CREATE OR REPLACE {rest}"),
        _ => text.to_string(),
    }
}

fn clean(text: &str, db: &str, opts: &SchemaCompareOptions) -> String {
    let t = strip_db_qualifier(text, db);
    if opts.ignore_definer {
        strip_definer(&t).trim().to_string()
    } else {
        t.trim().to_string()
    }
}

/// `new` (the aligned source design) plus everything only `old` (the target)
/// has, so that altering `old` into it removes nothing.
fn keep_extras(old: &TableDesign, mut new: TableDesign) -> TableDesign {
    for (i, c) in old.columns.iter().enumerate() {
        if !new.columns.iter().any(|n| n.name.eq_ignore_ascii_case(&c.name)) {
            // After the column it follows in the target, so nothing moves.
            let at = i
                .checked_sub(1)
                .and_then(|p| new.columns.iter().position(|n| n.name.eq_ignore_ascii_case(&old.columns[p].name)))
                .map_or(0, |p| p + 1);
            let mut c = c.clone();
            c.original_name = Some(c.name.clone());
            new.columns.insert(at, c);
        }
    }
    for x in &old.indexes {
        if !new.indexes.iter().any(|n| n.name.eq_ignore_ascii_case(&x.name)) {
            new.indexes.push(x.clone());
        }
    }
    for x in &old.foreign_keys {
        if !new.foreign_keys.iter().any(|n| n.name.eq_ignore_ascii_case(&x.name)) {
            new.foreign_keys.push(x.clone());
        }
    }
    for x in &old.checks {
        if !new.checks.iter().any(|n| n.name.eq_ignore_ascii_case(&x.name)) {
            new.checks.push(x.clone());
        }
    }
    new
}

/// Make the source design `s` adopt the target's values for ignored parts.
fn apply_ignores(mut s: TableDesign, t: &TableDesign, opts: &SchemaCompareOptions) -> TableDesign {
    if opts.ignore_comments {
        s.comment = t.comment.clone();
        for c in &mut s.columns {
            if let Some(o) = t.columns.iter().find(|o| o.name == c.name) {
                c.comment = o.comment.clone();
            }
        }
        for c in &mut s.indexes {
            if let Some(o) = t.indexes.iter().find(|o| o.name == c.name) {
                c.comment = o.comment.clone();
            }
        }
    }
    if opts.ignore_charset {
        s.collation = t.collation.clone();
        for c in &mut s.columns {
            c.collation = t.columns.iter().find(|o| o.name == c.name).map(|o| o.collation.clone()).unwrap_or_default();
        }
    }
    s
}

/// Pair the parts of two tables by name.
fn pair<T>(out: &mut Vec<ChildDiff>, kind: &str, source: &[T], target: &[T], name: impl Fn(&T) -> String, text: impl Fn(&T) -> String) {
    let child = |name: String, status, source, target| ChildDiff { kind: kind.into(), name, status, source, target };
    for s in source {
        let (n, a) = (name(s), text(s));
        match target.iter().find(|t| name(t).eq_ignore_ascii_case(&n)) {
            Some(t) => {
                let b = text(t);
                let status = if a == b { DiffStatus::Same } else { DiffStatus::Different };
                out.push(child(n, status, Some(a), Some(b)));
            }
            None => out.push(child(n, DiffStatus::OnlyInSource, Some(a), None)),
        }
    }
    for t in target {
        let n = name(t);
        if !source.iter().any(|s| name(s).eq_ignore_ascii_case(&n)) {
            out.push(child(n, DiffStatus::OnlyInTarget, None, Some(text(t))));
        }
    }
}

fn table_children(s: &TableDesign, t: &TableDesign) -> Vec<ChildDiff> {
    let mut out = Vec::new();
    pair(&mut out, "Column", &s.columns, &t.columns, |c| c.name.clone(), |c| c.definition("").unwrap_or_else(|_| c.data_type.clone()));
    pair(&mut out, "Index", &s.indexes, &t.indexes, |c| c.name.clone(), |c| c.clause().unwrap_or_default());
    pair(&mut out, "Foreign key", &s.foreign_keys, &t.foreign_keys, |c| c.name.clone(), |c| c.clause().unwrap_or_default());
    pair(&mut out, "Check", &s.checks, &t.checks, |c| c.name.clone(), |c| c.clause.trim().to_string());
    let options = |d: &TableDesign| [("Engine", d.engine.clone()), ("Collation", d.collation.clone()), ("Comment", d.comment.clone())];
    for ((n, a), (_, b)) in options(s).into_iter().zip(options(t)) {
        if a != b {
            out.push(ChildDiff { kind: "Option".into(), name: n.into(), status: DiffStatus::Different, source: Some(a), target: Some(b) });
        }
    }
    out
}

/// Compare database `src_db` on `src` with `dst_db` on `dst`.
pub async fn compare_schemas(src: &Session, src_db: &str, dst: &Session, dst_db: &str, opts: &SchemaCompareOptions) -> Result<SchemaDiff> {
    let (a, b) = tokio::try_join!(load_side(src, src_db, opts), load_side(dst, dst_db, opts))?;
    let mut diff = SchemaDiff {
        source_db: src_db.to_string(),
        target_db: dst_db.to_string(),
        items: Vec::new(),
        warnings: a.warnings.iter().chain(b.warnings.iter()).cloned().collect(),
        plan: None,
    };

    let mut drops_first: Vec<DiffItem> = Vec::new();
    let mut table_items: Vec<DiffItem> = Vec::new();
    let mut view_items: Vec<DiffItem> = Vec::new();
    let mut program_items: Vec<DiffItem> = Vec::new();
    let mut table_drops: Vec<DiffItem> = Vec::new();

    // ---- tables
    if opts.tables {
        let mut sconn = src.conn().await?;
        let mut dconn = dst.conn().await?;
        let names: BTreeSet<&String> = a.designs.keys().chain(b.designs.keys()).collect();
        for name in names {
            let ssql = match a.designs.contains_key(name) {
                true => {
                    let (text, _) = show_create_full(&mut sconn, ObjectKind::Table, src_db, name).await?;
                    Some(strip_db_qualifier(&text, src_db))
                }
                false => None,
            };
            let tsql = match b.designs.contains_key(name) {
                true => show_create_full(&mut dconn, ObjectKind::Table, dst_db, name)
                    .await
                    .ok()
                    .map(|(text, _)| strip_db_qualifier(&text, dst_db)),
                false => None,
            };
            let mut item = same(ObjectKind::Table, name);
            (item.source_sql, item.target_sql) = (ssql.clone(), tsql);
            match (a.designs.get(name), b.designs.get(name)) {
                (Some(d), None) => {
                    let mut text = ssql.unwrap_or_default();
                    if opts.ignore_auto_increment {
                        text = strip_auto_increment_option(&text);
                    }
                    item.status = DiffStatus::OnlyInSource;
                    item.children = table_children(d, &TableDesign::default());
                    item.children.retain(|c| c.kind != "Option");
                    item.statements = vec![text.clone()];
                    item.with_drops = vec![text];
                    item.summary = "missing in target: create table".into();
                    table_items.push(item);
                }
                (None, Some(d)) => {
                    item.status = DiffStatus::OnlyInTarget;
                    item.children = table_children(&TableDesign::default(), d);
                    item.children.retain(|c| c.kind != "Option");
                    item.with_drops = vec![format!("DROP TABLE {}", qualified(dst_db, name))];
                    item.destructive = true;
                    item.summary = "only in target: drop table".into();
                    table_drops.push(item);
                }
                (Some(s), Some(t)) => {
                    let s = apply_ignores(s.clone(), t, opts);
                    let new = align(s.clone(), t);
                    let safe = alter_table_sql(dst_db, t, &keep_extras(t, new.clone()));
                    let mut full = alter_table_sql(dst_db, t, &new);
                    let mut safe = safe;
                    // Options that are not part of the design.
                    let none = (String::new(), 0);
                    let (sf, sa) = a.extras.get(name).unwrap_or(&none);
                    let (tf, ta) = b.extras.get(name).unwrap_or(&none);
                    let mut extra = Vec::new();
                    item.children = table_children(&s, t);
                    let mut option = |label: &str, a: String, b: String, clause: String| {
                        extra.push(format!("ALTER TABLE {} {clause}", qualified(dst_db, name)));
                        item.children.push(ChildDiff {
                            kind: "Option".into(),
                            name: label.into(),
                            status: DiffStatus::Different,
                            source: Some(a),
                            target: Some(b),
                        });
                    };
                    if !opts.ignore_row_format && sf != tf && !sf.is_empty() && sf.chars().all(|c| c.is_ascii_alphabetic()) {
                        option("Row format", sf.clone(), tf.clone(), format!("ROW_FORMAT={sf}"));
                    }
                    if !opts.ignore_auto_increment && sa > ta {
                        option("Auto increment", sa.to_string(), ta.to_string(), format!("AUTO_INCREMENT={sa}"));
                    }
                    for r in [&mut safe, &mut full].into_iter().flatten() {
                        r.extend(extra.iter().cloned());
                    }
                    match (safe, full) {
                        (Ok(safe), Ok(full)) if full.is_empty() && safe.is_empty() => {}
                        (Ok(safe), Ok(full)) => {
                            item.status = DiffStatus::Different;
                            item.summary = describe_alter(&s, t);
                            item.statements = safe;
                            item.with_drops = full;
                        }
                        (Err(e), _) | (_, Err(e)) => {
                            item.status = DiffStatus::Different;
                            item.summary = format!("differs, but no script could be generated: {e}");
                        }
                    }
                    table_items.push(item);
                }
                (None, None) => {}
            }
        }
    }

    // ---- views / routines / triggers / events
    type Group<'a> = (ObjectKind, &'a BTreeMap<String, String>, &'a BTreeMap<String, String>, bool);
    let groups: [Group; 5] = [
        (ObjectKind::View, &a.views, &b.views, opts.views),
        (ObjectKind::Function, &a.functions, &b.functions, opts.routines),
        (ObjectKind::Procedure, &a.procedures, &b.procedures, opts.routines),
        (ObjectKind::Trigger, &a.triggers, &b.triggers, opts.triggers),
        (ObjectKind::Event, &a.events, &b.events, opts.events),
    ];
    for (kind, sm, tm, enabled) in groups {
        if !enabled {
            continue;
        }
        let names: BTreeSet<&String> = sm.keys().chain(tm.keys()).collect();
        let mut created: Vec<DiffItem> = Vec::new();
        for name in names {
            let drop_stmt = format!("DROP {} IF EXISTS {}", kind.keyword(), qualified(dst_db, name));
            let mut item = same(kind, name);
            item.source_sql = sm.get(name).map(|s| clean(s, src_db, opts));
            item.target_sql = tm.get(name).map(|t| clean(t, dst_db, opts));
            match (sm.get(name), tm.get(name)) {
                (Some(_), None) => {
                    item.status = DiffStatus::OnlyInSource;
                    item.statements = item.source_sql.iter().cloned().collect();
                    item.with_drops = item.statements.clone();
                    item.summary = format!("missing in target: create {}", kind.keyword().to_lowercase());
                }
                (None, Some(_)) => {
                    item.status = DiffStatus::OnlyInTarget;
                    item.with_drops = vec![drop_stmt];
                    item.destructive = true;
                    item.summary = format!("only in target: drop {}", kind.keyword().to_lowercase());
                    drops_first.push(item);
                    continue;
                }
                (Some(s), Some(t)) => {
                    if normalize(s, src_db, opts) != normalize(t, dst_db, opts) {
                        let create = clean(s, src_db, opts);
                        item.status = DiffStatus::Different;
                        // Re-creating under the same name replaces, it does not remove.
                        item.statements = if kind == ObjectKind::View { vec![replace_view_stmt(&create)] } else { vec![drop_stmt, create] };
                        item.with_drops = item.statements.clone();
                        item.summary = "definition differs".into();
                    }
                }
                (None, None) => continue,
            }
            if let Some(mode) = a.modes.get(&(kind.keyword(), name.clone())) {
                under_mode(mode, &mut item.statements);
                under_mode(mode, &mut item.with_drops);
            }
            created.push(item);
        }
        if kind == ObjectKind::View {
            view_items.extend(order_view_items(created));
        } else {
            program_items.extend(created);
        }
    }

    diff.items.extend(drops_first);
    diff.items.extend(table_items);
    // Routines before views: a view may call a function.
    let (views, programs): (Vec<_>, Vec<_>) = (view_items, program_items);
    let (routines, rest): (Vec<_>, Vec<_>) = programs.into_iter().partition(|i| matches!(i.kind, DiffKind::Function | DiffKind::Procedure));
    diff.items.extend(routines);
    diff.items.extend(views);
    diff.items.extend(rest);
    diff.items.extend(table_drops);
    Ok(diff)
}

/// Run `statements` under `mode`, then go back to the mode before.
fn under_mode(mode: &str, statements: &mut Vec<String>) {
    if statements.is_empty() {
        return;
    }
    let set = ["SET @sqlvanta_sql_mode = @@sql_mode".to_string(), format!("SET SQL_MODE = {}", quote_literal(mode))];
    statements.splice(0..0, set);
    statements.push("SET SQL_MODE = @sqlvanta_sql_mode".into());
}

fn same(kind: ObjectKind, name: &str) -> DiffItem {
    DiffItem {
        kind: kind.into(),
        name: name.to_string(),
        status: DiffStatus::Same,
        statements: Vec::new(),
        with_drops: Vec::new(),
        destructive: false,
        summary: "identical".into(),
        source_sql: None,
        target_sql: None,
        children: Vec::new(),
    }
}

/// Views that create/replace in dependency order (a view after the views it
/// selects from).
fn order_view_items(items: Vec<DiffItem>) -> Vec<DiffItem> {
    let mut remaining = items;
    let mut out = Vec::new();
    while !remaining.is_empty() {
        let names: Vec<String> = remaining.iter().map(|i| quote_ident(&i.name)).collect();
        let pick = remaining.iter().enumerate().position(|(i, it)| {
            let text = it.with_drops.last().cloned().unwrap_or_default();
            let upper = text.to_ascii_uppercase();
            let body = upper.find(" AS ").map(|p| &text[p..]).unwrap_or(&text);
            names.iter().enumerate().all(|(j, n)| j == i || !body.contains(n.as_str()))
        });
        out.push(remaining.remove(pick.unwrap_or(0)));
    }
    out
}

fn describe_alter(new: &TableDesign, old: &TableDesign) -> String {
    let mut parts = Vec::new();
    let added = new.columns.iter().filter(|c| !old.columns.iter().any(|o| o.name == c.name)).count();
    let removed = old.columns.iter().filter(|c| !new.columns.iter().any(|o| o.name == c.name)).count();
    if added > 0 {
        parts.push(format!("{added} column(s) added"));
    }
    if removed > 0 {
        parts.push(format!("{removed} column(s) removed"));
    }
    let changed = new.columns.iter().filter(|c| old.columns.iter().any(|o| o.name == c.name)).count();
    if changed > 0 && added == 0 && removed == 0 && new.columns != old.columns {
        parts.push("column definitions changed".into());
    }
    if new.indexes.len() != old.indexes.len() || new.indexes != old.indexes {
        parts.push("indexes differ".into());
    }
    if new.foreign_keys != old.foreign_keys {
        parts.push("foreign keys differ".into());
    }
    if new.checks.len() != old.checks.len() {
        parts.push("checks differ".into());
    }
    if new.engine != old.engine || new.collation != old.collation || new.comment != old.comment {
        parts.push("table options differ".into());
    }
    if parts.is_empty() {
        "structure differs".into()
    } else {
        parts.join(", ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(kind: ObjectKind, name: &str, status: DiffStatus, stmts: &[&str], destructive: bool) -> DiffItem {
        let all: Vec<String> = stmts.iter().map(|s| s.to_string()).collect();
        DiffItem {
            status,
            statements: if destructive { Vec::new() } else { all.clone() },
            with_drops: all,
            destructive,
            summary: "x".into(),
            ..same(kind, name)
        }
    }

    #[test]
    fn sync_script_respects_drops_and_wraps_programs() {
        let d = SchemaDiff {
            source_db: "a".into(),
            target_db: "b".into(),
            items: vec![
                item(ObjectKind::Table, "t1", DiffStatus::OnlyInSource, &["CREATE TABLE `t1` (id int)"], false),
                item(ObjectKind::Table, "t2", DiffStatus::OnlyInTarget, &["DROP TABLE `b`.`t2`"], true),
                item(
                    ObjectKind::Procedure,
                    "p",
                    DiffStatus::Different,
                    &["DROP PROCEDURE IF EXISTS `p`", "CREATE PROCEDURE `p`() BEGIN SELECT 1; END"],
                    false,
                ),
                item(ObjectKind::Table, "t3", DiffStatus::Same, &[], false),
            ],
            warnings: vec![],
            plan: None,
        };
        let s = d.sync_script(false);
        assert!(s.contains("USE `b`;"));
        assert!(s.contains("CREATE TABLE `t1`"));
        assert!(!s.contains("DROP TABLE"));
        assert!(s.contains("DELIMITER ;;\nDROP PROCEDURE IF EXISTS `p` ;;\nCREATE PROCEDURE"));
        assert!(d.sync_script(true).contains("DROP TABLE `b`.`t2`;"));
        let only = d.sync_script_for(Some(&[0]), true);
        assert!(only.contains("t1") && !only.contains("PROCEDURE"));
        let c = d.counts();
        assert_eq!((c.only_in_source, c.only_in_target, c.different, c.same), (1, 1, 1, 1));
        assert!(!d.is_identical());
    }

    #[test]
    fn identical_script_is_empty() {
        let d = SchemaDiff { items: vec![same(ObjectKind::Table, "t")], ..Default::default() };
        assert!(d.is_identical());
        assert!(d.sync_script(true).contains("Nothing to do"));
    }

    #[test]
    fn without_drops_nothing_is_removed() {
        use crate::db::ddl::{CheckDef, ColumnDef, ForeignKeyDef, IndexDef, IndexKind, IndexPart};
        let col = |n: &str| ColumnDef {
            name: n.into(),
            data_type: "int".into(),
            nullable: true,
            original_name: Some(n.into()),
            ..Default::default()
        };
        let index = |n: &str, kind, c: &str| IndexDef {
            name: n.into(),
            kind,
            parts: vec![IndexPart { column: c.into(), ..Default::default() }],
            original_name: Some(n.into()),
            ..Default::default()
        };
        let target = TableDesign {
            name: "t".into(),
            columns: vec![col("id"), col("extra_a"), col("b"), col("extra_z")],
            indexes: vec![index("PRIMARY", IndexKind::Primary, "id"), index("ix_extra", IndexKind::Index, "extra_a")],
            foreign_keys: vec![ForeignKeyDef {
                name: "fk_extra".into(),
                columns: vec!["extra_z".into()],
                ref_table: "p".into(),
                ref_columns: vec!["id".into()],
                original_name: Some("fk_extra".into()),
                ..Default::default()
            }],
            checks: vec![CheckDef { name: "ck_extra".into(), clause: "b > 0".into(), original_name: Some("ck_extra".into()) }],
            original_name: Some("t".into()),
            ..Default::default()
        };
        let source = TableDesign { name: "t".into(), columns: vec![col("id"), col("b"), col("new_c")], ..Default::default() };
        let new = align(source, &target);
        let safe = alter_table_sql("d", &target, &keep_extras(&target, new.clone())).unwrap();
        let text = safe.join(";\n");
        assert!(text.contains("ADD COLUMN `new_c`"), "{text}");
        assert!(!text.to_uppercase().contains("DROP"), "{text}");
        assert!(!text.contains("CHANGE COLUMN"), "{text}");
        let full = alter_table_sql("d", &target, &new).unwrap().join(";\n");
        for part in [
            "DROP COLUMN `extra_a`",
            "DROP INDEX `ix_extra`",
            "DROP FOREIGN KEY `fk_extra`",
            "DROP CONSTRAINT `ck_extra`",
            "DROP PRIMARY KEY",
        ] {
            assert!(full.contains(part), "{part} missing in {full}");
        }
    }

    #[test]
    fn removal_only_items_are_not_chosen_without_drops() {
        let mut it = item(ObjectKind::Table, "t", DiffStatus::Different, &["ALTER TABLE `t` DROP COLUMN `a`"], false);
        it.statements.clear();
        let d = SchemaDiff { items: vec![it], ..Default::default() };
        assert!(d.chosen(None, false).is_empty());
        assert!(!d.sync_script(false).contains("DROP"));
        assert!(d.sync_script(true).contains("DROP COLUMN"));
    }

    #[test]
    fn comment_clauses_are_stripped() {
        assert_eq!(
            strip_comment_clauses("CREATE PROCEDURE p() COMMENT 'it''s' SELECT 'COMMENT x', `COMMENT `"),
            "CREATE PROCEDURE p()  SELECT 'COMMENT x', `COMMENT `"
        );
    }

    #[test]
    fn replace_view() {
        assert_eq!(
            replace_view_stmt("CREATE ALGORITHM=UNDEFINED VIEW `v` AS select 1"),
            "CREATE OR REPLACE ALGORITHM=UNDEFINED VIEW `v` AS select 1"
        );
    }
}
