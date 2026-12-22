//! What the data grid remembers between runs (`grid.json`): column widths,
//! row limits, copy and export options.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use sqlvanta_core::io::export::ExportOptions;

#[derive(Serialize, Deserialize, Default, Clone)]
#[serde(default)]
pub struct Prefs {
    /// `connection|database|table|column` -> width in points.
    pub widths: BTreeMap<String, f32>,
    /// `database|table` -> (limit rows, number of rows).
    pub limits: BTreeMap<String, (bool, u64)>,
    pub copy: Option<ExportOptions>,
    pub export: Option<ExportOptions>,
    pub open_exported: bool,
    /// Save pending edits when the cursor moves to another row.
    pub auto_save: bool,
    pub wrap: bool,
    pub format_json: bool,
    /// Foreign key lookup: hidden columns by `database|table`.
    pub lookup_hidden: BTreeMap<String, Vec<String>>,
}

static STORE: Mutex<Option<(PathBuf, Prefs)>> = Mutex::new(None);

/// Load from the data folder. Without this (tests) nothing is written.
pub fn init(dir: &Path) {
    let path = dir.join("grid.json");
    let prefs = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    *STORE.lock().unwrap() = Some((path, prefs));
}

pub fn get<T: Default>(f: impl FnOnce(&Prefs) -> T) -> T {
    STORE.lock().unwrap().as_ref().map(|s| f(&s.1)).unwrap_or_default()
}

pub fn update(f: impl FnOnce(&mut Prefs)) {
    let mut store = STORE.lock().unwrap();
    let Some((path, prefs)) = store.as_mut() else { return };
    f(prefs);
    if let Ok(json) = serde_json::to_vec_pretty(prefs) {
        let _ = sqlvanta_core::store::write_atomic(path, &json);
    }
}
