//! Copying an Oracle schema, or some of its objects, into an existing schema.
//!
//! The copy goes through the Oracle backup and restore. Oracle commits every
//! definition, so nothing can be rolled back: what can be refused is refused
//! before the first statement, and a run that does not succeed lists what it
//! left in the target.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;
use std::time::Instant;

use super::{selection, CopyOptions, CopyProgress, CopyStats, TempFile};
use crate::backup::{self, DumpObject, DumpOptions, RestoreOptions};
use crate::db::meta::{DbObjects, ObjectKind};
use crate::db::CancelToken;
use crate::engine::oracle::{self as ora, OraConn};
use crate::engine::Session;
use crate::{Error, Result};

/// Names listed in one message.
const SHOWN: usize = 12;

/// The object types of `ALL_OBJECTS` that a copy creates, and their kind.
/// Types have none: they are part of whole-schema copies only.
const TYPES: [(&str, Option<ObjectKind>); 10] = [
    ("TABLE", Some(ObjectKind::Table)),
    ("VIEW", Some(ObjectKind::View)),
    ("MATERIALIZED VIEW", Some(ObjectKind::MaterializedView)),
    ("SEQUENCE", Some(ObjectKind::Sequence)),
    ("SYNONYM", Some(ObjectKind::Synonym)),
    ("PROCEDURE", Some(ObjectKind::Procedure)),
    ("FUNCTION", Some(ObjectKind::Function)),
    ("PACKAGE", Some(ObjectKind::Package)),
    ("TYPE", None),
    ("TRIGGER", Some(ObjectKind::Trigger)),
];

/// Names that are taken in one schema: `(namespace, name)`, where tables,
/// views, code and the like share `OBJECT`.
type Names = BTreeMap<(&'static str, String), Taken>;

struct Taken {
    /// `TABLE`, `VIEW`, `INDEX`, ...
    kind: String,
    /// The table of an index or constraint.
    table: String,
}

fn namespace(kind: &str) -> &'static str {
    match kind {
        "TRIGGER" => "TRIGGER",
        "INDEX" => "INDEX",
        "CONSTRAINT" => "CONSTRAINT",
        _ => "OBJECT",
    }
}

fn s(r: &[Option<String>], i: usize) -> String {
    r.get(i).cloned().flatten().unwrap_or_default()
}

fn list(names: impl IntoIterator<Item = String>) -> String {
    let all: Vec<String> = names.into_iter().collect();
    let shown = all.iter().take(SHOWN).cloned().collect::<Vec<_>>().join(", ");
    match all.len().checked_sub(SHOWN).filter(|n| *n > 0) {
        Some(more) => format!("{shown} and {more} more"),
        None => shown,
    }
}

async fn rows(c: &OraConn, sql: &str, values: &[&str]) -> Result<Vec<Vec<Option<String>>>> {
    c.rows(sql, values.iter().map(|v| ora::text(v)).collect()).await
}

async fn value(c: &OraConn, sql: &str, values: &[&str]) -> Result<String> {
    Ok(rows(c, sql, values).await?.first().map(|r| s(r, 0)).unwrap_or_default())
}

/// What the schema holds: objects, indexes and named constraints.
async fn names(c: &OraConn, owner: &str) -> Result<Names> {
    let mut out = Names::new();
    let objects = "SELECT object_type, object_name FROM all_objects WHERE owner = :1 AND object_name NOT LIKE 'BIN$%' \
                   AND object_name NOT LIKE 'ISEQ$$%' AND object_name NOT LIKE 'SYS\\_%' ESCAPE '\\' ORDER BY object_type";
    for r in rows(c, objects, &[owner]).await? {
        let (kind, name) = (s(&r, 0), s(&r, 1));
        if TYPES.iter().any(|(t, _)| *t == kind) {
            // A materialized view also has a table of its name.
            let key = (namespace(&kind), name);
            if kind == "MATERIALIZED VIEW" || !out.contains_key(&key) {
                out.insert(key, Taken { kind, table: String::new() });
            }
        }
    }
    let indexes = "SELECT index_name, table_name FROM all_indexes WHERE owner = :1 AND table_owner = :1 AND generated = 'N' \
                   AND index_type <> 'LOB' AND index_name NOT LIKE 'BIN$%'";
    for r in rows(c, indexes, &[owner]).await? {
        out.insert(("INDEX", s(&r, 0)), Taken { kind: "INDEX".into(), table: s(&r, 1) });
    }
    let constraints = "SELECT constraint_name, table_name FROM all_constraints WHERE owner = :1 AND generated = 'USER NAME' \
                       AND constraint_name NOT LIKE 'BIN$%' AND table_name NOT LIKE 'BIN$%'";
    for r in rows(c, constraints, &[owner]).await? {
        out.insert(("CONSTRAINT", s(&r, 0)), Taken { kind: "CONSTRAINT".into(), table: s(&r, 1) });
    }
    Ok(out)
}

