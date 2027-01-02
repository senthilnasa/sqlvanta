//! Saved jobs: backup, data synchronization, schema synchronization, CSV /
//! JSON import and SQL report / maintenance queries. One file format for all,
//! run by the application or by `sqlvanta-cli job run`.
//!
//! Jobs live in `<data dir>/jobs/<name>.sqljob` (JSON); the outcome of the
//! last run is kept beside each file in `<name>.sqljob.state`. A job file
//! holds no password: see [`resolve`].

pub mod os;
pub mod run;
pub mod secret;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Local, Utc};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::backup::DumpOptions;
use crate::compare::schema::SchemaCompareOptions;
use crate::compare::sync::SyncJob;
use crate::io::import::{FileOptions, ImportOptions};
use crate::mail::MailSettings;
use crate::profile::{profiles_from_env, ConnectionProfile};
use crate::schedule::{job_slug, next_scheduled, Schedule};
use crate::shared::{self, Attachment, Attachments, Entry};
use crate::store::{write_atomic, ProfileStore};
use crate::vault::{self, TeamKey, Vault};
use crate::{Error, Result};

pub const EXTENSION: &str = "sqljob";

/// Extensions of files that something runs or reads as settings.
const UNSAFE_EXTENSIONS: &[&str] = &[
    "ps1", "psm1", "bat", "cmd", "sh", "bash", "zsh", "fish", "profile", "py", "vbs", "js", "jse", "wsf", "php", "rb", "pl", "lnk", "hta",
    "exe", "dll", "scr", "com", "reg", "service", "plist", "desktop", "conf", "cfg", "ini", "toml", "yaml", "yml", "json", "xml",
];

/// A job file may come from someone else and names files that a run writes
/// to, so it must not reach a shell profile or a settings file.
fn check_output_file(what: &str, file: &str) -> Result<()> {
    let file = file.trim();
    if file.is_empty() {
        return Ok(());
    }
    let name = Path::new(file).file_name().and_then(|n| n.to_str()).unwrap_or("");
    let ext = Path::new(name).extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    // Windows drops a trailing dot, and `:` there names a stream of the file before it.
    let refused = file.chars().any(char::is_control)
        || name.starts_with('.')
        || name.ends_with(['.', ' '])
        || ext.is_empty()
        || ext.contains(':')
        || UNSAFE_EXTENSIONS.contains(&ext.as_str());
    if refused {
        return Err(Error::invalid(format!(
            "The {what} '{file}' is refused. Give it a name that does not start with a dot and ends in an extension such as .log or \
             .sql, not one that is run or read as settings (.ps1, .sh, .bat, .ini, .json and the like)"
        )));
    }
    Ok(())
}

/// A server (and database) a job works on.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Endpoint {
    /// Name of a saved (or environment) connection, or a URL without password.
    pub connection: String,
    pub database: String,
    /// Environment variable holding the password (optional).
    pub password_env: String,
}

impl Endpoint {
    pub fn new(connection: impl Into<String>, database: impl Into<String>) -> Self {
        Self { connection: connection.into(), database: database.into(), password_env: String::new() }
    }
}

/// Which databases a backup job takes. The "all" choices are evaluated at
/// run time, so new databases are picked up.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DbSelect {
    /// Every database except the read-only system schemas.
    All,
    /// All but `mysql` (and the read-only system schemas).
    #[default]
    AllUser,
    Named(Vec<String>),
}

impl DbSelect {
    /// The databases to dump out of those on the server.
    pub fn pick(&self, on_server: &[String]) -> Vec<String> {
        let skip = |d: &str| {
            let d = d.to_ascii_lowercase();
            matches!(d.as_str(), "information_schema" | "performance_schema" | "sys") || (*self == DbSelect::AllUser && d == "mysql")
        };
        match self {
            DbSelect::Named(list) => list.clone(),
            _ => on_server.iter().filter(|d| !skip(d)).cloned().collect(),
        }
    }

