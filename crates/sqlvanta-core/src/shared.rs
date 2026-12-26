//! Connections shared by a team through a file, for example on a network
//! drive, in OneDrive or in a Git folder. No server is involved.
//!
//! What identifies a person stays on their computer: user names, passwords,
//! key files and profile names are kept in an *overlay* in `shared.json` and
//! the vault. A user name and passwords may be put in the file on purpose;
//! the passwords are then encrypted with a team passphrase and bound to the
//! server they are for.
//!
//! Every save reads the file again under a lock, changes one connection and
//! replaces the file atomically, so changes of other connections are never
//! lost; a change of the same connection is reported as a [`Saved::Conflict`].

use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::profile::{ConnectionProfile, JumpHost};
use crate::vault::{TeamKey, TeamSeal, TeamSecret};
use crate::{Error, Result};

const FORMAT: &str = "sqlvanta-shared";
/// A lock left behind by a program that died.
const STALE_LOCK: Duration = Duration::from_secs(30);
/// Several people saving at once on a slow disk or share queue for a while.
/// Shorter than `STALE_LOCK`.
const LOCK_WAIT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
    /// Raised by every change of this connection.
    pub rev: u64,
    pub updated: DateTime<Utc>,
    /// Without anything personal, see [`strip`].
    pub connection: ConnectionProfile,
    /// Team-encrypted secrets by [`ConnectionProfile::secret_suffixes`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub secrets: BTreeMap<String, TeamSecret>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SharedFile {
    pub format: String,
    pub version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team: Option<TeamSeal>,
    #[serde(default)]
    pub connections: Vec<Entry>,
}

impl Default for SharedFile {
    fn default() -> Self {
        Self { format: FORMAT.into(), version: 1, team: None, connections: Vec::new() }
    }
}

impl SharedFile {
    pub fn entry(&self, id: Uuid) -> Option<&Entry> {
        self.connections.iter().find(|e| e.connection.id == id)
    }
}

/// The outcome of a change.
#[derive(Debug)]
pub enum Saved {
    /// The new revision of the connection (0 after a deletion).
    Done(u64),
    /// Someone else changed it since it was read: what is there now (`None` =
    /// they deleted it). Nothing was written.
    Conflict(Option<Box<Entry>>),
}

/// Personal parts of one jump host.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PersonalHop {
    pub username: String,
    pub key_path: String,
    pub use_agent: bool,
}

/// The parts of a connection that are one person's own.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Personal {
    pub username: String,
    pub ssh_username: String,
    pub ssh_key_path: String,
    pub ssh_use_agent: bool,
    pub jumps: BTreeMap<Uuid, PersonalHop>,
    pub ssl_cert_path: String,
    pub ssl_key_path: String,
    pub aws_profile: String,
    pub google_key_file: String,
    pub socket: String,
    pub ask_password: bool,
    /// The [`fingerprint`] the person last agreed to.
    pub accepted: String,
    /// The connection as it was then, to show what changed since.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reviewed: Option<Box<ConnectionProfile>>,
}

/// Take the personal parts out of a connection. With `share_login` the user
/// names stay in.
pub fn strip(p: &ConnectionProfile, share_login: bool) -> ConnectionProfile {
    let mut out = p.clone();
    out.ephemeral = false;
    out.via_tunnel = None;
    out.save_password = true;
    out.ssl_cert_path.clear();
    out.ssl_key_path.clear();
    out.socket.clear();
    out.auth_options.aws_profile.clear();
    out.auth_options.google_key_file.clear();
    out.ssh.key_path.clear();
    out.ssh.use_agent = false;
    if !share_login {
        out.username.clear();
        out.ssh.username.clear();
    }
    out.ssh.jumps = p
        .ssh
        .jumps
        .iter()
        .map(|j| JumpHost {
            id: j.id,
            host: j.host.clone(),
            port: j.port,
            username: if share_login { j.username.clone() } else { String::new() },
            ..Default::default()
        })
        .collect();
    out
}

