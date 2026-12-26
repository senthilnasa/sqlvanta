//! Team connections in the desktop app: the attached shared files, kept up to
//! date in the background, and the window that manages them.

use crate::i18n::tr;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use egui::RichText;
use sqlvanta_core::jobs::secret;
use sqlvanta_core::profile::ConnectionProfile;
use sqlvanta_core::shared::{self, Attachment, Attachments, Entry, Saved, SharedFile};
use sqlvanta_core::vault::{Cost, TeamKey, Vault};
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::runtime::{self, Task};
use crate::theme;
use crate::toast::Toasts;

/// How often the files are looked at. Network drives send no reliable change
/// notices, so this asks.
const POLL: Duration = Duration::from_secs(3);

/// Secrets by vault-key suffix.
pub type Secrets = BTreeMap<String, Zeroizing<String>>;

/// The team connection the dialog shows.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TeamRef {
    pub attachment: Uuid,
    pub shared: Uuid,
    /// The revision the dialog's draft started from.
    pub rev: u64,
}

#[derive(Default)]
struct FileState {
    stamp: Option<(SystemTime, u64)>,
    file: Option<SharedFile>,
    error: Option<String>,
    key: Option<TeamKey>,
}

type Stamp = Option<(SystemTime, u64)>;
type Loaded = (Uuid, Stamp, Result<SharedFile, String>);

/// What a background job on a shared file brought back.
enum Done {
    Saved { what: TeamRef, result: Result<Saved, String> },
    Deleted { name: String, result: Result<Saved, String> },
    Attached { attachment: Attachment, result: Result<(), String> },
    Unlocked { attachment: Uuid, result: Result<TeamKey, String>, remember: Option<Zeroizing<String>> },
    Added { name: String, result: Result<Saved, String> },
}

#[derive(Default)]
struct Form {
    name: String,
    path: String,
    editable: bool,
    passphrase: HashMap<Uuid, Zeroizing<String>>,
    remember: bool,
    share_login: bool,
    confirm_detach: Option<Uuid>,
    error: Option<String>,
}

/// What the dialog has to react to.
pub enum Event {
    /// The shown connection was saved as this revision.
    Saved(u64),
    /// Someone else changed it first.
    Conflict,
    Deleted,
}

pub struct TeamHub {
    dir: PathBuf,
    pub list: Attachments,
    state: HashMap<Uuid, FileState>,
    poll: Task<Vec<Loaded>>,
    polled: Option<Instant>,
    job: Task<Done>,
    pub window: bool,
    form: Form,
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> sqlvanta_core::Result<T> + Send + 'static) -> Result<T, String> {
    tokio::task::spawn_blocking(f).await.map_err(|e| e.to_string())?.map_err(|e| e.to_string())
}

impl Default for TeamHub {
    fn default() -> Self {
        let dir = sqlvanta_core::config::data_dir().unwrap_or_default();
        let list = Attachments::load(&dir).unwrap_or_else(|e| {
            tracing::warn!("cannot read the attached team files: {e}");
            Attachments::default()
        });
        Self {
            dir,
            list,
            state: HashMap::new(),
            poll: Task::idle(),
            polled: None,
            job: Task::idle(),
            window: false,
            form: Form { remember: true, ..Default::default() },
        }
    }
}

impl TeamHub {
    pub fn busy(&self) -> bool {
        self.job.is_running()
    }

    /// Forget keys and secrets (the vault was locked).
    pub fn lock(&mut self) {
        self.state.values_mut().for_each(|s| s.key = None);
        self.form.passphrase.clear();
        self.window = false;
    }

