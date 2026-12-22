//! Saving and opening layout files. A layout keeps the `CREATE` statement and
//! design of each table, so opening it can tell when the database differs
//! and recreate or change the tables.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use sqlvanta_core::db::ddl::TableDesign;
use sqlvanta_core::db::meta::ObjectKind;
use sqlvanta_core::engine::Connection;
use uuid::Uuid;

use super::{ErFile, FileNode, NodeKey};
use crate::tabs::ServerHandle;

/// How a saved table compares with the database.
pub struct Check {
    pub file: ErFile,
    pub path: PathBuf,
    pub missing: Vec<NodeKey>,
    pub differing: Vec<NodeKey>,
}

/// Add the table definitions and write the file.
pub async fn save(path: PathBuf, mut file: ErFile, servers: HashMap<Uuid, ServerHandle>) -> Result<PathBuf, String> {
    for n in &mut file.nodes {
        let Some(h) = servers.get(&n.key.server) else { continue };
        let mut conn = h.session.conn().await.map_err(|e| e.to_string())?;
        let (db, table) = (&n.key.database, &n.key.table);
        if let Ok(sql) = conn.show_create(ObjectKind::Table, db, table).await {
            n.create = sql;
            n.design = conn.table_design(db, table).await.ok();
        } else {
            n.create = conn.show_create(ObjectKind::View, db, table).await.unwrap_or_default();
        }
    }
    let text = serde_json::to_string_pretty(&file).map_err(|e| e.to_string())?;
    std::fs::write(&path, text).map_err(|e| format!("Could not save the layout: {e}"))?;
    Ok(path)
}

/// The design without what differs between equal tables.
pub fn comparable(d: &TableDesign) -> TableDesign {
    let mut d = d.clone();
    d.original_name = None;
    for c in &mut d.columns {
        c.original_name = None;
    }
    for i in &mut d.indexes {
        i.original_name = None;
    }
    for f in &mut d.foreign_keys {
        f.original_name = None;
    }
    for c in &mut d.checks {
        c.original_name = None;
    }
    d
}

/// Read a layout and compare its tables with the connected servers.
pub async fn open(path: PathBuf, servers: HashMap<Uuid, ServerHandle>) -> Result<Check, String> {
    let text = std::fs::read_to_string(&path).map_err(|e| format!("Could not read the layout: {e}"))?;
    let mut file: ErFile = serde_json::from_str(&text).map_err(|e| format!("Not a diagram file: {e}"))?;
    // Map saved connection ids to open ones, by id and then by name.
    let remap: HashMap<Uuid, Uuid> = file
        .nodes
        .iter()
        .filter_map(|n| {
            let id = n.key.server;
            if servers.contains_key(&id) {
                return Some((id, id));
            }
            let name = file.server_names.get(&id)?;
            servers.values().find(|s| &s.name == name).map(|s| (id, s.id))
        })
        .collect();
    let fix = |k: &mut NodeKey| {
        if let Some(id) = remap.get(&k.server) {
            k.server = *id;
        }
    };
    file.nodes.iter_mut().for_each(|n| fix(&mut n.key));
    file.virtuals.iter_mut().for_each(|v| {
        fix(&mut v.from.key);
        fix(&mut v.to.key);
    });

    let (mut missing, mut differing) = (Vec::new(), Vec::new());
    for n in &file.nodes {
        let Some(h) = servers.get(&n.key.server) else { continue };
        let mut conn = h.session.conn().await.map_err(|e| e.to_string())?;
        match current(&mut conn, n).await {
            Current::Missing => missing.push(n.key.clone()),
            Current::Differs => differing.push(n.key.clone()),
            Current::Same => {}
        }
    }
    Ok(Check { file, path, missing, differing })
}

enum Current {
    Same,
    Missing,
    Differs,
}

async fn current(conn: &mut Connection, n: &FileNode) -> Current {
    let (db, table) = (&n.key.database, &n.key.table);
    let columns = conn.columns(db, table).await.unwrap_or_default();
    if columns.is_empty() {
        return Current::Missing;
    }
    match (&n.design, conn.table_design(db, table).await) {
        (Some(saved), Ok(now)) if comparable(saved) != comparable(&now) => Current::Differs,
        _ => Current::Same,
    }
}

/// Statements that recreate the missing tables in `database`: the tables
/// first, their foreign keys once all of them exist.
pub fn create_sql(conn: &Connection, database: &str, tables: &[&FileNode]) -> Result<Vec<String>, String> {
    let (mut create, mut keys) = (Vec::new(), Vec::new());
    for n in tables {
        let Some(design) = &n.design else { continue };
        let mut full = comparable(design);
        // Keys that pointed into the saved database follow the tables.
        for f in &mut full.foreign_keys {
            if f.ref_schema == n.key.database {
                f.ref_schema = String::new();
            }
        }
        let mut bare = full.clone();
        bare.foreign_keys.clear();
        // SQLite cannot add keys later; it accepts forward references.
        let sqlite = matches!(conn, Connection::Sqlite(_));
        let first = if sqlite { &full } else { &bare };
        create.extend(conn.design_sql(database, None, first).map_err(|e| e.to_string())?);
        if !sqlite && !full.foreign_keys.is_empty() {
            bare.original_name = Some(bare.name.clone());
            keys.extend(conn.design_sql(database, Some(&bare), &full).map_err(|e| e.to_string())?);
        }
    }
    create.extend(keys);
    Ok(create)
}

fn recent_path(data_dir: &Path) -> PathBuf {
    data_dir.join("er-recent.json")
}

pub fn recent(data_dir: &Path) -> Vec<PathBuf> {
    std::fs::read_to_string(recent_path(data_dir)).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

/// Put `file` at the top of the recent layouts.
pub fn remember(data_dir: &Path, list: &mut Vec<PathBuf>, file: &Path) {
    list.retain(|p| p != file);
    list.insert(0, file.to_path_buf());
    list.truncate(8);
    if let Ok(s) = serde_json::to_string(list) {
        let _ = std::fs::write(recent_path(data_dir), s);
    }
}