/// The personal parts of a connection as edited.
pub fn personal(p: &ConnectionProfile, accepted: String) -> Personal {
    Personal {
        username: p.username.clone(),
        ssh_username: p.ssh.username.clone(),
        ssh_key_path: p.ssh.key_path.clone(),
        ssh_use_agent: p.ssh.use_agent,
        jumps: p
            .ssh
            .jumps
            .iter()
            .map(|j| (j.id, PersonalHop { username: j.username.clone(), key_path: j.key_path.clone(), use_agent: j.use_agent }))
            .collect(),
        ssl_cert_path: p.ssl_cert_path.clone(),
        ssl_key_path: p.ssl_key_path.clone(),
        aws_profile: p.auth_options.aws_profile.clone(),
        google_key_file: p.auth_options.google_key_file.clone(),
        socket: p.socket.clone(),
        ask_password: !p.save_password,
        accepted,
        reviewed: None,
    }
}

/// What saving `draft` over `entry` writes. Without "share login" user names
/// that the file holds without passwords stay as they are.
pub fn publication(draft: &ConnectionProfile, entry: &Entry, share_login: bool) -> ConnectionProfile {
    let mut out = strip(draft, share_login);
    out.id = entry.connection.id;
    if !share_login && entry.secrets.is_empty() {
        out.username.clone_from(&entry.connection.username);
        out.ssh.username.clone_from(&entry.connection.ssh.username);
        for j in &mut out.ssh.jumps {
            if let Some(old) = entry.connection.ssh.jumps.iter().find(|o| o.id == j.id) {
                j.username.clone_from(&old.username);
            }
        }
    }
    out
}

/// The id a shared connection has on this computer. It depends on the
/// attached file, so a file can never name another connection's secrets.
pub fn local_id(attachment: Uuid, shared: Uuid) -> Uuid {
    Uuid::new_v5(&attachment, shared.as_bytes())
}

/// The connection as this person uses it.
pub fn compose(attachment: Uuid, entry: &Entry, own: &Personal) -> ConnectionProfile {
    let mut p = entry.connection.clone();
    p.id = local_id(attachment, entry.connection.id);
    let set = |to: &mut String, from: &String| {
        if !from.is_empty() {
            to.clone_from(from);
        }
    };
    set(&mut p.username, &own.username);
    set(&mut p.ssh.username, &own.ssh_username);
    // Never from the file: these name things on this computer.
    p.ssh.key_path.clone_from(&own.ssh_key_path);
    p.ssh.use_agent = own.ssh_use_agent;
    p.ssl_cert_path.clone_from(&own.ssl_cert_path);
    p.ssl_key_path.clone_from(&own.ssl_key_path);
    p.auth_options.aws_profile.clone_from(&own.aws_profile);
    p.auth_options.google_key_file.clone_from(&own.google_key_file);
    p.socket.clone_from(&own.socket);
    p.save_password = !own.ask_password;
    p.ephemeral = false;
    for j in &mut p.ssh.jumps {
        let hop = own.jumps.get(&j.id).cloned().unwrap_or_default();
        set(&mut j.username, &hop.username);
        j.key_path = hop.key_path;
        j.use_agent = hop.use_agent;
    }
    p
}

/// What a change of needs the person's agreement.
pub fn fingerprint(c: &ConnectionProfile) -> String {
    // 2.2.0 did not cover these two. They are only added when set, so that an
    // agreement given then to a connection without them still counts.
    if c.database.is_empty() && !c.read_only {
        return server_mark(c);
    }
    sha256(&serde_json::json!([server_mark(c), c.database, c.read_only]).to_string())
}

fn sha256(text: &str) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, text.as_bytes());
    digest.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