    /// Read changed files in the background.
    pub fn refresh(&mut self, ctx: &egui::Context) {
        if let Some(loaded) = self.poll.take() {
            for (id, stamp, result) in loaded {
                let s = self.state.entry(id).or_default();
                s.stamp = stamp;
                match result {
                    // The last good copy stays when the file cannot be read.
                    Ok(file) => (s.file, s.error) = (Some(file), None),
                    Err(e) => s.error = Some(e),
                }
            }
        }
        if self.list.files.is_empty() {
            return;
        }
        ctx.request_repaint_after(POLL);
        if self.poll.is_running() || self.polled.is_some_and(|t| t.elapsed() < POLL) {
            return;
        }
        self.polled = Some(Instant::now());
        let wanted: Vec<(Uuid, PathBuf, Stamp)> = self
            .list
            .files
            .iter()
            .map(|a| {
                let s = self.state.get(&a.id);
                (a.id, a.path.clone(), s.filter(|s| s.error.is_none()).and_then(|s| s.stamp))
            })
            .collect();
        self.poll = runtime::spawn(ctx, async move {
            tokio::task::spawn_blocking(move || {
                wanted
                    .into_iter()
                    .filter_map(|(id, path, known)| {
                        let stamp = shared::stamp(&path);
                        (stamp.is_none() || stamp != known).then(|| (id, stamp, shared::read(&path).map_err(|e| e.to_string())))
                    })
                    .collect()
            })
            .await
            .unwrap_or_default()
        });
    }

    fn reload(&mut self) {
        self.polled = None;
        self.state.values_mut().for_each(|s| s.stamp = None);
    }

    pub fn attachment(&self, id: Uuid) -> Option<&Attachment> {
        self.list.files.iter().find(|a| a.id == id)
    }

    pub fn entry(&self, r: TeamRef) -> Option<&Entry> {
        self.state.get(&r.attachment)?.file.as_ref()?.entry(r.shared)
    }

    pub fn error_of(&self, attachment: Uuid) -> Option<&str> {
        self.state.get(&attachment)?.error.as_deref()
    }

    /// The connections of one attached file, as this person uses them.
    pub fn connections(&self, a: &Attachment) -> Vec<(TeamRef, ConnectionProfile)> {
        let Some(file) = self.state.get(&a.id).and_then(|s| s.file.as_ref()) else { return Vec::new() };
        file.connections
            .iter()
            .map(|e| {
                let r = TeamRef { attachment: a.id, shared: e.connection.id, rev: e.rev };
                (r, shared::compose(a.id, e, &a.personal(e)))
            })
            .collect()
    }

    /// The team connection with this id on this computer.
    pub fn find(&self, local: Uuid) -> Option<TeamRef> {
        self.list.files.iter().flat_map(|a| self.connections(a)).find(|(_, p)| p.id == local).map(|(r, _)| r)
    }

    pub fn accepted(&self, r: TeamRef) -> bool {
        match (self.attachment(r.attachment), self.entry(r)) {
            (Some(a), Some(e)) => a.accepted(e),
            _ => false,
        }
    }

    pub fn accept(&mut self, r: TeamRef) {
        let Some(c) = self.entry(r).map(|e| e.connection.clone()) else { return };
        if let Some(a) = self.list.files.iter_mut().find(|a| a.id == r.attachment) {
            a.agree(&c);
        }
        self.save_list();
    }

    fn save_list(&self) {
        if let Err(e) = self.list.save(&self.dir) {
            tracing::warn!("cannot save the attached team files: {e}");
        }
    }

    /// Whether the file has a team passphrase, and whether it is open.
    fn lock_state(&self, attachment: Uuid) -> (bool, bool) {
        let s = self.state.get(&attachment);
        let team = s.and_then(|s| s.file.as_ref()).and_then(|f| f.team.as_ref());
        let open = s.and_then(|s| s.key.as_ref()).zip(team).is_some_and(|(k, t)| k.fits(t));
        (team.is_some(), open)
    }

    pub fn unlocked(&self, attachment: Uuid) -> bool {
        self.lock_state(attachment).1
    }

    /// Open the team passphrase with the one remembered in the vault.
    pub fn open_remembered(&mut self, ctx: &egui::Context, vault: Option<&Vault>) {
        if self.job.is_running() {
            return;
        }
        for a in &self.list.files {
            let (has, open) = self.lock_state(a.id);
            if !has || open || self.form.passphrase.contains_key(&a.id) {
                continue;
            }
            let Some(phrase) = vault.and_then(|v| v.get(&a.passphrase_key()).ok().flatten()) else { continue };
            // Tried once: a changed passphrase is asked for in the window.
            self.form.passphrase.insert(a.id, Zeroizing::new(String::new()));
            self.unlock(ctx, a.id, phrase, false);
            return;
        }
    }

