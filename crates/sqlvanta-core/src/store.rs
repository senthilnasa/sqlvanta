//! Persistence of connection profiles and query history.

use std::collections::VecDeque;
use std::io::Write;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::profile::ConnectionProfile;
use crate::Result;

/// Write a file atomically: write to a temporary sibling, flush, rename.
pub fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("{}.tmp", path.extension().and_then(|e| e.to_str()).unwrap_or("")));
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Make a file readable by the owner only (Unix). No-op elsewhere; on
/// Windows the per-user application data folder is already private.
pub fn restrict_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct ProfilesFile {
    #[serde(default)]
    profiles: Vec<ConnectionProfile>,
}

/// Saved connection profiles (`connections.json`).
#[derive(Debug)]
pub struct ProfileStore {
    path: PathBuf,
    pub profiles: Vec<ConnectionProfile>,
}

impl ProfileStore {
    pub fn load(dir: &Path) -> Result<Self> {
        let path = dir.join("connections.json");
        let profiles = match std::fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str::<ProfilesFile>(&text)?.profiles,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e.into()),
        };
        Ok(Self { path, profiles })
    }

    pub fn save(&self) -> Result<()> {
        let file = ProfilesFile { profiles: self.profiles.iter().filter(|p| !p.ephemeral).cloned().collect() };
        write_atomic(&self.path, &serde_json::to_vec_pretty(&file)?)?;
        restrict_permissions(&self.path);
        Ok(())
    }

    pub fn get(&self, id: Uuid) -> Option<&ConnectionProfile> {
        self.profiles.iter().find(|p| p.id == id)
    }

    /// Insert or replace by id.
    pub fn upsert(&mut self, profile: ConnectionProfile) {
        if let Some(existing) = self.profiles.iter_mut().find(|p| p.id == profile.id) {
            *existing = profile;
        } else {
            self.profiles.push(profile);
        }
    }

    pub fn remove(&mut self, id: Uuid) -> Option<ConnectionProfile> {
        let idx = self.profiles.iter().position(|p| p.id == id)?;
        Some(self.profiles.remove(idx))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub at: DateTime<Utc>,
    pub connection: String,
    pub database: String,
    pub sql: String,
    pub duration_ms: u64,
    pub ok: bool,
    /// Rows returned or affected.
    pub rows: u64,
}

/// Query history, newest last, stored as JSON lines (`history.jsonl`).
#[derive(Debug)]
pub struct History {
    path: PathBuf,
    limit: usize,
    pub entries: VecDeque<HistoryEntry>,
}

impl History {
    pub fn load(dir: &Path, limit: usize) -> Result<Self> {
        let path = dir.join("history.jsonl");
        let mut entries = VecDeque::new();
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                for line in text.lines() {
                    // Skip corrupted lines instead of losing the whole history.
                    if let Ok(e) = serde_json::from_str::<HistoryEntry>(line) {
                        entries.push_back(e);
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        while entries.len() > limit {
            entries.pop_front();
        }
        Ok(Self { path, limit, entries })
    }

    /// Passwords of account statements are replaced before anything is kept.
    pub fn push(&mut self, mut entry: HistoryEntry) -> Result<()> {
        entry.sql = crate::sql::text::redact_secrets(&entry.sql);
        self.entries.push_back(entry.clone());
        if self.entries.len() > self.limit * 2 {
            // Compact the file occasionally.
            while self.entries.len() > self.limit {
                self.entries.pop_front();
            }
            return self.rewrite();
        }
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&self.path)?;
        let mut line = serde_json::to_string(&entry)?;
        line.push('\n');
        f.write_all(line.as_bytes())?;
        Ok(())
    }

    pub fn clear(&mut self) -> Result<()> {
        self.entries.clear();
        self.rewrite()
    }

    fn rewrite(&self) -> Result<()> {
        let mut buf = String::new();
        for e in &self.entries {
            buf.push_str(&serde_json::to_string(e)?);
            buf.push('\n');
        }
        write_atomic(&self.path, buf.as_bytes())
    }

    /// Entries newest first, optionally filtered by a case-insensitive
    /// substring of the SQL text.
    pub fn search<'a>(&'a self, needle: &'a str) -> impl Iterator<Item = &'a HistoryEntry> + 'a {
        let n = needle.to_lowercase();
        self.entries.iter().rev().filter(move |e| n.is_empty() || e.sql.to_lowercase().contains(&n))
    }
}

/// A query tab as kept in a session file.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SavedTab {
    pub title: String,
    pub sql: String,
    pub file: Option<PathBuf>,
    pub database: Option<String>,
}