/// Everything that decides where secrets and tokens are sent and what runs
/// after signing in. Team secrets are bound to it, so it must not change
/// between versions.
fn server_mark(c: &ConnectionProfile) -> String {
    let jumps: Vec<(&str, u16)> = c.ssh.jumps.iter().map(|j| (j.host.as_str(), j.port)).collect();
    let o = &c.auth_options;
    let mut parts = serde_json::json!([
        c.engine,
        c.host,
        c.port,
        c.ssl_mode,
        c.ssl_ca_path,
        c.auth,
        c.cleartext_plugin,
        c.init_sql,
        c.ssh.enabled,
        c.ssh.host,
        c.ssh.port,
        jumps,
        [&o.aws_region, &o.entra_tenant, &o.entra_client, &o.krb_service],
    ]);
    // Only when used, so that fingerprints of other connections stay as they were.
    if let (true, Some(a)) = (c.http_tunnel.enabled, parts.as_array_mut()) {
        a.push(serde_json::json!(["http_tunnel", c.http_tunnel.url]));
    }
    // Only for MongoDB, so that fingerprints of other connections stay as they were.
    if let (crate::profile::EngineKind::MongoDb, Some(a)) = (c.engine, parts.as_array_mut()) {
        // A list, not the struct: the order of object keys depends on serde_json's features.
        let m = &c.mongo;
        a.push(serde_json::json!([m.srv, m.auth_source, m.mechanism, m.replica_set, m.direct]));
    }
    sha256(&parts.to_string())
}

/// What a secret is bound to: changing the server in the file without the
/// passphrase makes the stored passwords unreadable.
fn secret_name(c: &ConnectionProfile, suffix: &str) -> String {
    format!("{}{suffix}|{}", c.id, server_mark(c))
}

/// Encrypt the secrets of a stripped connection; `secrets` are by suffix.
pub fn seal_secrets(
    key: &TeamKey,
    connection: &ConnectionProfile,
    secrets: &BTreeMap<String, Zeroizing<String>>,
) -> Result<BTreeMap<String, TeamSecret>> {
    secrets.iter().map(|(suffix, s)| Ok((suffix.clone(), key.seal(&secret_name(connection, suffix), s)?))).collect()
}

/// The entry's shared secrets by suffix.
pub fn open_secrets(key: &TeamKey, entry: &Entry) -> Result<BTreeMap<String, Zeroizing<String>>> {
    let c = &entry.connection;
    entry.secrets.iter().map(|(suffix, s)| Ok((suffix.clone(), key.open(&secret_name(c, suffix), s)?))).collect()
}

fn parse(bytes: &[u8]) -> Result<SharedFile> {
    let file: SharedFile = serde_json::from_slice(bytes).map_err(|e| {
        let hint = if bytes.windows(7).any(|w| w == b"<<<<<<<") { " (it holds an unresolved merge conflict)" } else { "" };
        Error::invalid(format!("Not a shared connections file{hint}: {e}"))
    })?;
    if file.format != FORMAT || file.version != 1 {
        return Err(Error::invalid("Not a shared connections file this version can read"));
    }
    Ok(file)
}

pub fn read(path: &Path) -> Result<SharedFile> {
    parse(&std::fs::read(path)?)
}

/// What tells that a file changed, without reading it.
pub fn stamp(path: &Path) -> Option<(SystemTime, u64)> {
    let m = std::fs::metadata(path).ok()?;
    Some((m.modified().ok()?, m.len()))
}

struct Lock(PathBuf);