    fn unlock(&mut self, ctx: &egui::Context, attachment: Uuid, phrase: Zeroizing<String>, remember: bool) {
        let Some(team) = self.state.get(&attachment).and_then(|s| s.file.as_ref()).and_then(|f| f.team.clone()) else { return };
        self.job = runtime::spawn(ctx, async move {
            let p = phrase.clone();
            let result = blocking(move || TeamKey::unlock(&p, &team)).await;
            Done::Unlocked { attachment, result, remember: remember.then_some(phrase) }
        });
    }

    /// The secrets the file holds for a connection, if they can be opened.
    pub fn secrets(&self, r: TeamRef) -> Secrets {
        let key = self.state.get(&r.attachment).and_then(|s| s.key.as_ref());
        match (key, self.entry(r)) {
            (Some(k), Some(e)) if self.accepted(r) => shared::open_secrets(k, e).unwrap_or_default(),
            _ => Secrets::new(),
        }
    }

    /// The shared secrets as they are in the file, agreed to or not: for the
    /// one who saves the connection and keeps them.
    pub fn file_secrets(&self, r: TeamRef) -> Result<Secrets, String> {
        let Some(e) = self.entry(r).filter(|e| !e.secrets.is_empty()) else { return Ok(Secrets::new()) };
        let key = self.state.get(&r.attachment).and_then(|s| s.key.as_ref());
        let key = key.ok_or(tr("Open the team passphrase (Team…) first"))?;
        shared::open_secrets(key, e).map_err(|e| e.to_string())
    }

    /// Keep the person's own parts of the shown connection.
    pub fn save_personal(&mut self, r: TeamRef, draft: &ConnectionProfile) {
        let Some(entry) = self.entry(r).cloned() else { return };
        if let Some(a) = self.list.files.iter_mut().find(|a| a.id == r.attachment) {
            a.keep_personal(&entry, draft);
        }
        self.save_list();
    }

    /// Whether the draft differs from the file in what everyone sees.
    pub fn differs(&self, r: TeamRef, draft: &ConnectionProfile, share_login: bool) -> bool {
        let Some(e) = self.entry(r) else { return false };
        let new = serde_json::to_value(shared::publication(draft, e, share_login)).ok();
        let old = serde_json::to_value(&e.connection).ok();
        new != old || (!share_login && shares_login(e))
    }

    /// Write the draft to the file. `secrets` are the draft's, by suffix.
    pub fn publish(
        &mut self,
        ctx: &egui::Context,
        r: TeamRef,
        draft: &ConnectionProfile,
        secrets: Secrets,
        share_login: bool,
    ) -> Result<(), String> {
        let a = self.attachment(r.attachment).ok_or(tr("The team file is no longer attached"))?;
        if !a.editable {
            return Err(tr("This team file is attached read-only").into());
        }
        let path = a.path.clone();
        let entry = self.entry(r).ok_or(tr("The connection is no longer in the team file"))?;
        let connection = shared::publication(draft, entry, share_login);
        let key = if share_login {
            let (has, open) = self.lock_state(r.attachment);
            if !has || !open {
                return Err(tr("Open the team passphrase (Team…) before sharing a password").into());
            }
            self.state.get(&r.attachment).and_then(|s| s.key.clone())
        } else {
            None
        };
        let base = Some(r.rev);
        // The person who wrote it agrees to it.
        if let Some(a) = self.list.files.iter_mut().find(|a| a.id == r.attachment) {
            a.agree(&connection);
        }
        self.save_list();
        self.job = runtime::spawn(ctx, async move {
            let result = blocking(move || {
                let sealed = match &key {
                    Some(k) => shared::seal_secrets(k, &connection, &secrets)?,
                    None => Default::default(),
                };
                shared::put(&path, &connection, base, &sealed)
            })
            .await;
            Done::Saved { what: r, result }
        });
        Ok(())
    }

    pub fn delete(&mut self, ctx: &egui::Context, r: TeamRef, name: &str) {
        let Some(path) = self.attachment(r.attachment).filter(|a| a.editable).map(|a| a.path.clone()) else { return };
        let name = name.to_string();
        self.job =
            runtime::spawn(
                ctx,
                async move { Done::Deleted { name, result: blocking(move || shared::remove(&path, r.shared, r.rev)).await } },
            );
    }

