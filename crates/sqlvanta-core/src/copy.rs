//! Copy a database, or some of its objects, to another database on the same
//! or another MySQL / MariaDB server.
//!
//! The source is dumped into a private temporary file, which is then replayed
//! into the target: the same code paths as backup and restore, so definitions
//! and values are converted the same way.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use mysql_async::prelude::*;
use mysql_async::{Conn, Row};

use crate::backup::{self, map_collations, DumpObject, DumpOptions, DumpProgress, FailedStatement, RestoreOptions, RestoreProgress};
use crate::db::meta::{self, DbObjects, ObjectKind};
use crate::db::value::value_to_string;
use crate::db::{CancelToken, Session};
use crate::sql::quote_ident;
use crate::{Error, Result};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyOptions {
    /// What to copy; `None` = every object.
    pub objects: Option<Vec<DumpObject>>,
    /// Drop objects of the same name in the target first. Without it, the
    /// copy refuses to start when one exists.
    pub drop_if_exists: bool,
    /// Copy the rows too.
    pub data: bool,
    /// Copy the triggers of the copied tables.
    pub triggers: bool,
    pub strip_definer: bool,
    /// Size of one bulk `INSERT` in KB; 0 = one row per statement.
    pub bulk_kb: usize,
    pub abort_on_error: bool,
}

impl Default for CopyOptions {
    fn default() -> Self {
        Self { objects: None, drop_if_exists: false, data: true, triggers: true, strip_definer: true, bulk_kb: 1024, abort_on_error: true }
    }
}

#[derive(Debug, Clone)]
pub enum CopyProgress {
    Reading(DumpProgress),
    Writing(RestoreProgress),
}

#[derive(Debug, Clone, Default)]
pub struct CopyStats {
    pub tables: usize,
    pub views: usize,
    pub routines: usize,
    pub triggers: usize,
    pub events: usize,
    pub rows: u64,
    pub warnings: Vec<String>,
    pub failed: Vec<FailedStatement>,
    pub cancelled: bool,
    /// Stopped at the first error; the target holds part of the objects.
    pub aborted: bool,
    pub duration: Duration,
}

impl CopyStats {
    pub fn ok(&self) -> bool {
        self.failed.is_empty() && !self.cancelled
    }
}

/// Every object of a database.
fn all_objects(o: &DbObjects) -> Vec<DumpObject> {
    let item = |kind, name: &str| DumpObject { kind, name: name.to_string() };
    let mut out: Vec<DumpObject> = o.tables.iter().map(|t| item(ObjectKind::Table, &t.name)).collect();
    out.extend(o.views.iter().map(|v| item(ObjectKind::View, v)));
    out.extend(o.procedures.iter().map(|r| item(ObjectKind::Procedure, &r.name)));
    out.extend(o.functions.iter().map(|r| item(ObjectKind::Function, &r.name)));
    out.extend(o.triggers.iter().map(|t| item(ObjectKind::Trigger, &t.name)));
    out.extend(o.events.iter().map(|e| item(ObjectKind::Event, &e.name)));
    out
}

/// The objects of the source to copy under `opts`.
fn selection(source: &DbObjects, opts: &CopyOptions) -> Vec<DumpObject> {
    let chosen = opts.objects.clone().unwrap_or_else(|| all_objects(source));
    let tables: Vec<&str> = chosen.iter().filter(|o| o.kind == ObjectKind::Table).map(|o| o.name.as_str()).collect();
    let mut out: Vec<DumpObject> = chosen.iter().filter(|o| o.kind != ObjectKind::Trigger).cloned().collect();
    if opts.triggers {
        let of_tables = source.triggers.iter().filter(|t| tables.contains(&t.table.as_str()));
        out.extend(of_tables.map(|t| DumpObject { kind: ObjectKind::Trigger, name: t.name.clone() }));
    }
    out
}

/// Names of `wanted` that the target already has. Tables and views share one
/// name space; names are compared without case to be on the safe side.
fn clashes(wanted: &[DumpObject], target: &DbObjects) -> Vec<String> {
    let family = |k| match k {
        ObjectKind::View => ObjectKind::Table,
        k => k,
    };
    let there = all_objects(target);
    wanted
        .iter()
        .filter(|w| there.iter().any(|t| family(t.kind) == family(w.kind) && t.name.eq_ignore_ascii_case(&w.name)))
        .map(|w| format!("{} {}", w.kind.keyword().to_lowercase(), w.name))
        .collect()
}

/// Tells two connections to the same server apart from two servers.
async fn server_identity(conn: &mut Conn) -> Result<Option<String>> {
    Ok(conn.query_first("SELECT CONCAT_WS('|', @@hostname, @@port, @@datadir, @@server_id)").await?)
}

/// Every collation name the server accepts.
async fn collations(conn: &mut Conn) -> Result<std::collections::BTreeSet<String>> {
    let rows: Vec<Row> = conn.query("SELECT * FROM information_schema.COLLATION_CHARACTER_SET_APPLICABILITY").await?;
    let mut out = std::collections::BTreeSet::new();
    for row in rows {
        for i in 0..row.len() {
            if let Some(v) = row.as_ref(i).and_then(value_to_string) {
                out.insert(v.to_ascii_lowercase());
            }
        }
    }
    Ok(out)
}