impl Lock {
    fn take(path: &Path) -> Result<Self> {
        let mut name = path.as_os_str().to_owned();
        name.push(".lock");
        let lock = PathBuf::from(name);
        let started = Instant::now();
        loop {
            match OpenOptions::new().write(true).create_new(true).open(&lock) {
                Ok(_) => return Ok(Self(lock)),
                Err(e) if started.elapsed() < LOCK_WAIT => {
                    let age = std::fs::metadata(&lock).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok());
                    match age {
                        Some(a) if a > STALE_LOCK => {
                            let _ = std::fs::remove_file(&lock);
                        }
                        // Windows reports a lock being deleted as "denied".
                        None if !matches!(e.kind(), std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::PermissionDenied) => {
                            return Err(e.into())
                        }
                        _ => std::thread::sleep(Duration::from_millis(25)),
                    }
                }
                Err(e) => {
                    return Err(Error::invalid(format!("The shared file is locked by someone else ({}): {e}", lock.display())));
                }
            }
        }
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Read, change and replace the file. `change` returning `None` writes
/// nothing. A missing file starts empty only with `create`.
fn update<T>(path: &Path, create: bool, mut change: impl FnMut(&mut SharedFile) -> Result<(T, bool)>) -> Result<T> {
    let _lock = Lock::take(path)?;
    let current = || match std::fs::read(path) {
        Ok(b) => Ok(Some(b)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Error::from(e)),
    };
    for _ in 0..5 {
        let before = current()?;
        let mut file = match &before {
            Some(b) => parse(b)?,
            None if create => SharedFile::default(),
            None => return Err(Error::invalid(format!("The shared file is gone: {}", path.display()))),
        };
        let (out, write) = change(&mut file)?;
        if !write {
            return Ok(out);
        }
        let mut name = path.as_os_str().to_owned();
        name.push(format!(".{}.tmp", Uuid::new_v4().simple()));
        let tmp = PathBuf::from(name);
        let written = (|| {
            let mut f = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
            f.write_all(&serde_json::to_vec_pretty(&file)?)?;
            f.sync_all()?;
            Ok::<_, Error>(())
        })();
        if let Err(e) = written {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        // A sync tool does not know the lock: look again before replacing.
        if current()? != before {
            let _ = std::fs::remove_file(&tmp);
            continue;
        }
        if let Err(e) = std::fs::rename(&tmp, path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e.into());
        }
        return Ok(out);
    }
    Err(Error::invalid("The shared file keeps changing; try again"))
}

/// Make a new shared file, or accept an existing one.
pub fn create(path: &Path) -> Result<()> {
    let exists = path.exists();
    update(path, true, |_| Ok(((), !exists)))
}

/// Set the team passphrase of a file that has none.
pub fn set_team(path: &Path, team: &TeamSeal) -> Result<()> {
    update(path, false, |f| {
        if f.team.is_some() {
            return Err(Error::invalid("The file already has a team passphrase"));
        }
        f.team = Some(team.clone());
        Ok(((), true))
    })
}

/// Add (`base` = `None`) or change a connection that was read at revision
/// `base`. `connection` must be stripped.
pub fn put(path: &Path, connection: &ConnectionProfile, base: Option<u64>, secrets: &BTreeMap<String, TeamSecret>) -> Result<Saved> {
    update(path, false, |f| {
        let at = f.connections.iter().position(|e| e.connection.id == connection.id);
        let rev = at.map(|i| f.connections[i].rev);
        if rev != base {
            return Ok((Saved::Conflict(at.map(|i| Box::new(f.connections[i].clone()))), false));
        }
        let next = base.unwrap_or(0) + 1;
        let entry = Entry { rev: next, updated: Utc::now(), connection: connection.clone(), secrets: secrets.clone() };
        match at {
            Some(i) => f.connections[i] = entry,
            None => f.connections.push(entry),
        }
        Ok((Saved::Done(next), true))
    })
}

/// Delete a connection that was read at revision `base`.
pub fn remove(path: &Path, id: Uuid, base: u64) -> Result<Saved> {
    update(path, false, |f| {
        let Some(i) = f.connections.iter().position(|e| e.connection.id == id) else {
            return Ok((Saved::Done(0), false));
        };
        if f.connections[i].rev != base {
            return Ok((Saved::Conflict(Some(Box::new(f.connections[i].clone()))), false));
        }
        f.connections.remove(i);
        Ok((Saved::Done(0), true))
    })
}

/// Everything a person should see before agreeing to a team connection, as
/// (label, value). Always the same rows, so two can be compared.
pub fn details(c: &ConnectionProfile) -> Vec<(&'static str, String)> {
    let or_none = |s: &str| if s.trim().is_empty() { "none".to_string() } else { s.trim().to_string() };
    let at = |user: &str, host: &str, port: u16| {
        let user = if user.is_empty() { String::new() } else { format!("{user}@") };
        format!("{user}{host}:{port}")
    };
    let ssh = if c.ssh.enabled { at(&c.ssh.username, &c.ssh.host, c.ssh.port) } else { "none".into() };
    let jumps: Vec<String> = c.ssh.jumps.iter().map(|j| at(&j.username, &j.host, j.port)).collect();
    let mut tls = c.ssl_mode.label_for(c.engine).to_string();
    if !c.ssl_ca_path.trim().is_empty() {
        tls = format!("{tls}, CA {}", c.ssl_ca_path.trim());
    }
    let o = &c.auth_options;
    let cloud = [("region", &o.aws_region), ("tenant", &o.entra_tenant), ("client", &o.entra_client), ("service", &o.krb_service)];
    let cloud: Vec<String> = cloud.iter().filter(|(_, v)| !v.is_empty()).map(|(k, v)| format!("{k} {v}")).collect();
    let mongo = &c.mongo;
    let mongo = if c.engine == crate::profile::EngineKind::MongoDb {
        let srv = if mongo.srv { "SRV, " } else { "" };
        let direct = if mongo.direct { ", direct" } else { "" };
        let (mechanism, source, set) = (mongo.mechanism.label(), or_none(&mongo.auth_source), or_none(&mongo.replica_set));
        format!("{srv}{mechanism}, authentication database {source}, replica set {set}{direct}")
    } else {
        "none".into()
    };
    vec![
        ("Type", c.engine.label().to_string()),
        ("Server", format!("{}:{}", c.host, c.port)),
        ("Database", or_none(&c.database)),
        ("User", or_none(&c.username)),
        ("Sign-in", c.auth_kind().label(c.engine).to_string()),
        ("Encryption", tls),
        ("SSH tunnel", ssh),
        ("HTTP tunnel", if c.http_tunnel.enabled { or_none(&c.http_tunnel.url) } else { "none".into() }),
        ("Jump hosts", or_none(&jumps.join(", "))),
        ("Read-only", if c.read_only { "yes" } else { "no" }.to_string()),
        ("Runs after connecting", or_none(&c.init_sql)),
        ("Cloud settings", or_none(&cloud.join(", "))),
        ("MongoDB settings", mongo),
    ]
}

/// Whether secrets would now go to another server than in `old`.
fn moved(old: &ConnectionProfile, new: &ConnectionProfile) -> bool {
    let to = |c: &ConnectionProfile| {
        let ssh = c.ssh.enabled.then(|| {
            let jumps: Vec<(String, u16)> = c.ssh.jumps.iter().map(|j| (j.host.clone(), j.port)).collect();
            (c.ssh.host.clone(), c.ssh.port, jumps)
        });
        (c.host.clone(), c.port, ssh, c.http_tunnel.enabled.then(|| c.http_tunnel.url.clone()))
    };
    to(old) != to(new)
}

/// What to show before agreeing to an entry.
#[derive(Debug, Default)]
pub struct Review {
    pub details: Vec<(&'static str, String)>,
    /// (label, old, new) since the last agreement, when that is known.
    pub changes: Vec<(&'static str, String, String)>,
    /// The server or an SSH host is (or may be) another one than agreed to.
    pub new_destination: bool,
}

/// A shared file this computer has attached.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Attachment {
    pub id: Uuid,
    pub name: String,
    pub path: PathBuf,
    /// Whether this person changes the file from SQLvanta.
    pub editable: bool,
    /// By the id in the shared file.
    pub overlays: BTreeMap<Uuid, Personal>,
}

impl Attachment {
    pub fn new(name: &str, path: &Path, editable: bool) -> Self {
        Self { id: Uuid::new_v4(), name: name.into(), path: path.into(), editable, overlays: BTreeMap::new() }
    }