    /// Finish background jobs. The answer concerns the shown connection.
    pub fn finish(&mut self, vault: Option<&mut Vault>, toasts: &mut Toasts) -> Option<Event> {
        let done = self.job.take()?;
        self.reload();
        match done {
            Done::Saved { what, result } => match result {
                Ok(Saved::Done(rev)) => {
                    // Show the new revision at once, without waiting for a poll.
                    if let Some(path) = self.attachment(what.attachment).map(|a| a.path.clone()) {
                        if let Ok(f) = shared::read(&path) {
                            self.state.entry(what.attachment).or_default().file = Some(f);
                        }
                    }
                    toasts.success(tr("Saved to the team file"));
                    return Some(Event::Saved(rev));
                }
                Ok(Saved::Conflict(_)) => return Some(Event::Conflict),
                Err(e) => toasts.error(tr!("Cannot save to the team file: {e}", e = e)),
            },
            Done::Deleted { name, result } => match result {
                Ok(Saved::Done(_)) => {
                    toasts.success(tr!("Deleted “{name}” from the team file", name = name));
                    return Some(Event::Deleted);
                }
                Ok(Saved::Conflict(_)) => return Some(Event::Conflict),
                Err(e) => toasts.error(tr!("Cannot delete from the team file: {e}", e = e)),
            },
            Done::Attached { attachment, result } => match result {
                Ok(()) => {
                    toasts.success(tr!("Attached “{name}”", name = attachment.name));
                    self.list.files.push(attachment);
                    self.save_list();
                    (self.form.name, self.form.path, self.form.error) = (String::new(), String::new(), None);
                }
                Err(e) => self.form.error = Some(e),
            },
            Done::Added { name, result } => match result {
                Ok(Saved::Done(_)) => toasts.success(tr!("Added “{name}” to the team file", name = name)),
                Ok(Saved::Conflict(_)) => toasts.error(tr!("“{name}” is already in the team file", name = name)),
                Err(e) => toasts.error(tr!("Cannot add “{name}”: {e}", name = name, e = e)),
            },
            Done::Unlocked { attachment, result, remember } => match result {
                Ok(key) => {
                    let name = self.attachment(attachment).map(Attachment::passphrase_key);
                    if let (Some(phrase), Some(v), Some(name)) = (remember, vault, name) {
                        if let Err(e) = v.set(&name, &phrase) {
                            toasts.error(tr!("Cannot remember the passphrase: {e}", e = e));
                        }
                    }
                    self.state.entry(attachment).or_default().key = Some(key);
                    self.form.error = None;
                }
                Err(e) => self.form.error = Some(e),
            },
        }
        None
    }

    fn attach(&mut self, ctx: &egui::Context, create: bool) {
        let path = PathBuf::from(self.form.path.trim());
        if path.as_os_str().is_empty() || !path.is_absolute() {
            self.form.error = Some(tr("Give the full path of the file").into());
            return;
        }
        if self.list.files.iter().any(|a| a.path == path) {
            self.form.error = Some(tr("This file is already attached").into());
            return;
        }
        let name = match self.form.name.trim() {
            "" => path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default(),
            n => n.to_string(),
        };
        let attachment = Attachment::new(&name, &path, self.form.editable || create);
        self.job = runtime::spawn(ctx, async move {
            let result = blocking(move || if create { shared::create(&path) } else { shared::read(&path).map(|_| ()) }).await;
            Done::Attached { attachment, result }
        });
    }

    fn detach(&mut self, id: Uuid, vault: Option<&mut Vault>) {
        // The person's passwords for these connections go with it.
        if let (Some(v), Some(a)) = (vault, self.attachment(id)) {
            for (_, p) in self.connections(a) {
                forget_secrets(&p, v, secret::delete);
            }
            let _ = v.remove(&a.passphrase_key());
        }
        self.list.files.retain(|a| a.id != id);
        self.state.remove(&id);
        self.save_list();
    }

