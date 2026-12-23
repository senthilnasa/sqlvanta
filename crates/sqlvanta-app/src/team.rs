//! Team connections in the desktop app: the attached shared files, kept up to
//! date in the background, and the window that manages them.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use egui::RichText;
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
        let Some(mark) = self.entry(r).map(|e| shared::fingerprint(&e.connection)) else { return };
        if let Some(a) = self.list.files.iter_mut().find(|a| a.id == r.attachment) {
            a.overlays.entry(r.shared).or_default().accepted = mark;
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

    /// Keep the person's own parts of the shown connection.
    pub fn save_personal(&mut self, r: TeamRef, draft: &ConnectionProfile) {
        let accepted = self.entry(r).map(|e| shared::fingerprint(&e.connection)).filter(|_| self.accepted(r)).unwrap_or_default();
        if let Some(a) = self.list.files.iter_mut().find(|a| a.id == r.attachment) {
            a.overlays.insert(r.shared, shared::personal(draft, accepted));
        }
        self.save_list();
    }

    /// What the draft would write to the file.
    fn shared_form(&self, r: TeamRef, draft: &ConnectionProfile, share_login: bool) -> ConnectionProfile {
        let mut c = shared::strip(draft, share_login);
        c.id = r.shared;
        c
    }

    /// Whether the draft differs from the file in what everyone sees.
    pub fn differs(&self, r: TeamRef, draft: &ConnectionProfile, share_login: bool) -> bool {
        let Some(e) = self.entry(r) else { return false };
        let new = serde_json::to_value(self.shared_form(r, draft, share_login)).ok();
        let old = serde_json::to_value(&e.connection).ok();
        new != old || share_login != shares_login(e)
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
        let a = self.attachment(r.attachment).ok_or("The team file is no longer attached")?;
        if !a.editable {
            return Err("This team file is attached read-only".into());
        }
        let path = a.path.clone();
        let connection = self.shared_form(r, draft, share_login);
        let key = if share_login {
            let (has, open) = self.lock_state(r.attachment);
            if !has || !open {
                return Err("Open the team passphrase (Team…) before sharing a password".into());
            }
            self.state.get(&r.attachment).and_then(|s| s.key.clone())
        } else {
            None
        };
        let base = Some(r.rev);
        // The person who wrote it agrees to it.
        if let Some(a) = self.list.files.iter_mut().find(|a| a.id == r.attachment) {
            a.overlays.entry(r.shared).or_default().accepted = shared::fingerprint(&connection);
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
                    toasts.success("Saved to the team file");
                    return Some(Event::Saved(rev));
                }
                Ok(Saved::Conflict(_)) => return Some(Event::Conflict),
                Err(e) => toasts.error(format!("Cannot save to the team file: {e}")),
            },
            Done::Deleted { name, result } => match result {
                Ok(Saved::Done(_)) => {
                    toasts.success(format!("Deleted “{name}” from the team file"));
                    return Some(Event::Deleted);
                }
                Ok(Saved::Conflict(_)) => return Some(Event::Conflict),
                Err(e) => toasts.error(format!("Cannot delete from the team file: {e}")),
            },
            Done::Attached { attachment, result } => match result {
                Ok(()) => {
                    toasts.success(format!("Attached “{}”", attachment.name));
                    self.list.files.push(attachment);
                    self.save_list();
                    (self.form.name, self.form.path, self.form.error) = (String::new(), String::new(), None);
                }
                Err(e) => self.form.error = Some(e),
            },
            Done::Added { name, result } => match result {
                Ok(Saved::Done(_)) => toasts.success(format!("Added “{name}” to the team file")),
                Ok(Saved::Conflict(_)) => toasts.error(format!("“{name}” is already in the team file")),
                Err(e) => toasts.error(format!("Cannot add “{name}”: {e}")),
            },
            Done::Unlocked { attachment, result, remember } => match result {
                Ok(key) => {
                    let name = self.attachment(attachment).map(Attachment::passphrase_key);
                    if let (Some(phrase), Some(v), Some(name)) = (remember, vault, name) {
                        if let Err(e) = v.set(&name, &phrase) {
                            toasts.error(format!("Cannot remember the passphrase: {e}"));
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
            self.form.error = Some("Give the full path of the file".into());
            return;
        }
        if self.list.files.iter().any(|a| a.path == path) {
            self.form.error = Some("This file is already attached".into());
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
                for suffix in p.secret_suffixes() {
                    let _ = v.remove(&format!("{}{suffix}", p.id));
                }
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
            self.form.error = Some("Set or open the team passphrase first".into());
            return;
        }
        let connection = shared::strip(profile, share_login);
        // Keep this person's own parts for the new team connection.
        if let Some(a) = self.list.files.iter_mut().find(|a| a.id == attachment) {
            a.overlays.insert(connection.id, shared::personal(profile, shared::fingerprint(&connection)));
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
        egui::Window::new("Team connections")
            .id(egui::Id::unique("team"))
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .order(egui::Order::Foreground)
            .fixed_pos(screen.center() - egui::vec2(270.0, 230.0))
            .show(ctx, |ui| {
                ui.set_width(520.0);
                let note = "Connections in a file your team can reach (a network drive, OneDrive, a Git folder). \
                            User names, passwords and key files stay your own unless you share them.";
                ui.label(RichText::new(note).small().color(theme::muted(ui)));
                egui::ScrollArea::vertical().max_height(250.0).show(ui, |ui| self.files_ui(ui, vault, selected.as_ref()));
                ui.separator();
                ui.label(RichText::new("Attach a file").strong());
                egui::Grid::new("attach").num_columns(2).show(ui, |ui| {
                    ui.label("Name");
                    ui.add(egui::TextEdit::singleline(&mut self.form.name).hint_text("e.g. Operations").desired_width(300.0));
                    ui.end_row();
                    ui.label("File");
                    ui.horizontal(|ui| {
                        ui.add(egui::TextEdit::singleline(&mut self.form.path).hint_text("full path").desired_width(300.0));
                        if ui.button("…").clicked() {
                            if let Some(p) = rfd::FileDialog::new().add_filter("Shared connections", &["json"]).pick_file() {
                                self.form.path = p.display().to_string();
                            }
                        }
                    });
                    ui.end_row();
                });
                ui.checkbox(&mut self.form.editable, "I change connections in this file (otherwise read-only)");
                ui.horizontal(|ui| {
                    let free = !self.job.is_running();
                    if ui.add_enabled(free, egui::Button::new("Attach")).clicked() {
                        self.attach(ui.ctx(), false);
                    }
                    if ui.add_enabled(free, egui::Button::new("Create new file")).clicked() {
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
            ui.label("No team file is attached yet.");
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
                        ui.label(RichText::new(format!("{n} connection(s)")).color(theme::muted(ui)));
                    }
                });
                ui.label(RichText::new(display(&path)).small().color(theme::muted(ui)));
                if let Some(e) = self.error_of(id) {
                    ui.colored_label(theme::danger(), e.to_string());
                }
                let mut on = editable;
                if ui.checkbox(&mut on, "Edit from this computer").changed() {
                    if let Some(a) = self.list.files.iter_mut().find(|a| a.id == id) {
                        a.editable = on;
                    }
                    self.save_list();
                }
                self.passphrase_ui(ui, id, editable);
                ui.horizontal(|ui| {
                    if self.form.confirm_detach == Some(id) {
                        ui.label("Detach? Your saved passwords for it are removed; the file stays.");
                        if ui.button(RichText::new("Detach").color(theme::danger())).clicked() {
                            self.detach(id, vault.as_deref_mut());
                            self.form.confirm_detach = None;
                        }
                        if ui.button("Keep").clicked() {
                            self.form.confirm_detach = None;
                        }
                        return;
                    }
                    if ui.button("Detach…").clicked() {
                        self.form.confirm_detach = Some(id);
                    }
                    if let (true, Some((p, secrets))) = (editable, selected) {
                        let free = !self.job.is_running() && count.is_some();
                        if ui.add_enabled(free, egui::Button::new(format!("Add “{}”", p.name))).clicked() {
                            self.add(ui.ctx(), id, p, secrets.clone());
                        }
                        ui.checkbox(&mut self.form.share_login, "with user name and password");
                    }
                });
            });
        }
    }

    fn passphrase_ui(&mut self, ui: &mut egui::Ui, id: Uuid, editable: bool) {
        let (has, open) = self.lock_state(id);
        if open {
            ui.colored_label(theme::success(), "Shared passwords are open");
            return;
        }
        if !has && !editable {
            return;
        }
        let mut go = None;
        ui.horizontal(|ui| {
            ui.label(if has { "Team passphrase" } else { "New team passphrase" });
            let phrase = self.form.passphrase.entry(id).or_default();
            ui.add(egui::TextEdit::singleline(&mut **phrase).password(true).desired_width(160.0)).on_hover_text(if has {
                "Opens the shared passwords"
            } else {
                "12 characters or more; only needed to share passwords"
            });
            ui.checkbox(&mut self.form.remember, "Remember");
            let ready = !phrase.is_empty() && !self.job.is_running();
            if ui.add_enabled(ready, egui::Button::new(if has { "Open" } else { "Set" })).clicked() {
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

/// Whether the file holds a user name or passwords for a connection.
pub fn shares_login(e: &Entry) -> bool {
    !e.secrets.is_empty() || !e.connection.username.is_empty()
}

fn display(path: &Path) -> String {
    path.display().to_string()
}