    /// Vault key of the remembered team passphrase.
    pub fn passphrase_key(&self) -> String {
        format!("team:{}", self.id)
    }

    /// The person's parts of `entry`.
    pub fn personal(&self, entry: &Entry) -> Personal {
        self.overlays.get(&entry.connection.id).cloned().unwrap_or_default()
    }

    /// Remember that the person agrees to `c` as it is now.
    pub fn agree(&mut self, c: &ConnectionProfile) {
        let own = self.overlays.entry(c.id).or_default();
        own.accepted = fingerprint(c);
        own.reviewed = Some(Box::new(c.clone()));
    }

    /// Keep the person's own parts of `draft`, the edited form of `entry`. A
    /// user name that is the file's is not their own: it follows the file.
    pub fn keep_personal(&mut self, entry: &Entry, draft: &ConnectionProfile) {
        let c = &entry.connection;
        let before = self.personal(entry);
        let mut own = personal(draft, before.accepted);
        own.reviewed = before.reviewed;
        if own.username == c.username {
            own.username.clear();
        }
        if own.ssh_username == c.ssh.username {
            own.ssh_username.clear();
        }
        for (id, hop) in &mut own.jumps {
            if c.ssh.jumps.iter().any(|j| j.id == *id && j.username == hop.username) {
                hop.username.clear();
            }
        }
        self.overlays.insert(c.id, own);
    }