/// The part of `source` that the copy creates. `chosen` = `None` for all.
fn created(source: &Names, chosen: Option<&[DumpObject]>, triggers: bool) -> Vec<((&'static str, String), String, String)> {
    let picked = |kind: ObjectKind, name: &str| chosen.is_none_or(|l| l.iter().any(|o| o.kind == kind && o.name == name));
    source
        .iter()
        .filter(|((space, name), taken)| match *space {
            "INDEX" | "CONSTRAINT" => picked(ObjectKind::Table, &taken.table),
            "TRIGGER" => triggers && picked(ObjectKind::Trigger, name),
            _ => match TYPES.iter().find(|(t, _)| *t == taken.kind).and_then(|(_, k)| *k) {
                Some(kind) => picked(kind, name),
                None => chosen.is_none(),
            },
        })
        .map(|(key, t)| (key.clone(), t.kind.clone(), t.table.clone()))
        .collect()
}

/// Names the copy would create that the target has already. With `drop`,
/// those that the script drops first are fine. Objects come first; the
/// indexes and constraints of a table that is listed are not repeated.
fn clashes(wanted: &[((&'static str, String), String, String)], target: &Names, drop: bool) -> Vec<String> {
    let tables: BTreeSet<&str> = wanted.iter().filter(|w| w.1 == "TABLE").map(|w| w.0 .1.as_str()).collect();
    let found: Vec<_> = wanted
        .iter()
        .filter_map(|(key, kind, _)| Some((key, kind, target.get(key)?)))
        .filter(|(key, kind, there)| {
            !drop
                || match key.0 {
                    "OBJECT" => there.kind != **kind,
                    "INDEX" | "CONSTRAINT" => !tables.contains(there.table.as_str()),
                    _ => false,
                }
        })
        .collect();
    let listed: BTreeSet<&str> = found.iter().filter(|f| *f.1 == "TABLE").map(|f| f.0 .1.as_str()).collect();
    let order = |space: &str| ["OBJECT", "TRIGGER", "INDEX", "CONSTRAINT"].iter().position(|s| *s == space);
    let mut found: Vec<_> = found.iter().filter(|(_, _, there)| there.table.is_empty() || !listed.contains(there.table.as_str())).collect();
    found.sort_by_key(|(key, kind, _)| (order(key.0), *kind != "TABLE"));
    found.iter().map(|(key, kind, _)| format!("{} {}", kind.to_ascii_lowercase(), key.1)).collect()
}

/// Sequences that chosen tables' defaults and chosen triggers use, and that
/// the target does not have.
async fn used_sequences(c: &mut OraConn, owner: &str, objects: &[DumpObject], target: &Names) -> Result<Vec<String>> {
    let sequences: Vec<String> =
        rows(c, "SELECT sequence_name FROM all_sequences WHERE sequence_owner = :1", &[owner]).await?.iter().map(|r| s(r, 0)).collect();
    let mut used = BTreeSet::new();
    for o in objects {
        match o.kind {
            ObjectKind::Table => {
                for column in c.columns(owner, &o.name).await? {
                    let default = column.default.unwrap_or_default();
                    used.extend(sequences.iter().filter(|q| names_sequence(&default, q)).cloned());
                }
            }
            ObjectKind::Trigger => {
                let sql = "SELECT referenced_name FROM all_dependencies WHERE owner = :1 AND name = :2 AND type = 'TRIGGER' \
                           AND referenced_owner = :1 AND referenced_type = 'SEQUENCE'";
                used.extend(rows(c, sql, &[owner, &o.name]).await?.iter().map(|r| s(r, 0)));
            }
            _ => {}
        }
    }
    used.retain(|q| !q.starts_with("ISEQ$$") && !target.contains_key(&("OBJECT", q.clone())));
    used.retain(|q| !objects.iter().any(|o| o.kind == ObjectKind::Sequence && o.name == *q));
    Ok(used.into_iter().collect())
}

/// Whether a column's default takes a value from the sequence.
fn names_sequence(default: &str, sequence: &str) -> bool {
    if default.contains(&format!("\"{sequence}\".")) {
        return true;
    }
    // Unquoted names are folded to upper case.
    let text = default.to_ascii_uppercase();
    let needle = format!("{sequence}.");
    sequence == sequence.to_ascii_uppercase()
        && text.match_indices(&needle).any(|(at, _)| {
            let before = text[..at].chars().next_back();
            let after = &text[at + needle.len()..];
            !before.is_some_and(|c| c.is_alphanumeric() || "_$#".contains(c))
                && (after.starts_with("NEXTVAL") || after.starts_with("CURRVAL"))
        })
}

/// What a user who copies into another user's schema needs. Without them the
/// target's objects may not even be visible, so drops are asked for by kind.
async fn missing_privileges(
    c: &OraConn,
    wanted: &[((&'static str, String), String, String)],
    identity: &BTreeSet<String>,
    opts: &CopyOptions,
) -> Result<Vec<String>> {
    let mut need = BTreeSet::new();
    // An identity column has a sequence: read with the table, then restarted.
    if wanted.iter().any(|(key, kind, _)| kind == "TABLE" && identity.contains(&key.1)) {
        need.extend(["CREATE ANY SEQUENCE".to_string(), "SELECT ANY SEQUENCE".into(), "ALTER ANY SEQUENCE".into()]);
    }
    for (_, kind, _) in wanted {
        let word = match kind.as_str() {
            "PROCEDURE" | "FUNCTION" | "PACKAGE" => "PROCEDURE",
            "CONSTRAINT" => continue,
            other => other,
        };
        if kind == "TABLE" {
            need.extend(["CREATE ANY TABLE".to_string(), "ALTER ANY TABLE".into(), "COMMENT ANY TABLE".into()]);
            if opts.data {
                need.insert("INSERT ANY TABLE".into());
            }
        } else {
            need.insert(format!("CREATE ANY {word}"));
        }
        // Its definition ends with `ALTER TRIGGER ... ENABLE`.
        if kind == "TRIGGER" {
            need.insert("ALTER ANY TRIGGER".into());
        }
        // Indexes go with their tables, and triggers are replaced.
        if opts.drop_if_exists && !matches!(kind.as_str(), "TRIGGER" | "INDEX") {
            need.insert(format!("DROP ANY {word}"));
        }
    }
    let have: BTreeSet<String> = rows(c, "SELECT privilege FROM session_privs", &[]).await?.iter().map(|r| s(r, 0)).collect();
    Ok(need.into_iter().filter(|p| !have.contains(p)).collect())
}

/// Tells two schemas apart, whichever connection they are read through.
async fn identity(c: &OraConn, schema: &str) -> Result<String> {
    value(
        c,
        "SELECT SYS_CONTEXT('USERENV', 'DB_UNIQUE_NAME') || '|' || SYS_CONTEXT('USERENV', 'DB_DOMAIN') || '|' || \
         SYS_CONTEXT('USERENV', 'CON_NAME') || '|' || user_id || '|' || TO_CHAR(created, 'YYYYMMDDHH24MISS') \
         FROM all_users WHERE username = :1",
        &[schema],
    )
    .await
}

/// The exact name of a schema: as typed, or as Oracle reads an unquoted name.
async fn schema_name(c: &OraConn, typed: &str) -> Result<Option<String>> {
    for name in [typed.to_string(), typed.to_uppercase()] {
        if !value(c, "SELECT username FROM all_users WHERE username = :1", &[&name]).await?.is_empty() {
            return Ok(Some(name));
        }
    }
    Ok(None)
}

/// Objects by `object_id`, to see what a run created and dropped.
async fn snapshot(c: &OraConn, owner: &str) -> Result<BTreeMap<String, String>> {
    let sql = "SELECT object_id, LOWER(object_type) || ' ' || object_name FROM all_objects WHERE owner = :1 \
               AND object_type NOT IN ('INDEX', 'LOB', 'TABLE PARTITION', 'INDEX PARTITION', 'LOB PARTITION') \
               AND object_name NOT LIKE 'BIN$%' AND object_name NOT LIKE 'ISEQ$$%' ORDER BY object_type, object_name";
    Ok(rows(c, sql, &[owner]).await?.iter().map(|r| (s(r, 0), s(r, 1))).collect())
}

async fn invalid_objects(c: &OraConn, owner: &str) -> Result<BTreeSet<String>> {
    let sql = "SELECT object_type || ' ' || object_name FROM all_objects WHERE owner = :1 AND status = 'INVALID'";
    Ok(rows(c, sql, &[owner]).await?.iter().map(|r| s(r, 0)).collect())
}

/// What a run that did not succeed changed in the target.
async fn leftovers(target: &Session, owner: &str, before: &BTreeMap<String, String>) -> Result<String> {
    let after = snapshot(&target.as_oracle().ok_or(Error::NotConnected)?.conn().await?, owner).await?;
    let new: Vec<String> = after.iter().filter(|(id, _)| !before.contains_key(*id)).map(|(_, n)| n.clone()).collect();
    let gone: Vec<String> = before.iter().filter(|(_, n)| !after.values().any(|a| a == *n)).map(|(_, n)| n.clone()).collect();
    let mut text = if new.is_empty() {
        format!("No new object was left in schema {owner}.")
    } else {
        format!(
            "Left in schema {owner}, because Oracle commits each definition: {}. Tables may hold only some of their rows. \
             Remove these, or copy again with \"Drop if exists in target\".",
            list(new)
        )
    };
    if !gone.is_empty() {
        text.push_str(&format!(" Dropped from it and not created again: {}.", list(gone)));
    }
    Ok(text)
}

/// What was checked before the first statement.
struct Plan {
    /// The exact name of the target schema.
    schema: String,
    /// `None` = the whole schema.
    objects: Option<Vec<DumpObject>>,
    /// Source and target are schemas of one database.
    same_database: bool,
    warnings: Vec<String>,
}

async fn plan(source: &Session, owner: &str, target: &Session, typed: &str, opts: &CopyOptions) -> Result<Plan> {
    let (Some(from), Some(to)) = (source.as_oracle(), target.as_oracle()) else {
        return Err(Error::invalid("Not an Oracle connection"));
    };
    let (mut from, to) = (from.conn().await?, to.conn().await?);
    let Some(schema) = schema_name(&to, typed).await? else {
        return Err(Error::invalid(format!(
            "Schema '{typed}' does not exist on the target. An Oracle schema is a user: create it first, with a quota on a tablespace."
        )));
    };
    if crate::db::meta::is_oracle_system(&schema) {
        return Err(Error::invalid(format!("'{schema}' is a system database")));
    }
    if schema_name(&from, owner).await?.as_deref() != Some(owner) {
        return Err(Error::invalid(format!("Database '{owner}' does not exist")));
    }
    let database = |id: String| id.rsplitn(3, '|').last().unwrap_or_default().to_string();
    let (from_id, to_id) = (identity(&from, owner).await?, identity(&to, &schema).await?);
    if from_id == to_id {
        return Err(Error::invalid("Source and target are the same database"));
    }
    let same_database = database(from_id) == database(to_id);

    let mut warnings = Vec::new();
    let session_user = "SELECT SYS_CONTEXT('USERENV', 'SESSION_USER') FROM dual";
    let reader = value(&from, session_user, &[]).await?;
    if reader != owner {
        let role = "SELECT role FROM session_roles WHERE role = 'SELECT_CATALOG_ROLE'";
        if value(&from, role, &[]).await?.is_empty() {
            return Err(Error::invalid(format!(
                "{reader} cannot read the definitions of schema {owner}. Connect to the source as {owner}, or as a user with the \
                 role SELECT_CATALOG_ROLE and SELECT rights on its tables."
            )));
        }
        let hidden = value(
            &from,
            "SELECT COUNT(*) FROM (SELECT object_type, object_name FROM dba_objects WHERE owner = :1 AND object_type IN \
             ('TABLE', 'VIEW', 'MATERIALIZED VIEW', 'SEQUENCE', 'SYNONYM', 'PROCEDURE', 'FUNCTION', 'PACKAGE', 'TYPE', 'TRIGGER') \
             MINUS SELECT object_type, object_name FROM all_objects WHERE owner = :1)",
            &[owner],
        )
        .await?;
        if hidden != "0" {
            warnings.push(format!("{hidden} objects of schema {owner} are not visible to {reader} and are not copied."));
        }
    }

    let found: DbObjects = from.list_objects(owner).await?;
    let mut objects = opts.objects.is_some().then(|| selection(&found, opts));
    let there = names(&to, &schema).await?;
    if let Some(list) = objects.as_mut() {
        if list.is_empty() {
            return Err(Error::invalid("Select at least one object to copy"));
        }
        let sequences = used_sequences(&mut from, owner, list, &there).await?;
        list.extend(sequences.into_iter().map(|name| DumpObject { kind: ObjectKind::Sequence, name }));
    }
    let source_names = names(&from, owner).await?;
    let wanted = created(&source_names, objects.as_deref(), opts.triggers);
    if wanted.is_empty() {
        return Err(Error::invalid("Select at least one object to copy"));
    }
    let taken = clashes(&wanted, &there, opts.drop_if_exists);
    if !taken.is_empty() {
        let help = if opts.drop_if_exists {
            "They are of another kind or belong to other tables, so they are not dropped"
        } else {
            "Choose \"Drop if exists in target\", or copy other objects"
        };
        return Err(Error::invalid(format!("The target has these already: {}. {help}.", list(taken))));
    }
    // A foreign key to a table that is neither copied nor there fails late.
    let tables: BTreeSet<&str> = wanted.iter().filter(|w| w.1 == "TABLE").map(|w| w.0 .1.as_str()).collect();
    if objects.is_some() {
        let sql = "SELECT c.table_name, p.table_name FROM all_constraints c JOIN all_constraints p ON p.owner = c.r_owner \
                   AND p.constraint_name = c.r_constraint_name WHERE c.owner = :1 AND c.constraint_type = 'R' AND c.r_owner = :1";
        let broken: BTreeSet<String> = rows(&from, sql, &[owner])
            .await?
            .iter()
            .map(|r| (s(r, 0), s(r, 1)))
            .filter(|(child, parent)| {
                tables.contains(child.as_str()) && !tables.contains(parent.as_str()) && !there.contains_key(&("OBJECT", parent.clone()))
            })
            .map(|(child, parent)| format!("{child} refers to {parent}"))
            .collect();
        if !broken.is_empty() {
            return Err(Error::invalid(format!(
                "Foreign keys point to tables that are neither copied nor in the target: {}. Copy those tables too.",
                list(broken)
            )));
        }
    }
    let writer = value(&to, session_user, &[]).await?;
    if writer != schema {
        let sql = "SELECT table_name FROM all_tab_identity_cols WHERE owner = :1";
        let identity = rows(&from, sql, &[owner]).await?.iter().map(|r| s(r, 0)).collect();
        let missing = missing_privileges(&to, &wanted, &identity, opts).await?;
        if !missing.is_empty() {
            return Err(Error::invalid(format!(
                "{writer} may not create these objects in schema {schema} (missing: {}). Connect to the target as {schema}, or \
                 have these privileges granted.",
                missing.join(", ")
            )));
        }
    }
    Ok(Plan { schema, objects, same_database, warnings })
}

/// Code and views of the new schema that still name the source schema: the
/// text of a definition is copied as it was written.
async fn still_source(c: &OraConn, schema: &str, source: &str, before: &BTreeMap<String, String>) -> Result<Option<String>> {
    let sql = "SELECT DISTINCT o.object_id, LOWER(d.type) || ' ' || d.name FROM all_dependencies d JOIN all_objects o \
               ON o.owner = d.owner AND o.object_name = d.name AND o.object_type = d.type \
               WHERE d.owner = :1 AND d.referenced_owner = :2";
    let found: Vec<String> =
        rows(c, sql, &[schema, source]).await?.iter().filter(|r| !before.contains_key(&s(r, 0))).map(|r| s(r, 1)).collect();
    Ok((!found.is_empty()).then(|| {
        format!("These name schema {source} in their text and still use it, not the copy: {}. Edit them in the target.", list(found))
    }))
}

pub(super) async fn copy(
    source: &Session,
    owner: &str,
    target: &Session,
    typed: &str,
    opts: &CopyOptions,
    progress: &mut (dyn FnMut(CopyProgress) + Send),
    cancel: &CancelToken,
) -> Result<CopyStats> {
    let started = Instant::now();
    let Plan { schema, objects, same_database, mut warnings } = plan(source, owner, target, typed, opts).await?;
    let file = TempFile(std::env::temp_dir().join(format!("sqlvanta-copy-{}.sql", uuid::Uuid::new_v4())));
    let dump = DumpOptions {
        databases: vec![owner.to_string()],
        objects,
        data: opts.data,
        triggers: opts.triggers,
        events: false,
        add_drop: opts.drop_if_exists,
        // Code is created with `CREATE OR REPLACE`: only when asked for.
        no_replace: !opts.drop_if_exists,
        create_database: false,
        use_database: false,
        abort_on_error: opts.abort_on_error,
        version_comment: false,
        ..Default::default()
    };
    let out = std::fs::File::create(&file.0)?;
    crate::store::restrict_permissions(&file.0);
    let mut writer = std::io::BufWriter::new(out);
    let dumped = backup::dump_session(source, &dump, &mut writer, &mut |p| progress(CopyProgress::Reading(p)), cancel).await;
    let dumped = match dumped {
        Ok(s) => s,
        Err(Error::Cancelled) => return Ok(CopyStats { cancelled: true, duration: started.elapsed(), ..Default::default() }),
        Err(e) => return Err(e),
    };
    writer.flush()?;
    drop(writer);
    warnings.extend(dumped.warnings);

    let to = target.as_oracle().ok_or(Error::NotConnected)?.conn().await?;
    let before = snapshot(&to, &schema).await?;
    let invalid = invalid_objects(&to, &schema).await?;
    let restore = RestoreOptions {
        target_database: Some(schema.clone()),
        exact_schema: true,
        continue_on_error: !opts.abort_on_error,
        total_bytes: std::fs::metadata(&file.0).ok().map(|m| m.len()),
        ..Default::default()
    };
    let r = match backup::restore_session_file(target, &file.0, restore, &mut |p| progress(CopyProgress::Writing(p)), cancel).await {
        Ok(r) => r,
        Err(e) => {
            let left = leftovers(target, &schema, &before)
                .await
                .unwrap_or_else(|_| format!("Look in schema {schema}: what was created before the error stays there."));
            return Err(Error::invalid(format!("{e}\n{left}")));
        }
    };
    let mut failed = r.failed;
    // Objects that were invalid before the copy are not its failures.
    failed.retain(|f| !(invalid.contains(&f.sql) && f.error.ends_with("see USER_ERRORS")));
    if r.cancelled || !failed.is_empty() {
        warnings.push(leftovers(target, &schema, &before).await?);
    }
    if same_database {
        warnings.extend(still_source(&to, &schema, owner, &before).await?);
    }
    Ok(CopyStats {
        tables: dumped.tables,
        views: dumped.views,
        routines: dumped.routines,
        triggers: dumped.triggers,
        events: 0,
        rows: dumped.rows,
        warnings,
        failed,
        cancelled: r.cancelled,
        aborted: r.aborted,
        rolled_back: false,
        duration: started.elapsed(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn taken(entries: &[(&'static str, &str, &str, &str)]) -> Names {
        entries
            .iter()
            .map(|(space, name, kind, table)| ((*space, name.to_string()), Taken { kind: kind.to_string(), table: table.to_string() }))
            .collect()
    }

    #[test]
    fn what_is_created_and_what_clashes() {
        let source = taken(&[
            ("OBJECT", "T", "TABLE", ""),
            ("OBJECT", "t", "TABLE", ""),
            ("OBJECT", "TY", "TYPE", ""),
            ("INDEX", "T_I", "INDEX", "T"),
            ("TRIGGER", "TG", "TRIGGER", ""),
        ]);
        assert_eq!(created(&source, None, true).len(), 5);
        let only = [DumpObject { kind: ObjectKind::Table, name: "T".into() }];
        let wanted = created(&source, Some(&only), true);
        assert_eq!(wanted.iter().map(|w| w.0 .1.as_str()).collect::<Vec<_>>(), ["T_I", "T"]);
        // Quoted names differ by case.
        assert!(clashes(&wanted, &taken(&[("OBJECT", "t", "TABLE", "")]), false).is_empty());
        let there = taken(&[("OBJECT", "T", "VIEW", ""), ("INDEX", "T_I", "INDEX", "OTHER")]);
        assert_eq!(clashes(&wanted, &there, true), ["table T", "index T_I"]);
        let same = taken(&[("OBJECT", "T", "TABLE", ""), ("INDEX", "T_I", "INDEX", "T")]);
        assert!(clashes(&wanted, &same, true).is_empty());
        assert_eq!(clashes(&wanted, &same, false), ["table T"]);
    }

    #[test]
    fn defaults_that_use_a_sequence() {
        for yes in ["ids.nextval", "\"SRC\".\"IDS\".NEXTVAL", "\"IDS\".\"NEXTVAL\"", "src.ids.NextVal"] {
            assert!(names_sequence(yes, "IDS"), "{yes}");
        }
        for no in ["my_ids.nextval", "'ids.'", "ids2.nextval", "1"] {
            assert!(!names_sequence(no, "IDS"), "{no}");
        }
    }
}