    /// Set a new file's team passphrase.
    fn set_passphrase(&mut self, ctx: &egui::Context, attachment: Uuid, phrase: Zeroizing<String>) {
        let Some(path) = self.attachment(attachment).map(|a| a.path.clone()) else { return };
        let remember = self.form.remember;
        self.job = runtime::spawn(ctx, async move {
            let p = phrase.clone();
            let result = blocking(move || {
                let (key, seal) = TeamKey::create(&p, Cost::default())?;
                shared::set_team(&path, &seal)?;
                Ok(key)
            })
            .await;
            Done::Unlocked { attachment, result, remember: remember.then_some(phrase) }
        });
    }

    /// Copy a personal connection into a team file.
    fn add(&mut self, ctx: &egui::Context, attachment: Uuid, profile: &ConnectionProfile, secrets: Secrets) {
        let Some(path) = self.attachment(attachment).map(|a| a.path.clone()) else { return };
        let share_login = self.form.share_login;
        let key = self.state.get(&attachment).and_then(|s| s.key.clone()).filter(|_| share_login && self.unlocked(attachment));
        if share_login && key.is_none() {
            self.form.error = Some(tr("Set or open the team passphrase first").into());
            return;
        }
        let connection = shared::strip(profile, share_login);
        // Keep this person's own parts for the new team connection.
        if let Some(a) = self.list.files.iter_mut().find(|a| a.id == attachment) {
            a.agree(&connection);
            let entry = Entry { rev: 0, updated: Default::default(), connection: connection.clone(), secrets: Default::default() };
            a.keep_personal(&entry, profile);
        }
        self.save_list();
        let name = connection.name.clone();
        self.job = runtime::spawn(ctx, async move {
            let result = blocking(move || {
                let sealed = match &key {
                    Some(k) => shared::seal_secrets(k, &connection, &secrets)?,
                    None => Default::default(),
                };
                shared::put(&path, &connection, None, &sealed)
            })
            .await;
            Done::Added { name, result }
        });
    }

    /// The "Team connections" window. `selected` is the personal connection
    /// that can be copied into a file, with its secrets.
    pub fn window(&mut self, ctx: &egui::Context, vault: Option<&mut Vault>, selected: Option<(&ConnectionProfile, Secrets)>) {
        if !self.window {
            return;
        }
        let mut open = true;
        let screen = ctx.content_rect();
        egui::Window::new(tr("Team connections"))
            .id(egui::Id::unique("team"))
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .order(egui::Order::Foreground)
            .fixed_pos(screen.center() - egui::vec2(270.0, 230.0))
            .show(ctx, |ui| {
                ui.set_width(520.0);
                let note = tr("Connections in a file your team can reach (a network drive, OneDrive, a Git folder). \
                            User names, passwords and key files stay your own unless you share them.");
                ui.label(RichText::new(note).small().color(theme::muted(ui)));
                egui::ScrollArea::vertical().max_height(250.0).show(ui, |ui| self.files_ui(ui, vault, selected.as_ref()));
                ui.separator();
                ui.label(RichText::new(tr("Attach a file")).strong());
                egui::Grid::new("attach").num_columns(2).show(ui, |ui| {
                    ui.label(tr("Name"));
                    ui.add(egui::TextEdit::singleline(&mut self.form.name).hint_text(tr("e.g. Operations")).desired_width(300.0));
                    ui.end_row();
                    ui.label(tr("File"));
                    ui.horizontal(|ui| {
                        ui.add(egui::TextEdit::singleline(&mut self.form.path).hint_text(tr("full path")).desired_width(300.0));
                        if ui.button("…").clicked() {
                            if let Some(p) = rfd::FileDialog::new().add_filter(tr("Shared connections"), &["json"]).pick_file() {
                                self.form.path = p.display().to_string();
                            }
                        }
                    });
                    ui.end_row();
                });
                ui.checkbox(&mut self.form.editable, tr("I change connections in this file (otherwise read-only)"));
                ui.horizontal(|ui| {
                    let free = !self.job.is_running();
                    if ui.add_enabled(free, egui::Button::new(tr("Attach"))).clicked() {
                        self.attach(ui.ctx(), false);
                    }
                    if ui.add_enabled(free, egui::Button::new(tr("Create new file"))).clicked() {
                        self.attach(ui.ctx(), true);
                    }
                    if self.job.is_running() {
                        ui.spinner();
                    }
                });
                if let Some(e) = &self.form.error {
                    ui.colored_label(theme::danger(), e);
                }
            });
        self.window = open;
    }

