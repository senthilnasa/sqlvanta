//! Structural comparison of two MySQL / MariaDB databases.
//!
//! The diff is oriented *source → target*: the statements it produces
//! transform the **target** database so that it matches the **source**.

use std::collections::{BTreeMap, BTreeSet};

use mysql_async::prelude::*;
use serde::{Deserialize, Serialize};

use crate::backup::{
    collapse_whitespace, show_create_full, strip_auto_increment_option, strip_db_qualifier, strip_definer,
};
use crate::db::ddl::{alter_table_sql, TableDesign};
use crate::db::meta::{self, ObjectKind};
use crate::db::{CancelToken, Session};
use crate::sql::{qualified, quote_ident};
use crate::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DiffStatus {
    OnlyInSource,
    OnlyInTarget,
    Different,
    Same,
}

/// One object of the comparison.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffItem {
    pub kind: ObjectKind,
    pub name: String,
    pub status: DiffStatus,
    /// Statements to run on the target (empty for `Same`). Each is a single
    /// executable statement without a delimiter.
    pub statements: Vec<String>,
    /// The item only removes an object from the target; skipped unless
    /// drops are requested.
    pub destructive: bool,
    /// Human readable one-line description of the difference.
    pub summary: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchemaCompareOptions {
    pub tables: bool,
    pub views: bool,
    pub routines: bool,
    pub triggers: bool,
    pub events: bool,
}