/// Removes the temporary dump, also when the copy fails or is dropped.
struct TempFile(PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Copy `source_db` of `source` into `target_db` of `target`, creating the
/// target database when it does not exist.
pub async fn copy_database(
    source: &Session,
    source_db: &str,
    target: &Session,
    target_db: &str,
    opts: &CopyOptions,
    progress: &mut (dyn FnMut(CopyProgress) + Send),
    cancel: &CancelToken,
) -> Result<CopyStats> {
    let started = Instant::now();
    let target_db = target_db.trim();
    if target_db.is_empty() {
        return Err(Error::invalid("Give the target database"));
    }
    if target.profile.read_only {
        return Err(Error::invalid(format!("{} is a read-only connection", target.profile.name)));
    }
    if backup::is_system_database(target_db) {
        return Err(Error::invalid(format!("'{target_db}' is a system database")));
    }
    let mut from = source.conn().await?;
    let mut to = target.conn().await?;
    if source_db.eq_ignore_ascii_case(target_db) && server_identity(&mut from).await? == server_identity(&mut to).await? {
        return Err(Error::invalid("Source and target are the same database"));
    }
    let databases = meta::list_databases(&mut from).await?;
    let info =
        databases.iter().find(|d| d.name == source_db).ok_or_else(|| Error::invalid(format!("Database '{source_db}' does not exist")))?;
    let objects = selection(&meta::list_objects(&mut from, source_db).await?, opts);
    if objects.is_empty() {
        return Err(Error::invalid("Select at least one object to copy"));
    }
    let exists = meta::list_databases(&mut to).await?.iter().any(|d| d.name.eq_ignore_ascii_case(target_db));
    if exists && !opts.drop_if_exists {
        let taken = clashes(&objects, &meta::list_objects(&mut to, target_db).await?);
        if !taken.is_empty() {
            let shown = taken.iter().take(8).cloned().collect::<Vec<_>>().join(", ");
            let more = if taken.len() > 8 { format!(" and {} more", taken.len() - 8) } else { String::new() };
            return Err(Error::invalid(format!(
                "The target has these already: {shown}{more}. Choose \"Drop if exists in target\", or copy other objects."
            )));
        }
    }
    let known = collations(&mut to).await?;

    let file = TempFile(std::env::temp_dir().join(format!("sqlvanta-copy-{}.sql", uuid::Uuid::new_v4())));
    let dump = DumpOptions {
        databases: vec![source_db.to_string()],
        objects: Some(objects),
        data: opts.data,
        add_drop: opts.drop_if_exists,
        create_database: false,
        use_database: false,
        bulk_insert: opts.bulk_kb > 0,
        rows_per_insert: usize::MAX,
        max_insert_bytes: opts.bulk_kb.saturating_mul(1024),
        strip_definer: opts.strip_definer,
        abort_on_error: opts.abort_on_error,
        version_comment: false,
        known_collations: Some(known.clone()),
        ..Default::default()
    };
    let out = std::fs::File::create(&file.0)?;
    crate::store::restrict_permissions(&file.0);
    let mut writer = std::io::BufWriter::new(out);
    let dumped = backup::dump(source, &dump, &mut writer, &mut |p| progress(CopyProgress::Reading(p)), cancel).await;
    let dumped = match dumped {
        Ok(s) => s,
        Err(Error::Cancelled) => return Ok(CopyStats { cancelled: true, duration: started.elapsed(), ..Default::default() }),
        Err(e) => return Err(e),
    };
    std::io::Write::flush(&mut writer)?;
    drop(writer);

    if !exists {
        let create =
            format!("CREATE DATABASE {} DEFAULT CHARACTER SET {} COLLATE {}", quote_ident(target_db), info.charset, info.collation);
        to.query_drop(map_collations(&create, &known).0).await?;
    }
    drop(to);
    let restore =
        RestoreOptions { target_database: Some(target_db.to_string()), continue_on_error: !opts.abort_on_error, ..Default::default() };
    let r = backup::restore_file(target, &file.0, restore, &mut |p| progress(CopyProgress::Writing(p)), cancel).await?;
    Ok(CopyStats {
        tables: dumped.tables,
        views: dumped.views,
        routines: dumped.routines,
        triggers: dumped.triggers,
        events: dumped.events,
        rows: dumped.rows,
        warnings: dumped.warnings,
        failed: r.failed,
        cancelled: r.cancelled,
        aborted: r.aborted,
        duration: started.elapsed(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::meta::{TableInfo, TriggerInfo};

    #[test]
    fn triggers_follow_their_tables_and_clashes_are_found() {
        let source = DbObjects {
            tables: vec![TableInfo { name: "a".into(), ..Default::default() }, TableInfo { name: "b".into(), ..Default::default() }],
            views: vec!["v".into()],
            triggers: vec![
                TriggerInfo { name: "ta".into(), table: "a".into(), ..Default::default() },
                TriggerInfo { name: "tb".into(), table: "b".into(), ..Default::default() },
            ],
            ..Default::default()
        };
        let only_a = CopyOptions { objects: Some(vec![DumpObject { kind: ObjectKind::Table, name: "a".into() }]), ..Default::default() };
        let names: Vec<String> = selection(&source, &only_a).into_iter().map(|o| o.name).collect();
        assert_eq!(names, ["a", "ta"]);
        let without = CopyOptions { triggers: false, ..Default::default() };
        assert_eq!(selection(&source, &without).len(), 3);
        let target = DbObjects { views: vec!["A".into()], ..Default::default() };
        assert_eq!(clashes(&selection(&source, &only_a), &target), ["table a"]);
    }
}