    fn files_ui(&mut self, ui: &mut egui::Ui, mut vault: Option<&mut Vault>, selected: Option<&(&ConnectionProfile, Secrets)>) {
        if self.list.files.is_empty() {
            ui.label(tr("No team file is attached yet."));
        }
        let files: Vec<(Uuid, String, PathBuf, bool)> =
            self.list.files.iter().map(|a| (a.id, a.name.clone(), a.path.clone(), a.editable)).collect();
        for (id, name, path, editable) in files {
            ui.push_id(id, |ui| {
                ui.separator();
                let count = self.state.get(&id).and_then(|s| s.file.as_ref()).map(|f| f.connections.len());
                ui.horizontal(|ui| {
                    ui.label(RichText::new(format!("👥 {name}")).strong());
                    if let Some(n) = count {
                        ui.label(RichText::new(trn!("{n} connection(s)", "{n} connection(s)", n, n = n)).color(theme::muted(ui)));
                    }
                });
                ui.label(RichText::new(display(&path)).small().color(theme::muted(ui)));
                if let Some(e) = self.error_of(id) {
                    ui.colored_label(theme::danger(), e.to_string());
                }
                let mut on = editable;
                if ui.checkbox(&mut on, tr("Edit from this computer")).changed() {
                    if let Some(a) = self.list.files.iter_mut().find(|a| a.id == id) {
                        a.editable = on;
                    }
                    self.save_list();
                }
                self.passphrase_ui(ui, id, editable);
                ui.horizontal(|ui| {
                    if self.form.confirm_detach == Some(id) {
                        ui.label(tr("Detach? Your saved passwords for it are removed; the file stays."));
                        if ui.button(RichText::new(tr("Detach")).color(theme::danger())).clicked() {
                            self.detach(id, vault.as_deref_mut());
                            self.form.confirm_detach = None;
                        }
                        if ui.button(tr("Keep")).clicked() {
                            self.form.confirm_detach = None;
                        }
                        return;
                    }
                    if ui.button(tr("Detach…")).clicked() {
                        self.form.confirm_detach = Some(id);
                    }
                    if let (true, Some((p, secrets))) = (editable, selected) {
                        let free = !self.job.is_running() && count.is_some();
                        if ui.add_enabled(free, egui::Button::new(tr!("Add “{name}”", name = p.name))).clicked() {
                            self.add(ui.ctx(), id, p, secrets.clone());
                        }
                        ui.checkbox(&mut self.form.share_login, tr("with user name and password"));
                    }
                });
            });
        }
    }

    fn passphrase_ui(&mut self, ui: &mut egui::Ui, id: Uuid, editable: bool) {
        let (has, open) = self.lock_state(id);
        if open {
            ui.colored_label(theme::success(), tr("Shared passwords are open"));
            return;
        }
        if !has && !editable {
            return;
        }
        let mut go = None;
        ui.horizontal(|ui| {
            ui.label(if has { tr("Team passphrase") } else { tr("New team passphrase") });
            let phrase = self.form.passphrase.entry(id).or_default();
            ui.add(egui::TextEdit::singleline(&mut **phrase).password(true).desired_width(160.0)).on_hover_text(if has {
                tr("Opens the shared passwords")
            } else {
                tr("12 characters or more; only needed to share passwords")
            });
            ui.checkbox(&mut self.form.remember, tr("Remember"));
            let ready = !phrase.is_empty() && !self.job.is_running();
            if ui.add_enabled(ready, egui::Button::new(if has { tr("Open") } else { tr("Set") })).clicked() {
                go = Some(phrase.clone());
            }
        });
        if let Some(phrase) = go {
            if has {
                let remember = self.form.remember;
                self.unlock(ui.ctx(), id, phrase, remember);
            } else {
                self.set_passphrase(ui.ctx(), id, phrase);
            }
        }
    }
}