    pub fn describe(&self) -> String {
        match self {
            DbSelect::All => "All databases".into(),
            DbSelect::AllUser => "All user data".into(),
            DbSelect::Named(l) => l.join(", "),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BackupTask {
    /// `database` is not used; see `databases`.
    pub source: Endpoint,
    pub databases: DbSelect,
    /// `databases` inside is not used.
    pub options: DumpOptions,
    pub output_dir: PathBuf,
    /// Number of newest timestamped backups to keep; `0` keeps everything.
    pub keep_last: usize,
}

impl Default for BackupTask {
    fn default() -> Self {
        Self {
            source: Endpoint::default(),
            databases: DbSelect::default(),
            options: DumpOptions { timestamp: true, ..Default::default() },
            output_dir: PathBuf::new(),
            keep_last: 7,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DataSyncTask {
    pub source: Endpoint,
    pub target: Endpoint,
    /// Tables, conditions and options. `source` and `target` above replace
    /// the ends in here.
    pub sync: SyncJob,
}

impl Default for DataSyncTask {
    fn default() -> Self {
        let sync = SyncJob { all_tables: true, ..Default::default() };
        Self { source: Endpoint::default(), target: Endpoint::default(), sync }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SchemaSyncTask {
    pub source: Endpoint,
    pub target: Endpoint,
    pub options: SchemaCompareOptions,
    pub include_drops: bool,
    pub apply: bool,
    pub script_file: String,
}

impl Default for SchemaSyncTask {
    fn default() -> Self {
        Self {
            source: Endpoint::default(),
            target: Endpoint::default(),
            options: SchemaCompareOptions::default(),
            include_drops: false,
            apply: true,
            script_file: String::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ImportTask {
    pub target: Endpoint,
    pub table: String,
    pub file: String,
    /// Empty the table first.
    pub truncate: bool,
    /// How the file is read.
    pub source: FileOptions,
    /// `(file column, table column)`. Empty = matched by name.
    pub mapping: Vec<(usize, String)>,
    pub options: ImportOptions,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct QueryTask {
    pub source: Endpoint,
    /// Queries, separated by `;`. Ignored when `file` is set.
    pub sql: String,
    /// Read the queries from this file at run time.
    pub file: String,
    /// Put the results into the mail as HTML.
    pub html: bool,
    /// Attach the results as CSV files.
    pub csv: bool,
    pub include_query: bool,
    pub include_messages: bool,
    /// Rows per result set that go into the mail.
    pub row_limit: usize,
}

impl Default for QueryTask {
    fn default() -> Self {
        Self {
            source: Endpoint::default(),
            sql: String::new(),
            file: String::new(),
            html: true,
            csv: false,
            include_query: true,
            include_messages: true,
            row_limit: 1000,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Task {
    Backup(Box<BackupTask>),
    DataSync(Box<DataSyncTask>),
    SchemaSync(Box<SchemaSyncTask>),
    Import(Box<ImportTask>),
    Query(Box<QueryTask>),
}

impl Task {
    pub fn label(&self) -> &'static str {
        match self {
            Task::Backup(_) => "Backup",
            Task::DataSync(_) => "Data synchronization",
            Task::SchemaSync(_) => "Schema synchronization",
            Task::Import(_) => "Import",
            Task::Query(_) => "SQL report",
        }
    }

    pub fn endpoints(&self) -> Vec<&Endpoint> {
        match self {
            Task::Backup(t) => vec![&t.source],
            Task::DataSync(t) => vec![&t.source, &t.target],
            Task::SchemaSync(t) => vec![&t.source, &t.target],
            Task::Import(t) => vec![&t.target],
            Task::Query(t) => vec![&t.source],
        }
    }
}

/// Who starts a scheduled job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunBy {
    /// SQLvanta, while it is open.
    #[default]
    App,
    /// Windows Task Scheduler or cron.
    System,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Job {
    pub name: String,
    pub task: Task,
    #[serde(default)]
    pub schedule: Option<Schedule>,
    #[serde(default)]
    pub run_by: RunBy,
    #[serde(default = "yes")]
    pub enabled: bool,
    /// Stop at the first error instead of going on.
    #[serde(default = "yes")]
    pub abort_on_error: bool,
    /// Empty = `<data dir>/logs/jobs/<name>.log`.
    #[serde(default)]
    pub log_file: String,
    #[serde(default)]
    pub mail: MailSettings,
    #[serde(default = "Utc::now")]
    pub created_at: DateTime<Utc>,
}

fn yes() -> bool {
    true
}

impl Job {
    pub fn new(name: impl Into<String>, task: Task) -> Self {
        Self {
            name: name.into(),
            task,
            schedule: None,
            run_by: RunBy::App,
            enabled: true,
            abort_on_error: true,
            log_file: String::new(),
            mail: MailSettings::default(),
            created_at: Utc::now(),
        }
    }

    pub fn log_path(&self, data_dir: &Path) -> PathBuf {
        if self.log_file.trim().is_empty() {
            self.default_log_path(data_dir)
        } else {
            PathBuf::from(self.log_file.trim())
        }
    }

    /// The log in the data directory, whatever the job file says.
    fn default_log_path(&self, data_dir: &Path) -> PathBuf {
        data_dir.join("logs").join("jobs").join(format!("{}.log", job_slug(&self.name)))
    }

    /// When the application should start the job next.
    pub fn next_due(&self, state: &JobState) -> Option<DateTime<Local>> {
        let reference = state.last_run.unwrap_or(self.created_at).with_timezone(&Local);
        self.schedule.map(|s| next_scheduled(&s, reference))
    }

    pub fn validate(&self) -> Result<()> {
        let err = |m: &str| Err(Error::invalid(m));
        if self.name.trim().is_empty() {
            return err("A job needs a name");
        }
        if self.name.chars().any(char::is_control) {
            return err("A job name cannot hold line breaks or other control characters");
        }
        check_output_file("log file", &self.log_file)?;
        if let Some(s) = &self.schedule {
            s.validate()?;
        }
        for e in self.task.endpoints() {
            if e.connection.trim().is_empty() {
                return err("Choose a connection");
            }
            if e.connection.contains("://") && ConnectionProfile::from_url("job", &e.connection)?.1.is_some() {
                return err("A job file must not contain a password: remove it from the URL");
            }
        }
        let need_db = |e: &Endpoint| if e.database.trim().is_empty() { err("Choose a database") } else { Ok(()) };
        match &self.task {
            Task::Backup(t) => {
                if matches!(&t.databases, DbSelect::Named(l) if l.is_empty()) {
                    return err("Select at least one database to back up");
                }
                if t.output_dir.as_os_str().is_empty() {
                    return err("Choose an output folder");
                }
                let names = match &t.databases {
                    DbSelect::Named(l) => l.clone(),
                    _ => vec!["any".into(), "other".into()],
                };
                DumpOptions { databases: names, ..t.options.clone() }.validate()?;
            }
            Task::DataSync(t) => {
                need_db(&t.source)?;
                need_db(&t.target)?;
                if t.sync.tables.is_empty() && !t.sync.all_tables {
                    return err("Choose the tables to synchronize");
                }
            }
            Task::SchemaSync(t) => {
                need_db(&t.source)?;
                need_db(&t.target)?;
                check_output_file("script file", &t.script_file)?;
            }
            Task::Import(t) => {
                need_db(&t.target)?;
                if t.table.trim().is_empty() || t.file.trim().is_empty() {
                    return err("Choose a table and a file to import");
                }
            }
            Task::Query(t) => {
                if t.sql.trim().is_empty() && t.file.trim().is_empty() {
                    return err("Type the queries or choose a file");
                }
            }
        }
        Ok(())
    }
}

/// Outcome of the last run.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct JobState {
    pub last_run: Option<DateTime<Utc>>,
    pub ok: bool,
    pub last_status: String,
}

fn state_path(job_file: &Path) -> PathBuf {
    let mut p = job_file.as_os_str().to_owned();
    p.push(".state");
    PathBuf::from(p)
}

pub fn load_state(job_file: &Path) -> JobState {
    std::fs::read_to_string(state_path(job_file)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

pub fn save_state(job_file: &Path, state: &JobState) -> Result<()> {
    write_atomic(&state_path(job_file), &serde_json::to_vec_pretty(state)?)
}

pub fn load(path: &Path) -> Result<Job> {
    let text = std::fs::read_to_string(path).map_err(|e| Error::invalid(format!("Cannot read {}: {e}", path.display())))?;
    serde_json::from_str(&text).map_err(|e| Error::invalid(format!("{} is not a job file: {e}", path.display())))
}

pub fn save(path: &Path, job: &Job) -> Result<()> {
    job.validate()?;
    write_atomic(path, &serde_json::to_vec_pretty(job)?)
}

pub fn jobs_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("jobs")
}

/// A saved job and where it is.
#[derive(Debug, Clone)]
pub struct Saved {
    pub path: PathBuf,
    pub job: Job,
    pub state: JobState,
}

/// The jobs of the data directory, by name. Unreadable files are reported.
pub fn list(data_dir: &Path) -> Result<(Vec<Saved>, Vec<String>)> {
    let mut jobs = Vec::new();
    let mut problems = Vec::new();
    if let Err(e) = migrate_schedules(data_dir) {
        problems.push(format!("Old schedules were not converted: {e}"));
    }
    let entries = match std::fs::read_dir(jobs_dir(data_dir)) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((jobs, problems)),
        Err(e) => return Err(e.into()),
    };
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_some_and(|e| e == EXTENSION) {
            match load(&path) {
                Ok(job) => jobs.push(Saved { state: load_state(&path), path, job }),
                Err(e) => problems.push(e.to_string()),
            }
        }
    }
    jobs.sort_by_key(|j| j.job.name.to_lowercase());
    Ok((jobs, problems))
}

/// Save a new job, or an edited one over `existing`. Returns its file.
pub fn store(data_dir: &Path, job: &Job, existing: Option<&Path>) -> Result<PathBuf> {
    let path = match existing {
        Some(p) => p.to_path_buf(),
        None => {
            let path = jobs_dir(data_dir).join(format!("{}.{EXTENSION}", job_slug(&job.name)));
            if path.exists() {
                return Err(Error::invalid(format!("A job called '{}' exists already", job.name)));
            }
            path
        }
    };
    save(&path, job)?;
    Ok(path)
}

pub fn delete(path: &Path) -> Result<()> {
    std::fs::remove_file(path)?;
    let _ = std::fs::remove_file(state_path(path));
    Ok(())
}

/// A job file given by path, or the name of a saved job.
pub fn find(data_dir: &Path, file_or_name: &str) -> Result<PathBuf> {
    let p = PathBuf::from(file_or_name);
    if p.is_file() {
        return Ok(p);
    }
    let (jobs, _) = list(data_dir)?;
    jobs.into_iter()
        .find(|j| j.job.name.eq_ignore_ascii_case(file_or_name))
        .map(|j| j.path)
        .ok_or_else(|| Error::invalid(format!("No job file or saved job called '{file_or_name}'")))
}

/// Convert the backup schedules of earlier versions (`schedules.json`).
fn migrate_schedules(data_dir: &Path) -> Result<()> {
    #[derive(Deserialize)]
    struct Old {
        name: String,
        profile_id: uuid::Uuid,
        databases: Vec<String>,
        output_dir: PathBuf,
        schedule: Schedule,
        keep_last: usize,
        enabled: bool,
        #[serde(default)]
        compress: bool,
        last_run: Option<DateTime<Utc>>,
        last_status: Option<String>,
    }
    #[derive(Deserialize)]
    struct OldFile {
        #[serde(default)]
        jobs: Vec<Old>,
    }
    let file = data_dir.join("schedules.json");
    let Ok(text) = std::fs::read_to_string(&file) else { return Ok(()) };
    let old: OldFile = serde_json::from_str(&text)?;
    let profiles = ProfileStore::load(data_dir)?;
    for o in old.jobs {
        let connection = profiles.get(o.profile_id).map(|p| p.name.clone()).unwrap_or_else(|| o.profile_id.to_string());
        let task = BackupTask {
            source: Endpoint::new(connection, ""),
            databases: DbSelect::Named(o.databases),
            options: DumpOptions { gzip: o.compress, timestamp: true, ..Default::default() },
            output_dir: o.output_dir,
            keep_last: o.keep_last,
        };
        let mut job = Job::new(o.name, Task::Backup(Box::new(task)));
        job.schedule = Some(o.schedule);
        job.enabled = o.enabled;
        let mut path = jobs_dir(data_dir).join(format!("{}.{EXTENSION}", job_slug(&job.name)));
        let mut n = 2;
        while path.exists() {
            path = jobs_dir(data_dir).join(format!("{}-{n}.{EXTENSION}", job_slug(&job.name)));
            n += 1;
        }
        write_atomic(&path, &serde_json::to_vec_pretty(&job)?)?;
        let last_status = o.last_status.unwrap_or_default();
        save_state(&path, &JobState { last_run: o.last_run, ok: !last_status.starts_with("Failed"), last_status })?;
    }
    std::fs::rename(&file, data_dir.join("schedules.json.migrated"))?;
    Ok(())
}

/// The profile and passwords of an endpoint.
pub struct Resolved {
    pub profile: ConnectionProfile,
    pub password: Option<Zeroizing<String>>,
    pub ssh: Option<Zeroizing<String>>,
}

/// Key of a database password in the credential store.
pub fn secret_key(profile: &ConnectionProfile) -> String {
    format!("db:{}", profile.id)
}

/// The profile a connection name (or URL) stands for, and the password that
/// came with its environment definition.
pub fn profile(data_dir: &Path, connection: &str) -> Result<(ConnectionProfile, Option<String>)> {
    if connection.contains("://") {
        return ConnectionProfile::from_url("job", connection).map(|(mut p, pw)| {
            p.id = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_URL, connection.as_bytes());
            (p, pw)
        });
    }
    if let Some(found) = profiles_from_env().into_iter().find(|(p, _)| p.name.eq_ignore_ascii_case(connection)) {
        return Ok(found);
    }
    let own = ProfileStore::load(data_dir)?.profiles.into_iter().find(|p| p.name.eq_ignore_ascii_case(connection));
    if let Some(p) = own {
        return Ok((p, None));
    }
    // A team connection, once the person has agreed to it in the app.
    let team = Attachments::load(data_dir)?.find(connection)?.map(|(_, _, p)| (p, None));
    team.ok_or_else(|| Error::invalid(format!("There is no saved connection called '{connection}'")))
}

/// The attached team file and entry that the connection `id` comes from.
fn team_entry(data_dir: &Path, id: uuid::Uuid) -> Option<(Attachment, shared::SharedFile, Entry)> {
    Attachments::load(data_dir).ok()?.files.into_iter().find_map(|a| {
        let file = shared::read(&a.path).ok()?;
        let entry = file.connections.iter().find(|e| shared::local_id(a.id, e.connection.id) == id && a.accepted(e))?.clone();
        Some((a, file, entry))
    })
}

/// The passwords a team file shares for connection `id`, by secret suffix.
/// They open with the team passphrase the person remembered in the vault.
fn team_secrets(data_dir: &Path, id: uuid::Uuid, vault: &Vault) -> BTreeMap<String, Zeroizing<String>> {
    let open = || {
        let (a, file, entry) = team_entry(data_dir, id).filter(|(_, _, e)| !e.secrets.is_empty())?;
        let phrase = vault.get(&a.passphrase_key()).ok().flatten()?;
        let key = TeamKey::unlock(&phrase, file.team.as_ref()?).ok()?;
        shared::open_secrets(&key, &entry).ok()
    };
    open().unwrap_or_default()
}

/// Refuse a scheduled job on a team connection whose password could not be had
/// without somebody there to type it.
pub fn check_unattended(data_dir: &Path, job: &Job) -> Result<()> {
    if job.schedule.is_none() {
        return Ok(());
    }
    for e in job.task.endpoints() {
        // Anything else unknown is left to the run to report, as before.
        let (p, _) = match profile(data_dir, &e.connection) {
            Ok(found) => found,
            Err(_) => {
                Attachments::load(data_dir)?.find(&e.connection)?;
                continue;
            }
        };
        if team_entry(data_dir, p.id).is_none() || !p.needs_password() || !e.password_env.trim().is_empty() {
            continue;
        }
        if resolve(data_dir, e)?.password.is_none() {
            return Err(Error::invalid(format!(
                "The password of the team connection '{}' is not stored for unattended runs. Under \"Unattended passwords\", \
                 save it in the credential store or name an environment variable that holds it, then save the job again.",
                p.name
            )));
        }
    }
    Ok(())
}

/// A job file may come from someone else and also names the server the value
/// is sent to, so it must not be able to ask for the vault's master password.
pub fn check_password_env(name: &str) -> Result<()> {
    if name.trim().eq_ignore_ascii_case("SQLVANTA_MASTER_PASSWORD") {
        return Err(Error::invalid(
            "A job cannot use SQLVANTA_MASTER_PASSWORD as a password variable: it opens your vault and must not be sent \
             to a server. Put the password in a variable of its own",
        ));
    }
    Ok(())
}

/// Copy the passwords of `profile` from the open vault to the credential
/// store, so that it can be used unattended. False when the vault has none.
pub fn store_secrets(data_dir: &Path, profile: &ConnectionProfile, vault: &Vault) -> Result<bool> {
    let id = profile.id.to_string();
    let theirs = team_secrets(data_dir, profile.id, vault);
    let find =
        |key: &str| -> Result<Option<Zeroizing<String>>> { Ok(vault.get(key)?.or_else(|| theirs.get(key.strip_prefix(&id)?).cloned())) };
    let password = find(&id)?;
    if let Some(p) = &password {
        secret::set(&secret_key(profile), p)?;
    }
    if profile.tunnelled() {
        if let Some(s) = find(&format!("{id}{}", profile.tunnel_suffix()))? {
            secret::set(&profile.tunnel_store_key(), &s)?;
        }
        for j in &profile.ssh.jumps {
            let key = format!("{id}:ssh:{}", j.id);
            if let Some(s) = find(&key)? {
                secret::set(&format!("ssh:{key}"), &s)?;
            }
        }
    }
    Ok(password.is_some())
}

/// Remove what [`store_secrets`] saved.
pub fn forget_secrets(profile: &ConnectionProfile) -> Result<()> {
    secret::delete(&secret_key(profile))?;
    if profile.tunnelled() {
        secret::delete(&profile.tunnel_store_key())?;
        for j in &profile.ssh.jumps {
            secret::delete(&format!("ssh:{}:ssh:{}", profile.id, j.id))?;
        }
    }
    Ok(())
}

/// Everything needed to connect without asking: the password comes from the
/// endpoint's environment variable, the operating system's credential store,
/// the connection's environment definition, `SQLVANTA_PASSWORD`, or the vault
/// opened with `SQLVANTA_MASTER_PASSWORD`, in that order.
pub fn resolve(data_dir: &Path, endpoint: &Endpoint) -> Result<Resolved> {
    let (mut profile, env_pw) = profile(data_dir, &endpoint.connection)?;
    let vault = match std::env::var("SQLVANTA_MASTER_PASSWORD") {
        Ok(m) if vault::exists(data_dir) => Some(Vault::unlock(data_dir, &Zeroizing::new(m))?),
        _ => None,
    };
    let theirs = vault.as_ref().map(|v| team_secrets(data_dir, profile.id, v)).unwrap_or_default();
    // The person's own vault entry, then what their team shares.
    let id = profile.id.to_string();
    let from_vault = |key: String| {
        let own = vault.as_ref().and_then(|v| v.get(&key).ok().flatten());
        own.or_else(|| theirs.get(key.strip_prefix(&id)?).cloned())
    };
    let named = endpoint.password_env.trim();
    let password = if !named.is_empty() {
        check_password_env(named)?;
        let v = std::env::var(named).map_err(|_| Error::invalid(format!("The environment variable {named} is not set")))?;
        Some(Zeroizing::new(v))
    } else {
        // A machine without a credential store can still use the others.
        secret::get(&secret_key(&profile))
            .ok()
            .flatten()
            .or_else(|| env_pw.map(Zeroizing::new))
            .or_else(|| std::env::var("SQLVANTA_PASSWORD").ok().map(Zeroizing::new))
            .or_else(|| from_vault(profile.id.to_string()))
    };
    let ssh = if profile.tunnelled() {
        secret::get(&profile.tunnel_store_key()).ok().flatten().or_else(|| from_vault(format!("{}{}", profile.id, profile.tunnel_suffix())))
    } else {
        None
    };
    let id = profile.id;
    profile.load_jump_secrets(id, |key| secret::get(&format!("ssh:{key}")).ok().flatten().or_else(|| from_vault(key.to_string())));
    Ok(Resolved { profile, password, ssh })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn backup_job(dir: &Path) -> Job {
        let task = BackupTask { source: Endpoint::new("Local", ""), output_dir: dir.into(), ..Default::default() };
        Job::new("Nightly Shop", Task::Backup(Box::new(task)))
    }

    #[test]
    fn store_list_delete() {
        let dir = tempfile::tempdir().unwrap();
        let job = backup_job(dir.path());
        let path = store(dir.path(), &job, None).unwrap();
        assert!(path.ends_with("nightly-shop.sqljob"), "{path:?}");
        assert!(store(dir.path(), &job, None).is_err(), "names are unique");
        save_state(&path, &JobState { last_run: Some(Utc::now()), ok: true, last_status: "OK".into() }).unwrap();
        let (jobs, problems) = list(dir.path()).unwrap();
        assert!(problems.is_empty());
        assert_eq!(jobs[0].job, job);
        assert!(jobs[0].state.ok);
        assert_eq!(find(dir.path(), "nightly shop").unwrap(), path);
        delete(&path).unwrap();
        assert!(list(dir.path()).unwrap().0.is_empty());
    }

    /// Only where a test can count on a credential store.
    #[cfg(windows)]
    #[test]
    fn passwords_of_the_vault_are_stored_and_forgotten() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = ConnectionProfile { id: uuid::Uuid::new_v4(), ..Default::default() };
        p.ssh.enabled = true;
        let mut vault = Vault::create(dir.path(), "a master password", crate::vault::Cost::default()).unwrap();
        assert!(!store_secrets(dir.path(), &p, &vault).unwrap());
        vault.set(&p.id.to_string(), "one").unwrap();
        vault.set(&format!("{}:ssh", p.id), "two").unwrap();
        assert!(store_secrets(dir.path(), &p, &vault).unwrap());
        let stored = || [secret_key(&p), p.tunnel_store_key()].map(|k| secret::get(&k).unwrap().map(|s| s.to_string()));
        let found = stored();
        forget_secrets(&p).unwrap();
        assert_eq!(found, [Some("one".to_string()), Some("two".to_string())]);
        assert_eq!(stored(), [None, None]);
        assert!(vault.contains(&p.id.to_string()));
    }

    #[test]
    fn a_job_file_holds_no_password() {
        let dir = tempfile::tempdir().unwrap();
        let mut job = backup_job(dir.path());
        let Task::Backup(t) = &mut job.task else { unreachable!() };
        t.source.connection = "mysql://root:secret@localhost".into();
        assert!(store(dir.path(), &job, None).is_err());
    }

    #[test]
    fn all_databases_pick_up_new_ones() {
        let on: Vec<String> = ["information_schema", "mysql", "performance_schema", "shop", "sys"].map(String::from).into();
        assert_eq!(DbSelect::AllUser.pick(&on), ["shop"]);
        assert_eq!(DbSelect::All.pick(&on), ["mysql", "shop"]);
    }

    #[test]
    fn old_schedules_become_jobs() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("schedules.json"),
            r#"{"jobs":[{"id":"6f1f3a52-9f2e-4a57-9f6e-2a9f1c3b7d10","name":"Old one","profile_id":"6f1f3a52-9f2e-4a57-9f6e-2a9f1c3b7d11",
            "databases":["shop"],"output_dir":"out","schedule":{"Daily":{"hour":2,"minute":0}},"keep_last":3,"enabled":true,
            "compress":true,"last_run":null,"last_status":null}]}"#,
        )
        .unwrap();
        let (jobs, problems) = list(dir.path()).unwrap();
        assert!(problems.is_empty(), "{problems:?}");
        let Task::Backup(t) = &jobs[0].job.task else { panic!() };
        assert!(t.options.gzip && !t.options.drop_database);
        assert_eq!(t.keep_last, 3);
        assert!(!dir.path().join("schedules.json").exists());
    }

    #[test]
    fn a_job_cannot_name_the_master_password() {
        let dir = tempfile::tempdir().unwrap();
        for named in ["SQLVANTA_MASTER_PASSWORD", " sqlvanta_master_password "] {
            let endpoint = Endpoint { password_env: named.into(), ..Endpoint::new("mysql://root@127.0.0.1:1", "") };
            let err = resolve(dir.path(), &endpoint).err().expect("refused").to_string();
            assert!(err.contains("cannot use SQLVANTA_MASTER_PASSWORD"), "{err}");
            let mail = MailSettings { user: "u".into(), password_env: named.into(), ..Default::default() };
            let err = run::mail_password(&mail).unwrap_err().to_string();
            assert!(err.contains("cannot use SQLVANTA_MASTER_PASSWORD"), "{err}");
        }
    }

    #[test]
    fn a_job_cannot_write_to_files_that_are_run() {
        let dir = tempfile::tempdir().unwrap();
        for bad in [
            "C:/Users/me/Documents/profile.PS1",
            "/home/me/.bashrc",
            "/home/me/.hidden.log",
            "/home/me/.ssh/authorized_keys",
            "x.ps1.",
            "x.ps1::$DATA",
            "settings.json",
            "a\nb.log",
        ] {
            let mut job = backup_job(dir.path());
            job.log_file = bad.into();
            let e = job.validate().unwrap_err().to_string();
            assert!(e.contains("log file"), "{bad}: {e}");
            let at = Endpoint::new("Local", "shop");
            let task = SchemaSyncTask { source: at.clone(), target: at, script_file: bad.into(), ..Default::default() };
            let e = Job::new("sync", Task::SchemaSync(Box::new(task))).validate().unwrap_err().to_string();
            assert!(e.contains("script file"), "{bad}: {e}");
        }
        for good in ["", "nightly.log", "out/nightly.txt", "C:/logs/run.2024.LOG", "changes.sql"] {
            let mut job = backup_job(dir.path());
            job.log_file = good.into();
            job.validate().unwrap_or_else(|e| panic!("{good}: {e}"));
        }
        let mut job = backup_job(dir.path());
        job.name = "x\nrm -rf ~".into();
        assert!(job.validate().is_err());
    }
}