/// One connection tab of a session. Passwords are not part of it: restoring
/// needs a saved one.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SavedConnection {
    pub profile: Uuid,
    pub name: String,
    pub tabs: Vec<SavedTab>,
    pub active: usize,
}

/// The open connections and query tabs.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionFile {
    pub connections: Vec<SavedConnection>,
    pub current: usize,
}

impl SessionFile {
    /// The automatically saved session in the data folder.
    pub fn path(dir: &Path) -> PathBuf {
        dir.join("session.json")
    }

    /// An absent file is an empty session.
    pub fn load(path: &Path) -> Result<Self> {
        match std::fs::read(path) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }

    /// Written atomically, so a crash leaves the previous copy.
    pub fn save(&self, path: &Path) -> Result<()> {
        write_atomic(path, &serde_json::to_vec_pretty(self)?)?;
        restrict_permissions(path);
        Ok(())
    }
}

/// Recently used files, newest first (`recent.json`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Recent {
    pub sql: Vec<PathBuf>,
    pub designs: Vec<PathBuf>,
}

impl Recent {
    const KEEP: usize = 10;

    pub fn load(dir: &Path) -> Self {
        std::fs::read(dir.join("recent.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }

    /// Put `path` first in the SQL or schema design list and save. A failure
    /// only loses the entry, so it is logged and ignored.
    pub fn add(dir: &Path, design: bool, path: &Path) {
        let mut r = Self::load(dir);
        let list = if design { &mut r.designs } else { &mut r.sql };
        list.retain(|p| p != path);
        list.insert(0, path.to_path_buf());
        list.truncate(Self::KEEP);
        r.save(dir);
    }

    pub fn save(&self, dir: &Path) {
        let done = serde_json::to_vec_pretty(self).map_err(crate::Error::from).and_then(|b| write_atomic(&dir.join("recent.json"), &b));
        if let Err(e) = done {
            tracing::warn!("cannot save the recent files: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(sql: &str) -> HistoryEntry {
        HistoryEntry { at: Utc::now(), connection: "c".into(), database: "d".into(), sql: sql.into(), duration_ms: 1, ok: true, rows: 0 }
    }

    #[test]
    fn profiles_roundtrip_skip_ephemeral() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = ProfileStore::load(dir.path()).unwrap();
        let p = ConnectionProfile { name: "keep".into(), ..Default::default() };
        let id = p.id;
        s.upsert(p);
        s.upsert(ConnectionProfile { name: "env".into(), ephemeral: true, ..Default::default() });
        s.save().unwrap();
        let s2 = ProfileStore::load(dir.path()).unwrap();
        assert_eq!(s2.profiles.len(), 1);
        assert_eq!(s2.get(id).unwrap().name, "keep");
    }

    #[test]
    fn session_and_recent_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = SessionFile::path(dir.path());
        assert_eq!(SessionFile::load(&path).unwrap(), SessionFile::default());
        let tab = SavedTab { title: "Query 1".into(), sql: "SELECT 1".into(), ..Default::default() };
        let s = SessionFile { connections: vec![SavedConnection { name: "a".into(), tabs: vec![tab], ..Default::default() }], current: 0 };
        s.save(&path).unwrap();
        assert_eq!(SessionFile::load(&path).unwrap(), s);
        for n in 0..12 {
            Recent::add(dir.path(), false, Path::new(&format!("{n}.sql")));
        }
        Recent::add(dir.path(), false, Path::new("5.sql"));
        let r = Recent::load(dir.path());
        assert_eq!(r.sql.len(), 10);
        assert_eq!((r.sql[0].as_path(), r.sql[1].as_path()), (Path::new("5.sql"), Path::new("11.sql")));
        assert!(r.designs.is_empty());
    }

    #[test]
    fn history_append_search_limit() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = History::load(dir.path(), 10).unwrap();
        for i in 0..25 {
            h.push(entry(&format!("select {i}"))).unwrap();
        }
        let h2 = History::load(dir.path(), 10).unwrap();
        assert_eq!(h2.entries.len(), 10);
        assert_eq!(h2.entries.back().unwrap().sql, "select 24");
        // The last 10 entries are select 15..24; "select 2" matches 20..24.
        assert_eq!(h2.search("select 2").count(), 5);
    }

    #[test]
    fn history_survives_corrupt_line() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("history.jsonl"), format!("garbage\n{}\n", serde_json::to_string(&entry("ok")).unwrap())).unwrap();
        let h = History::load(dir.path(), 10).unwrap();
        assert_eq!(h.entries.len(), 1);
    }
}