/// Whether the file holds a login secret for a connection.
pub fn shares_login(e: &Entry) -> bool {
    !e.secrets.is_empty()
}

/// What saving `draft` would put into, or take out of, the shared login of
/// `entry`; the person is asked before. `secrets` are the draft's, `shared`
/// the file's as opened (empty while the passphrase is closed).
pub fn login_changes(entry: &Entry, draft: &ConnectionProfile, share_login: bool, secrets: &Secrets, shared: &Secrets) -> Vec<String> {
    let (old, new) = (&entry.connection, shared::publication(draft, entry, share_login));
    let hop = |id: &str| {
        let at = new.ssh.jumps.iter().position(|j| j.id.to_string() == id);
        at.map_or_else(|| tr("a removed jump host").to_string(), |i| tr!("jump host {i}", i = i + 1))
    };
    let what = |suffix: &str| match suffix {
        "" => tr("the database password").to_string(),
        ":ssh" => tr("the SSH password or key passphrase").to_string(),
        other => tr!("the password of {trim_start_matches}", trim_start_matches = hop(other.trim_start_matches(":ssh:"))),
    };
    let mut out = Vec::new();
    let mut name = |label: String, was: &str, now: &str| match (was, now) {
        _ if was == now => {}
        ("", _) => out.push(tr!("Adds {label} “{now}”", label = label, now = now)),
        (_, "") => out.push(tr!("Removes {label} “{was}”", label = label, was = was)),
        _ => out.push(tr!("Replaces {label} “{was}” with “{now}”", label = label, was = was, now = now)),
    };
    name(tr("the user name").into(), &old.username, &new.username);
    name(tr("the SSH user name").into(), &old.ssh.username, &new.ssh.username);
    for j in &new.ssh.jumps {
        let was = old.ssh.jumps.iter().find(|o| o.id == j.id).map_or("", |o| o.username.as_str());
        name(tr!("the user name of {host}", host = hop(&j.id.to_string())), was, &j.username);
    }
    if !share_login {
        if shares_login(entry) {
            out.push(tr("Removes the shared passwords").into());
        }
        return out;
    }
    for (suffix, s) in secrets {
        match shared.get(suffix) {
            Some(old) if old == s => {}
            Some(_) => out.push(tr!("Replaces {what} with yours", what = what(suffix))),
            None => out.push(tr!("Shares {what}", what = what(suffix))),
        }
    }
    out.extend(shared.keys().filter(|k| !secrets.contains_key(*k)).map(|k| tr!("Removes {what}", what = what(k))));
    out
}

/// What to do with the person's own vault entry of a team connection.
#[derive(Debug, PartialEq)]
pub enum Own {
    Set,
    Remove,
    Leave,
}

/// `mine` is what the dialog holds, `theirs` what the file holds. Connecting
/// never drops an entry only because its field is empty.
pub fn own_entry(mine: Option<&str>, theirs: Option<&str>, save_password: bool, connecting: bool) -> Own {
    match mine {
        _ if !save_password => Own::Remove,
        // The file's own password is not copied, so that a change by the team
        // reaches this computer.
        Some(m) if theirs == Some(m) => Own::Remove,
        Some(_) => Own::Set,
        None if connecting => Own::Leave,
        None => Own::Remove,
    }
}

/// Drop everything saved for a connection: the vault's entries and those of the
/// operating system's credential store.
pub fn forget_secrets(p: &ConnectionProfile, vault: &mut Vault, delete: impl Fn(&str) -> sqlvanta_core::Result<()>) {
    // The HTTP tunnel's key is saved too, though it is never shared.
    for suffix in p.secret_suffixes().into_iter().chain([":http".to_string()]) {
        if let Err(e) = vault.remove(&format!("{}{suffix}", p.id)) {
            tracing::warn!("cannot remove a saved password: {e}");
        }
    }
    forget_stored(p, delete);
}

/// The credential store's part of [`forget_secrets`].
pub fn forget_stored(p: &ConnectionProfile, delete: impl Fn(&str) -> sqlvanta_core::Result<()>) {
    for key in p.credential_store_keys() {
        if let Err(e) = delete(&key) {
            tracing::warn!("cannot remove a password from the credential store: {e}");
        }
    }
}

