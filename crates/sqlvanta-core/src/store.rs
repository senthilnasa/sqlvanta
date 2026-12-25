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
/// The file is readable by the owner only from the start (Unix).
pub fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        create_private_dirs(parent)?;
    }
    // Unique, so that two writers never share a temporary file.
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".{}.tmp", uuid::Uuid::new_v4().simple()));
    let tmp = PathBuf::from(name);
    let written = (|| {
        let mut f = private_options().write(true).create_new(true).open(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    Ok(written?)
}

/// Options that create a file only its owner can read (Unix).
fn private_options() -> std::fs::OpenOptions {
    #[allow(unused_mut)]
    let mut options = std::fs::OpenOptions::new();
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
}

/// Open a private file to append to; an existing one is made private too.
pub fn open_private_append(path: &Path) -> std::io::Result<std::fs::File> {
    let file = private_options().create(true).append(true).open(path)?;
    restrict_permissions(path);
    Ok(file)
}

/// Create the missing folders of `dir`, for the owner only (Unix).
fn create_private_dirs(dir: &Path) -> std::io::Result<()> {
    #[allow(unused_mut)]
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.recursive(true).create(dir)
}

/// Create the data directory, or close an existing one to other users (Unix).
pub fn private_dir(dir: &Path) -> Result<()> {
    create_private_dirs(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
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
    /// Why nothing may be written (see [`ProfileStore::unreadable`]).
    unreadable: Option<String>,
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
        Ok(Self { path, unreadable: None, profiles })
    }

    /// An empty store for when `connections.json` could not be loaded. It never
    /// writes, so the file stays as it is.
    pub fn unreadable(dir: &Path, why: impl std::fmt::Display) -> Self {
        let path = dir.join("connections.json");
        let why = format!(
            "Cannot read your saved connections from {} ({why}). The file was left as it is, and changes are not \
             saved until it is fixed or moved away and SQLvanta is restarted",
            path.display()
        );
        Self { path, unreadable: Some(why), profiles: Vec::new() }
    }

    /// The message of an [`ProfileStore::unreadable`] store.
    pub fn problem(&self) -> Option<&str> {
        self.unreadable.as_deref()
    }

    pub fn save(&self) -> Result<()> {
        if let Some(why) = &self.unreadable {
            return Err(crate::Error::invalid(why.clone()));
        }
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
    /// `None`: kept in memory only.
    path: Option<PathBuf>,
    limit: usize,
    pub entries: VecDeque<HistoryEntry>,
}

impl History {
    pub fn load(dir: &Path, limit: usize) -> Result<Self> {
        let path = dir.join("history.jsonl");
        let mut entries = VecDeque::new();
        match std::fs::read(&path) {
            Ok(data) => {
                // Skip damaged lines instead of losing the whole history.
                for line in data.split(|b| *b == b'\n') {
                    if let Ok(e) = serde_json::from_str::<HistoryEntry>(&String::from_utf8_lossy(line)) {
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
        Ok(Self { path: Some(path), limit, entries })
    }

    /// A history that is not written anywhere, for when the file cannot be read.
    pub fn in_memory(limit: usize) -> Self {
        Self { path: None, limit, entries: VecDeque::new() }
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
        let Some(path) = &self.path else { return Ok(()) };
        if let Some(parent) = path.parent() {
            create_private_dirs(parent)?;
        }
        let mut f = open_private_append(path)?;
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
        let Some(path) = &self.path else { return Ok(()) };
        let mut buf = String::new();
        for e in &self.entries {
            buf.push_str(&serde_json::to_string(e)?);
            buf.push('\n');
        }
        write_atomic(path, buf.as_bytes())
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
    /// The assistant's conversation about this tab. It may hold data.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub talk: Vec<SavedTurn>,
}

/// One exchange with the assistant, as kept in a session file.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SavedTurn {
    /// What the user asked for, as shown.
    pub asked: String,
    /// The message as it was sent.
    pub sent: String,
    pub answer: String,
    /// How it ended, when not simply done.
    pub note: String,
    pub failed: bool,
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
    /// Without the assistant's conversations: for a file the user saves
    /// elsewhere and may pass on.
    pub fn without_talk(mut self) -> Self {
        self.connections.iter_mut().flat_map(|c| &mut c.tabs).for_each(|t| t.talk.clear());
        self
    }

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
        // A file of an earlier version has no conversation; one is kept, and
        // left out of a copy to pass on.
        assert!(!std::fs::read_to_string(&path).unwrap().contains("talk"));
        let mut talked = s.clone();
        talked.connections[0].tabs[0].talk = vec![SavedTurn { asked: "why".into(), answer: "4242".into(), ..Default::default() }];
        talked.save(&path).unwrap();
        assert_eq!(SessionFile::load(&path).unwrap(), talked);
        assert_eq!(talked.without_talk(), s);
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

    #[test]
    fn history_with_bad_bytes_keeps_the_good_lines() {
        let dir = tempfile::tempdir().unwrap();
        let mut data = b"\xff\xfe broken\n".to_vec();
        data.extend_from_slice(serde_json::to_string(&entry("ok")).unwrap().as_bytes());
        std::fs::write(dir.path().join("history.jsonl"), data).unwrap();
        let h = History::load(dir.path(), 10).unwrap();
        assert_eq!(h.entries.len(), 1);
    }

    #[test]
    fn an_unreadable_profile_file_is_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("connections.json");
        std::fs::write(&path, "{ damaged").unwrap();
        let why = ProfileStore::load(dir.path()).unwrap_err();
        let mut s = ProfileStore::unreadable(dir.path(), why);
        s.upsert(ConnectionProfile::default());
        assert!(s.save().unwrap_err().to_string().contains("connections.json"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ damaged");
    }

    #[test]
    fn an_in_memory_history_writes_nothing() {
        let mut h = History::in_memory(10);
        h.push(entry("select 1")).unwrap();
        h.clear().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn data_files_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        private_dir(&data).unwrap();
        assert_eq!(mode(&data), 0o700);
        let file = data.join("a.json");
        write_atomic(&file, b"x").unwrap();
        assert_eq!(mode(&file), 0o600);
        let old = data.join("history.jsonl");
        std::fs::write(&old, "").unwrap();
        std::fs::set_permissions(&old, std::fs::Permissions::from_mode(0o644)).unwrap();
        History::load(&data, 10).unwrap().push(entry("select 1")).unwrap();
        assert_eq!(mode(&old), 0o600);
    }
}
