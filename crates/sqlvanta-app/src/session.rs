//! What is open (connections, query tabs and their text), kept in
//! `session.json` so that closing or a crash loses nothing. It never holds
//! passwords.

use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, Instant};

use sqlvanta_core::profile::ConnectionProfile;
use sqlvanta_core::store::{SavedConnection, SessionFile};
use uuid::Uuid;

const EVERY: Duration = Duration::from_secs(5);

pub struct Keeper {
    /// The saved session has been restored (or there was nothing to do), so
    /// writing over it is safe.
    pub started: bool,
    /// Connections of the restored session that are not connected yet. They
    /// stay in the file, and get their tabs back when connected.
    pub pending: Vec<SavedConnection>,
    /// Second connections of a saved profile: their id to the profile's.
    pub clone_of: HashMap<Uuid, Uuid>,
    written: Option<SessionFile>,
    checked: Instant,
}

impl Default for Keeper {
    fn default() -> Self {
        Self { started: false, pending: Vec::new(), clone_of: HashMap::new(), written: None, checked: Instant::now() }
    }
}

impl Keeper {
    /// The id of the saved profile behind a connection.
    pub fn origin(&self, id: Uuid) -> Uuid {
        self.clone_of.get(&id).copied().unwrap_or(id)
    }

    /// The open connections followed by those still waiting.
    pub fn file(&self, mut open: Vec<SavedConnection>, current: usize) -> SessionFile {
        open.extend(self.pending.iter().cloned());
        SessionFile { connections: open, current }
    }

    /// The saved tabs for a connection that has just been made.
    pub fn take_pending(&mut self, id: Uuid, name: &str) -> Option<SavedConnection> {
        let origin = self.origin(id);
        let same = |c: &SavedConnection| c.profile == origin;
        let i = self
            .pending
            .iter()
            .position(|c| same(c) && c.name == name)
            .or_else(|| self.pending.iter().position(same))
            .or_else(|| self.pending.iter().position(|c| c.name == name))?;
        Some(self.pending.remove(i))
    }

    /// True every few seconds, when it is time to look for changes.
    pub fn due(&mut self) -> bool {
        let due = self.started && self.checked.elapsed() >= EVERY;
        if due {
            self.checked = Instant::now();
        }
        due
    }

    /// Write `file` when it differs from what was written last.
    pub fn write(&mut self, path: &Path, file: SessionFile) {
        if self.written.as_ref() == Some(&file) {
            return;
        }
        match file.save(path) {
            Ok(()) => self.written = Some(file),
            Err(e) => tracing::warn!("cannot save the session: {e}"),
        }
    }
}

/// The profile a saved connection belongs to, by id or else by name.
pub fn profile_for<'a>(saved: &SavedConnection, profiles: &'a [ConnectionProfile]) -> Option<&'a ConnectionProfile> {
    profiles.iter().find(|p| p.id == saved.profile).or_else(|| profiles.iter().find(|p| p.name == saved.name))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn saved(profile: Uuid, name: &str) -> SavedConnection {
        SavedConnection { profile, name: name.into(), ..Default::default() }
    }

    #[test]
    fn waiting_connections_stay_in_the_file_until_connected() {
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        let mut k = Keeper { pending: vec![saved(a, "one"), saved(a, "one (2)")], ..Default::default() };
        assert_eq!(k.file(vec![saved(b, "other")], 0).connections.len(), 3);
        let clone = Uuid::new_v4();
        k.clone_of.insert(clone, a);
        assert_eq!(k.take_pending(clone, "one (2)").unwrap().name, "one (2)");
        assert_eq!(k.take_pending(a, "one").unwrap().name, "one");
        assert!(k.take_pending(a, "one").is_none());
    }

    #[test]
    fn nothing_is_written_before_the_session_was_restored() {
        let mut k = Keeper::default();
        k.checked -= EVERY * 2;
        assert!(!k.due());
        k.started = true;
        assert!(k.due());
        assert!(!k.due());
    }
}
