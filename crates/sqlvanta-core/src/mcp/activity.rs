//! What AI apps ran, kept in the data folder for the person to look at.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::sql::text::redact_secrets;
use crate::store::open_private_append;

const FILE: &str = "mcp-activity.jsonl";
/// A full file is set aside once, so the two together stay below twice this.
const LIMIT: u64 = 1 << 20;
const STATEMENT_LIMIT: usize = 4000;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub time: String,
    pub connection: String,
    pub tool: String,
    pub statement: String,
    #[serde(default)]
    pub rows: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

pub fn path(data_dir: &Path) -> PathBuf {
    data_dir.join(FILE)
}

/// Add an entry. The statement loses its passwords first.
pub fn record(data_dir: &Path, mut entry: Entry) -> std::io::Result<()> {
    static LOCK: Mutex<()> = Mutex::new(());
    let _one = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    entry.time = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    entry.statement = redact_secrets(&entry.statement);
    if entry.statement.len() > STATEMENT_LIMIT {
        let cut = (0..=STATEMENT_LIMIT).rev().find(|&i| entry.statement.is_char_boundary(i)).unwrap_or(0);
        entry.statement.truncate(cut);
        entry.statement.push('…');
    }
    let file = path(data_dir);
    if std::fs::metadata(&file).is_ok_and(|m| m.len() >= LIMIT) {
        std::fs::rename(&file, data_dir.join(format!("{FILE}.1")))?;
    }
    let mut line = serde_json::to_vec(&entry)?;
    line.push(b'\n');
    open_private_append(&file)?.write_all(&line)
}

/// The newest `count` entries, newest first.
pub fn recent(data_dir: &Path, count: usize) -> Vec<Entry> {
    let text = std::fs::read_to_string(path(data_dir)).unwrap_or_default();
    text.lines().rev().filter_map(|l| serde_json::from_str(l).ok()).take(count).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passwords_are_left_out_and_the_file_is_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let entry = |statement: String| Entry { connection: "c".into(), tool: "query".into(), statement, ..Default::default() };
        record(dir.path(), entry("CREATE USER a IDENTIFIED BY 'hunter2'".into())).unwrap();
        let got = recent(dir.path(), 5);
        assert!(!got[0].statement.contains("hunter2"), "{got:?}");
        for i in 0..600 {
            record(dir.path(), entry(format!("select {i} {}", "é".repeat(3000)))).unwrap();
        }
        assert!(std::fs::metadata(path(dir.path())).unwrap().len() < LIMIT + 10_000);
        assert!(recent(dir.path(), 1)[0].statement.starts_with("select 599 "));
    }
}