impl Default for SchemaCompareOptions {
    fn default() -> Self {
        Self {
            tables: true,
            views: true,
            routines: true,
            triggers: true,
            events: true,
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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyncOptions {
    /// Also run the `DROP`s of objects that exist only in the target.
    pub include_drops: bool,
    /// Stop at the first failing statement.
    pub stop_on_error: bool,
}

impl Default for SyncOptions {
    fn default() -> Self {
        Self {
            include_drops: false,
            stop_on_error: true,
        }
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

    fn chosen(&self, selected: Option<&[usize]>, include_drops: bool) -> Vec<(usize, &DiffItem)> {
        self.items
            .iter()
            .enumerate()
            .filter(|(i, it)| {
                it.status != DiffStatus::Same
                    && !it.statements.is_empty()
                    && selected.map(|s| s.contains(i)).unwrap_or(true)
                    && (include_drops || !it.destructive)
            })
            .collect()
    }

    /// SQL script that makes the target match the source.
    pub fn sync_script(&self, include_drops: bool) -> String {
        self.sync_script_for(None, include_drops)
    }

    /// Like [`sync_script`](Self::sync_script) but only for the items at the
    /// given indices of `items`.
    pub fn sync_script_for(&self, selected: Option<&[usize]>, include_drops: bool) -> String {
        let chosen = self.chosen(selected, include_drops);
        let mut s = format!(
            "-- SQLvanta schema synchronisation\n-- Source: {}\n-- Target: {}\n\n",
            self.source_db, self.target_db
        );
        if chosen.is_empty() {
            s.push_str("-- Nothing to do: the schemas are identical.\n");
            return s;
        }
        s.push_str(&format!(
            "USE {};\nSET FOREIGN_KEY_CHECKS = 0;\n\n",
            quote_ident(&self.target_db)
        ));
        for (_, it) in chosen {
            s.push_str(&format!("-- {} {}: {}\n", it.kind.keyword(), quote_ident(&it.name), it.summary));
            let program = matches!(
                it.kind,
                ObjectKind::Procedure | ObjectKind::Function | ObjectKind::Trigger | ObjectKind::Event
            );
            if program {
                s.push_str("DELIMITER ;;\n");
                for st in &it.statements {
                    s.push_str(st);
                    s.push_str(" ;;\n");
                }
                s.push_str("DELIMITER ;\n");
            } else {
                for st in &it.statements {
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
        conn.query_drop(format!("USE {}", quote_ident(&self.target_db))).await?;
        conn.query_drop("SET FOREIGN_KEY_CHECKS = 0").await?;
        'items: for (idx, item) in chosen {
            if cancel.is_cancelled() {
                report.cancelled = true;
                break;
            }
            let mut failed = false;
            for st in &item.statements {
                match conn.query_drop(st).await {
                    Ok(()) => report.statements_executed += 1,
                    Err(e) => {
                        let err = Error::from(e);
                        if err.is_connection_lost() {
                            return Err(err);
                        }
                        report.failures.push(ApplyFailure {
                            item: idx,
                            sql: st.clone(),
                            error: err.to_string(),
                        });
                        failed = true;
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
    warnings: Vec<String>,
}

fn normalize(text: &str, db: &str) -> String {
    collapse_whitespace(&strip_definer(&strip_db_qualifier(text, db)))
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
        warnings: Vec::new(),
    };
    if opts.tables {
        let cols = meta::all_columns(&mut conn, db).await?;
        let idx = meta::all_indexes(&mut conn, db).await?;
        let fks = meta::all_foreign_keys(&mut conn, db).await?;
        for t in &objects.tables {
            let tcols = cols.get(&t.name).cloned().unwrap_or_default();
            let tidx = idx.get(&t.name).cloned().unwrap_or_default();
            let tfks: Vec<_> = fks.iter().filter(|f| f.table == t.name).cloned().collect();
            let checks = meta::check_constraints(&mut conn, db, &t.name).await?;
            side.designs
                .insert(t.name.clone(), TableDesign::from_meta(flavor, db, t, &tcols, &tidx, &tfks, &checks));
        }
    }
    let fetch = |kind: ObjectKind, names: Vec<String>| -> Vec<(ObjectKind, String)> {
        names.into_iter().map(|n| (kind, n)).collect()
    };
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
            Ok((text, _)) => {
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

fn clean(text: &str, db: &str) -> String {
    strip_definer(&strip_db_qualifier(text, db)).trim().to_string()
}

/// Compare database `src_db` on `src` with `dst_db` on `dst`.
pub async fn compare_schemas(
    src: &Session,
    src_db: &str,
    dst: &Session,
    dst_db: &str,
    opts: &SchemaCompareOptions,
) -> Result<SchemaDiff> {
    let (a, b) = tokio::try_join!(load_side(src, src_db, opts), load_side(dst, dst_db, opts))?;
    let mut diff = SchemaDiff {
        source_db: src_db.to_string(),
        target_db: dst_db.to_string(),
        items: Vec::new(),
        warnings: a.warnings.iter().chain(b.warnings.iter()).cloned().collect(),
    };

    let mut drops_first: Vec<DiffItem> = Vec::new();
    let mut table_items: Vec<DiffItem> = Vec::new();
    let mut view_items: Vec<DiffItem> = Vec::new();
    let mut program_items: Vec<DiffItem> = Vec::new();
    let mut table_drops: Vec<DiffItem> = Vec::new();

    // ---- tables
    if opts.tables {
        let mut sconn = src.conn().await?;
        let names: BTreeSet<&String> = a.designs.keys().chain(b.designs.keys()).collect();
        for name in names {
            match (a.designs.get(name), b.designs.get(name)) {
                (Some(_), None) => {
                    let (text, _) = show_create_full(&mut sconn, ObjectKind::Table, src_db, name).await?;
                    let text = strip_auto_increment_option(&strip_db_qualifier(&text, src_db));
                    table_items.push(DiffItem {
                        kind: ObjectKind::Table,
                        name: name.clone(),
                        status: DiffStatus::OnlyInSource,
                        statements: vec![text],
                        destructive: false,
                        summary: "missing in target: create table".into(),
                    });
                }
                (None, Some(_)) => table_drops.push(DiffItem {
                    kind: ObjectKind::Table,
                    name: name.clone(),
                    status: DiffStatus::OnlyInTarget,
                    statements: vec![format!("DROP TABLE {}", qualified(dst_db, name))],
                    destructive: true,
                    summary: "only in target: drop table".into(),
                }),
                (Some(s), Some(t)) => {
                    let new = align(s.clone(), t);
                    match alter_table_sql(dst_db, t, &new) {
                        Ok(stmts) if stmts.is_empty() => table_items.push(same(ObjectKind::Table, name)),
                        Ok(stmts) => {
                            let summary = describe_alter(s, t);
                            table_items.push(DiffItem {
                                kind: ObjectKind::Table,
                                name: name.clone(),
                                status: DiffStatus::Different,
                                statements: stmts,
                                destructive: false,
                                summary,
                            })
                        }
                        Err(e) => table_items.push(DiffItem {
                            kind: ObjectKind::Table,
                            name: name.clone(),
                            status: DiffStatus::Different,
                            statements: Vec::new(),
                            destructive: false,
                            summary: format!("differs, but no script could be generated: {e}"),
                        }),
                    }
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
            let item = match (sm.get(name), tm.get(name)) {
                (Some(s), None) => DiffItem {
                    kind,
                    name: name.clone(),
                    status: DiffStatus::OnlyInSource,
                    statements: vec![clean(s, src_db)],
                    destructive: false,
                    summary: format!("missing in target: create {}", kind.keyword().to_lowercase()),
                },
                (None, Some(_)) => {
                    drops_first.push(DiffItem {
                        kind,
                        name: name.clone(),
                        status: DiffStatus::OnlyInTarget,
                        statements: vec![drop_stmt],
                        destructive: true,
                        summary: format!("only in target: drop {}", kind.keyword().to_lowercase()),
                    });
                    continue;
                }
                (Some(s), Some(t)) => {
                    if normalize(s, src_db) == normalize(t, dst_db) {
                        same(kind, name)
                    } else {
                        let create = clean(s, src_db);
                        DiffItem {
                            kind,
                            name: name.clone(),
                            status: DiffStatus::Different,
                            statements: if kind == ObjectKind::View {
                                vec![replace_view_stmt(&create)]
                            } else {
                                vec![drop_stmt, create]
                            },
                            destructive: false,
                            summary: "definition differs".into(),
                        }
                    }
                }
                (None, None) => continue,
            };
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
    let (routines, rest): (Vec<_>, Vec<_>) = programs
        .into_iter()
        .partition(|i| matches!(i.kind, ObjectKind::Function | ObjectKind::Procedure));
    diff.items.extend(routines);
    diff.items.extend(views);
    diff.items.extend(rest);
    diff.items.extend(table_drops);
    Ok(diff)
}

fn same(kind: ObjectKind, name: &str) -> DiffItem {
    DiffItem {
        kind,
        name: name.to_string(),
        status: DiffStatus::Same,
        statements: Vec::new(),
        destructive: false,
        summary: "identical".into(),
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
            let text = it.statements.last().cloned().unwrap_or_default();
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
    let changed = new
        .columns
        .iter()
        .filter(|c| old.columns.iter().any(|o| o.name == c.name))
        .count();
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
        DiffItem {
            kind,
            name: name.into(),
            status,
            statements: stmts.iter().map(|s| s.to_string()).collect(),
            destructive,
            summary: "x".into(),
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
                item(ObjectKind::Procedure, "p", DiffStatus::Different, &["DROP PROCEDURE IF EXISTS `p`", "CREATE PROCEDURE `p`() BEGIN SELECT 1; END"], false),
                item(ObjectKind::Table, "t3", DiffStatus::Same, &[], false),
            ],
            warnings: vec![],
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
        let d = SchemaDiff {
            items: vec![same(ObjectKind::Table, "t")],
            ..Default::default()
        };
        assert!(d.is_identical());
        assert!(d.sync_script(true).contains("Nothing to do"));
    }

    #[test]
    fn replace_view() {
        assert_eq!(
            replace_view_stmt("CREATE ALGORITHM=UNDEFINED VIEW `v` AS select 1"),
            "CREATE OR REPLACE ALGORITHM=UNDEFINED VIEW `v` AS select 1"
        );
    }
}