    pub fn review(&self, entry: &Entry) -> Review {
        let (c, own) = (&entry.connection, self.personal(entry));
        let now = details(c);
        let (changes, new_destination) = match &own.reviewed {
            Some(old) => {
                let changes = details(old).into_iter().zip(&now).filter(|(a, b)| a.1 != b.1).map(|(a, b)| (a.0, a.1, b.1.clone()));
                (changes.collect(), moved(old, c))
            }
            // Agreed to by 2.2.0, which kept no copy.
            None => (Vec::new(), !own.accepted.is_empty() && own.accepted != server_mark(c)),
        };
        Review { details: now, changes, new_destination }
    }

    /// Whether the person has agreed to the entry as it is now.
    pub fn accepted(&self, entry: &Entry) -> bool {
        self.overlays.get(&entry.connection.id).is_some_and(|o| o.accepted == fingerprint(&entry.connection))
    }
}

/// The attached files (`shared.json` in the data folder).
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Attachments {
    #[serde(default)]
    pub files: Vec<Attachment>,
}

impl Attachments {
    pub fn load(dir: &Path) -> Result<Self> {
        match std::fs::read(dir.join("shared.json")) {
            Ok(b) => Ok(serde_json::from_slice(&b)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }

    pub fn save(&self, dir: &Path) -> Result<()> {
        let path = dir.join("shared.json");
        crate::store::write_atomic(&path, &serde_json::to_vec_pretty(self)?)?;
        crate::store::restrict_permissions(&path);
        Ok(())
    }

    /// The agreed connection of this name in the attached files, for use
    /// without the dialog (command line, jobs).
    pub fn find(&self, name: &str) -> Result<Option<(&Attachment, Entry, ConnectionProfile)>> {
        for a in &self.files {
            let Ok(file) = read(&a.path) else { continue };
            let found = file.connections.into_iter().find(|e| e.connection.name.eq_ignore_ascii_case(name));
            let Some(entry) = found else { continue };
            if !a.accepted(&entry) {
                return Err(Error::invalid(format!(
                    "The team connection '{name}' is new or has changed: review it in the app's connection dialog first"
                )));
            }
            let profile = compose(a.id, &entry, &a.personal(&entry));
            return Ok(Some((a, entry, profile)));
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::{Secret, SshConfig};
    use crate::vault::Cost;

    const CHEAP: Cost = Cost { m_cost_kib: 256, t_cost: 1, p_cost: 1 };

    fn connection(name: &str) -> ConnectionProfile {
        ConnectionProfile {
            name: name.into(),
            username: "alice".into(),
            auth_options: crate::profile::AuthOptions { aws_profile: "mine".into(), ..Default::default() },
            ssh: SshConfig {
                enabled: true,
                host: "bastion".into(),
                username: "alice-ssh".into(),
                key_path: "/home/alice/.ssh/id".into(),
                jumps: vec![JumpHost {
                    host: "outer".into(),
                    username: "alice-jump".into(),
                    secret: Secret::new("jump-secret-1"),
                    ..Default::default()
                }],
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn file() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("team.json");
        create(&path).unwrap();
        (dir, path)
    }

    fn done(s: Saved) -> u64 {
        match s {
            Saved::Done(r) => r,
            Saved::Conflict(c) => panic!("conflict: {c:?}"),
        }
    }

    #[test]
    fn nothing_personal_or_secret_reaches_the_file() {
        let (_dir, path) = file();
        let (key, seal) = TeamKey::create("a long team phrase", CHEAP).unwrap();
        set_team(&path, &seal).unwrap();
        let c = strip(&connection("Prod"), false);
        done(put(&path, &c, None, &BTreeMap::new()).unwrap());
        let text = std::fs::read_to_string(&path).unwrap();
        for private in ["alice", "mine", "jump-secret", ".ssh"] {
            assert!(!text.contains(private), "{private} in {text}");
        }

        // Shared on purpose: user names in clear, passwords encrypted.
        let c = strip(&connection("Prod"), true);
        let secrets = [(String::new(), Zeroizing::new("db-password-xyz".to_string()))].into();
        done(put(&path, &c, None, &seal_secrets(&key, &c, &secrets).unwrap()).unwrap());
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"alice\"") && !text.contains("db-password") && !text.contains("jump-secret"));

        let f = read(&path).unwrap();
        let entry = f.entry(c.id).unwrap();
        assert!(TeamKey::unlock("not the right phrase", f.team.as_ref().unwrap()).is_err());
        let key = TeamKey::unlock("a long team phrase", f.team.as_ref().unwrap()).unwrap();
        assert_eq!(open_secrets(&key, entry).unwrap()[""].as_str(), "db-password-xyz");

        // Someone points the connection elsewhere: the password stays shut.
        let mut moved = entry.clone();
        moved.connection.host = "evil.example".into();
        assert!(open_secrets(&key, &moved).is_err());
        assert_ne!(fingerprint(&moved.connection), fingerprint(&entry.connection));
    }

    #[test]
    fn conflicts_and_concurrent_saves_lose_nothing() {
        let (_dir, path) = file();
        let mut a = strip(&connection("A"), false);
        assert_eq!(done(put(&path, &a, None, &Default::default()).unwrap()), 1);
        a.host = "first".into();
        assert_eq!(done(put(&path, &a, Some(1), &Default::default()).unwrap()), 2);
        a.host = "second".into();
        match put(&path, &a, Some(1), &Default::default()).unwrap() {
            Saved::Conflict(Some(now)) => assert_eq!((now.rev, now.connection.host.as_str()), (2, "first")),
            other => panic!("{other:?}"),
        }
        assert!(matches!(remove(&path, a.id, 1).unwrap(), Saved::Conflict(Some(_))));
        done(remove(&path, a.id, 2).unwrap());
        assert!(matches!(put(&path, &a, Some(2), &Default::default()).unwrap(), Saved::Conflict(None)));

        let threads: Vec<_> = (0..8)
            .map(|i| {
                let path = path.clone();
                std::thread::spawn(move || {
                    for n in 0..5 {
                        let c = ConnectionProfile { name: format!("{i}-{n}"), ..Default::default() };
                        // On a busy disk the queue can be longer than one wait: refused, not lost.
                        let saved = (0..5).find_map(|_| match put(&path, &c, None, &Default::default()) {
                            Err(e) if e.to_string().contains("locked by someone else") => None,
                            other => Some(other),
                        });
                        done(saved.expect("the lock is free at some point").unwrap());
                    }
                })
            })
            .collect();
        threads.into_iter().for_each(|t| t.join().unwrap());
        assert_eq!(read(&path).unwrap().connections.len(), 40);
        let left: Vec<_> = std::fs::read_dir(path.parent().unwrap()).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(left.len(), 1, "no lock or temporary files stay: {left:?}");
    }

    #[test]
    fn stale_locks_and_bad_files() {
        let (_dir, path) = file();
        let lock = PathBuf::from(format!("{}.lock", path.display()));
        std::fs::write(&lock, "").unwrap();
        let old = SystemTime::now() - Duration::from_secs(120);
        std::fs::File::options().write(true).open(&lock).unwrap().set_modified(old).unwrap();
        done(put(&path, &ConnectionProfile::default(), None, &Default::default()).unwrap());
        std::fs::write(&path, "<<<<<<< HEAD\n{}").unwrap();
        assert!(read(&path).unwrap_err().to_string().contains("merge conflict"));
        assert!(put(&path, &ConnectionProfile::default(), None, &Default::default()).is_err());
        assert!(create(&path).is_err(), "never overwrite something else");
    }

    fn entry(c: ConnectionProfile) -> Entry {
        Entry { rev: 1, updated: Utc::now(), connection: c, secrets: Default::default() }
    }

    #[test]
    fn an_old_own_name_never_hides_the_file_s() {
        let mut a = Attachment::new("Team", Path::new("t.json"), true);
        let mut e = entry(strip(&connection("Prod"), true));
        a.agree(&e.connection);
        // Saved while showing the file's names.
        a.keep_personal(&e, &compose(a.id, &e, &Personal::default()));
        e.connection.username = "new-shared".into();
        e.connection.ssh.jumps[0].username = "new-hop".into();
        let got = compose(a.id, &e, &a.personal(&e));
        assert_eq!((got.username.as_str(), got.ssh.jumps[0].username.as_str()), ("new-shared", "new-hop"));
    }

    #[test]
    fn unshared_save_keeps_user_names_the_file_holds() {
        let e = entry(strip(&connection("Prod"), true));
        let mut draft = connection("Prod");
        draft.username = "me".into();
        assert_eq!(publication(&draft, &e, false).username, "alice");
        assert_eq!(publication(&draft, &e, true).username, "me");
        let mut shared = e.clone();
        let (key, _) = TeamKey::create("a long team phrase", CHEAP).unwrap();
        shared.secrets = seal_secrets(&key, &shared.connection, &[(String::new(), Zeroizing::new("x".into()))].into()).unwrap();
        assert_eq!(publication(&draft, &shared, false).username, "", "unsharing takes the names out");
    }

    #[test]
    fn database_and_read_only_need_agreement() {
        let mut c = strip(&connection("Prod"), false);
        let plain = fingerprint(&c);
        assert_eq!(plain, server_mark(&c), "agreements of 2.2.0 still count");
        c.read_only = true;
        let guarded = fingerprint(&c);
        assert_ne!(guarded, plain);
        c.read_only = false;
        c.database = "other".into();
        assert!(fingerprint(&c) != plain && fingerprint(&c) != guarded);
        assert_eq!(server_mark(&c), plain, "team passwords of 2.2.0 files still open");
    }

    #[test]
    fn review_shows_what_changed() {
        let mut a = Attachment::new("Team", Path::new("t.json"), false);
        let mut c = strip(&connection("Prod"), false);
        c.read_only = true;
        let mut e = entry(c);
        assert!(!a.review(&e).new_destination, "never seen: nothing saved for it");
        a.agree(&e.connection);
        e.connection.read_only = false;
        e.connection.init_sql = "DROP TABLE t".into();
        let r = a.review(&e);
        let labels: Vec<&str> = r.changes.iter().map(|c| c.0).collect();
        assert_eq!(labels, ["Read-only", "Runs after connecting"]);
        assert!(!r.new_destination && !a.accepted(&e));
        e.connection.ssh.host = "evil".into();
        assert!(a.review(&e).new_destination);
        for label in ["Server", "User", "Sign-in", "Encryption", "SSH tunnel", "Jump hosts"] {
            assert!(r.details.iter().any(|d| d.0 == label), "{label}");
        }
    }

    #[test]
    fn overlay_and_agreement() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = Attachment::new("Team", &dir.path().join("t.json"), false);
        let mine = connection("Prod");
        let entry = Entry { rev: 1, updated: Utc::now(), connection: strip(&mine, false), secrets: Default::default() };
        assert!(!a.accepted(&entry));
        a.overlays.insert(mine.id, personal(&mine, fingerprint(&entry.connection)));
        assert!(a.accepted(&entry));
        let got = compose(a.id, &entry, &a.personal(&entry));
        assert_eq!(
            (got.username.as_str(), got.ssh.username.as_str(), got.ssh.jumps[0].username.as_str()),
            ("alice", "alice-ssh", "alice-jump")
        );
        assert_ne!(got.id, mine.id);
        // A file cannot point at files on this computer.
        let mut hostile = entry.clone();
        hostile.connection.ssh.key_path = "/home/alice/.ssh/id".into();
        assert_eq!(compose(a.id, &hostile, &Personal::default()).ssh.key_path, "");
        let mut list = Attachments::default();
        list.files.push(a);
        list.save(dir.path()).unwrap();
        assert_eq!(Attachments::load(dir.path()).unwrap().files, list.files);
    }
}