fn display(path: &Path) -> String {
    path.display().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlvanta_core::profile::{JumpHost, Secret, SshConfig};

    fn secrets(list: &[(&str, &str)]) -> Secrets {
        list.iter().map(|(k, v)| (k.to_string(), Zeroizing::new(v.to_string()))).collect()
    }

    fn entry(username: &str, shared: bool) -> Entry {
        let connection = ConnectionProfile { username: username.into(), ..Default::default() };
        let mut e = Entry { rev: 1, updated: Default::default(), connection, secrets: Default::default() };
        if shared {
            let (key, _) = TeamKey::create("a long team phrase", Cost { m_cost_kib: 256, t_cost: 1, p_cost: 1 }).unwrap();
            e.secrets = shared::seal_secrets(&key, &e.connection, &secrets(&[("", "team")])).unwrap();
        }
        e
    }

    #[test]
    fn a_user_name_alone_is_not_a_shared_login() {
        assert!(!shares_login(&entry("app", false)));
        assert!(shares_login(&entry("app", true)));
    }

    #[test]
    fn publishing_a_login_is_announced() {
        // Only the server changed: nothing to ask.
        let e = entry("app", true);
        let mut draft = e.connection.clone();
        draft.port = 4000;
        assert!(login_changes(&e, &draft, true, &secrets(&[("", "team")]), &secrets(&[("", "team")])).is_empty());
        // The person's own password in the field would replace the team's.
        let mine = login_changes(&e, &draft, true, &secrets(&[("", "mine")]), &secrets(&[("", "team")]));
        assert_eq!(mine, ["Replaces the database password with yours"]);
        assert!(mine.iter().all(|line| !line.contains("mine,")));
        let unshare = login_changes(&e, &draft, false, &secrets(&[("", "mine")]), &secrets(&[("", "team")]));
        assert_eq!(unshare, ["Removes the user name “app”", "Removes the shared passwords"]);
        // A first share, and another user name.
        let e = entry("app", false);
        draft = e.connection.clone();
        draft.username = "bob".into();
        draft.ssh =
            SshConfig { enabled: true, jumps: vec![JumpHost { secret: Secret::new("hop"), ..Default::default() }], ..Default::default() };
        let hop = format!(":ssh:{}", draft.ssh.jumps[0].id);
        let first = login_changes(&e, &draft, true, &secrets(&[("", "mine"), (&hop, "hop")]), &Secrets::new());
        assert_eq!(
            first,
            ["Replaces the user name “app” with “bob”", "Shares the database password", "Shares the password of jump host 1"]
        );
        // Without "share login" the person's name stays theirs.
        assert!(login_changes(&e, &draft, false, &secrets(&[("", "mine")]), &Secrets::new()).is_empty());
    }

    #[test]
    fn connecting_keeps_the_own_password() {
        assert_eq!(own_entry(Some("mine"), Some("team"), true, true), Own::Set);
        assert_eq!(own_entry(Some("mine"), None, true, true), Own::Set);
        assert_eq!(own_entry(None, None, true, true), Own::Leave);
        assert_eq!(own_entry(None, Some("team"), true, true), Own::Leave);
        assert_eq!(own_entry(Some("team"), Some("team"), true, true), Own::Remove);
        assert_eq!(own_entry(Some("mine"), None, false, true), Own::Remove);
        assert_eq!(own_entry(None, None, true, false), Own::Remove);
    }

    #[test]
    fn deleting_forgets_both_stores() {
        let dir = std::env::temp_dir().join(format!("sqlvanta-forget-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut vault = Vault::create(&dir, "a long master password", Cost { m_cost_kib: 256, t_cost: 1, p_cost: 1 }).unwrap();
        let p = ConnectionProfile::default();
        vault.set(&p.id.to_string(), "secret").unwrap();
        let gone = std::cell::RefCell::new(Vec::new());
        forget_secrets(&p, &mut vault, |k| {
            gone.borrow_mut().push(k.to_string());
            Ok(())
        });
        assert!(vault.get(&p.id.to_string()).unwrap().is_none());
        assert_eq!(*gone.borrow(), [format!("db:{}", p.id), format!("ssh:{}", p.id)]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
