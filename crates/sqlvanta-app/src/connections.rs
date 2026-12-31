//! Connection manager dialog: saved profiles, editing, testing.

use crate::i18n::{mark, tr, tr_or};
use egui::RichText;
use sqlvanta_core::engine::Session;
use sqlvanta_core::jobs::secret;
use sqlvanta_core::profile::{ConnectionProfile, EngineKind, MongoMechanism, Secret, SslMode};
use sqlvanta_core::shared::Review;
use sqlvanta_core::store::ProfileStore;
use sqlvanta_core::vault::Vault;
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::conn_auth::{self, DeviceSignIn};
use crate::conn_http;
use crate::conn_ssh::{self, SshImport};
use crate::runtime::{self, Task};
use crate::team::{self, TeamHub, TeamRef};
use crate::theme;

pub enum ManagerAction {
    /// Connect to this profile with these secrets (db password, the SSH secret
    /// or HTTP tunnel key).
    Connect(ConnectionProfile, Option<Zeroizing<String>>, Option<Zeroizing<String>>),
}

pub struct ConnectionManager {
    pub open: bool,
    selected: Option<Uuid>,
    draft: ConnectionProfile,
    password: Zeroizing<String>,
    ssh_secret: Zeroizing<String>,
    /// The HTTP tunnel's key. Never shared through a team file.
    http_key: Zeroizing<String>,
    script_saved: conn_http::Saved,
    tab: usize,
    naming: bool,
    /// Connect to the connection just double-clicked.
    connect_now: bool,
    multiline_focus: bool,
    test: Task<Result<String, String>>,
    test_result: Option<Result<String, String>>,
    error: Option<String>,
    search: String,
    confirm_delete: bool,
    /// Centre the window the next time it is drawn with a known screen size.
    center_pending: bool,
    was_open: bool,
    device: DeviceSignIn,
    ssh_import: SshImport,
    team: TeamHub,
    /// The connection as it was picked or last saved.
    saved: Option<ConnectionProfile>,
    /// Set while the draft is a team connection.
    team_ref: Option<TeamRef>,
    share_login: bool,
    conflict: bool,
    /// Asking before a save changes the team file's login.
    confirm_share: bool,
}

impl Default for ConnectionManager {
    fn default() -> Self {
        Self {
            open: false,
            selected: None,
            draft: ConnectionProfile::default(),
            password: Zeroizing::new(String::new()),
            ssh_secret: Zeroizing::new(String::new()),
            http_key: Zeroizing::new(String::new()),
            script_saved: None,
            tab: 0,
            naming: false,
            connect_now: false,
            multiline_focus: false,
            test: Task::idle(),
            test_result: None,
            error: None,
            search: String::new(),
            confirm_delete: false,
            center_pending: true,
            was_open: false,
            device: DeviceSignIn::default(),
            ssh_import: SshImport::default(),
            team: TeamHub::default(),
            saved: None,
            team_ref: None,
            share_login: false,
            conflict: false,
            confirm_share: false,
        }
    }
}

impl ConnectionManager {
    /// Forget secrets and keys (the vault was locked).
    pub fn lock(&mut self) {
        self.new_profile();
        self.saved = None;
        self.device = DeviceSignIn::default();
        self.team.lock();
    }

    /// The password a team file holds for a connection that is open.
    pub fn team_password(&self, local: Uuid) -> Option<Zeroizing<String>> {
        let r = self.team.find(local)?;
        self.team.secrets(r).remove("")
    }

    /// Show the dialog on one of its tabs (for the screenshot tool).
    pub fn show_tab(&mut self, tab: &str) {
        self.open = true;
        self.tab = ["server", "ssh", "http", "ssl", "advanced"].iter().position(|t| *t == tab).unwrap_or(0);
    }

    pub fn show_new(&mut self) {
        self.open = true;
        self.new_profile();
    }

    fn new_profile(&mut self) {
        self.selected = None;
        self.draft = ConnectionProfile::default();
        self.password = Zeroizing::new(String::new());
        self.ssh_secret = Zeroizing::new(String::new());
        self.http_key = Zeroizing::new(String::new());
        self.script_saved = None;
        self.confirm_delete = false;
        self.naming = false;
        self.test_result = None;
        self.error = None;
        self.team_ref = None;
        self.conflict = false;
        self.confirm_share = false;
        self.ssh_import = SshImport::default();
    }

    fn select(&mut self, p: &ConnectionProfile, vault: Option<&Vault>) {
        self.team_ref = None;
        self.conflict = false;
        self.confirm_share = false;
        self.ssh_import = SshImport::default();
        self.selected = Some(p.id);
        self.draft = p.clone();
        self.password =
            Zeroizing::new(vault.and_then(|v| v.get(&p.id.to_string()).ok().flatten()).map(|s| s.to_string()).unwrap_or_default());
        self.ssh_secret =
            Zeroizing::new(vault.and_then(|v| v.get(&format!("{}:ssh", p.id)).ok().flatten()).map(|s| s.to_string()).unwrap_or_default());
        self.http_key =
            Zeroizing::new(vault.and_then(|v| v.get(&format!("{}:http", p.id)).ok().flatten()).map(|s| s.to_string()).unwrap_or_default());
        self.script_saved = None;
        self.draft.load_jump_secrets(p.id, |k| vault.and_then(|v| v.get(k).ok().flatten()));
        self.confirm_delete = false;
        self.naming = false;
        self.test_result = None;
        self.error = None;
    }

    /// Show a team connection with the person's own parts and secrets. Its
    /// secrets are only filled in once the person has agreed to it.
    fn select_team(&mut self, r: TeamRef, p: &ConnectionProfile, vault: Option<&Vault>) {
        let accepted = self.team.accepted(r);
        self.select(p, vault.filter(|_| accepted));
        self.team_ref = Some(r);
        let shared = self.team.secrets(r);
        self.share_login = self.team.entry(r).is_some_and(team::shares_login);
        if let (true, Some(s)) = (self.password.is_empty(), shared.get("")) {
            self.password = s.clone();
        }
        if let (true, Some(s)) = (self.ssh_secret.is_empty(), shared.get(":ssh")) {
            self.ssh_secret = s.clone();
        }
        for j in &mut self.draft.ssh.jumps {
            if let (true, Some(s)) = (j.secret.is_empty(), shared.get(&format!(":ssh:{}", j.id))) {
                j.secret = Secret::new(s.as_str());
            }
        }
    }

    /// Whether the shared parts of the draft cannot be changed here.
    fn locked(&self) -> bool {
        self.team_ref.is_some_and(|r| !self.team.attachment(r.attachment).is_some_and(|a| a.editable))
    }

    /// A team connection waiting for the person's agreement.
    fn blocked(&self) -> bool {
        self.team_ref.is_some_and(|r| !self.team.accepted(r))
    }

    /// The draft's secrets by vault-key suffix.
    fn secrets(&self) -> team::Secrets {
        let mut out = team::Secrets::new();
        if self.draft.needs_password() && !self.password.is_empty() {
            out.insert(String::new(), self.password.clone());
        }
        if self.draft.ssh.enabled {
            if !self.ssh_secret.is_empty() {
                out.insert(":ssh".into(), self.ssh_secret.clone());
            }
            for j in self.draft.ssh.jumps.iter().filter(|j| !j.secret.is_empty()) {
                out.insert(format!(":ssh:{}", j.id), Zeroizing::new(j.secret.expose().to_string()));
            }
        }
        out
    }

    /// Keep the draft's secrets in the vault, unless it asks every time.
    /// `connecting` = not the Save button, see [`team::own_entry`].
    fn save_secrets(&self, vault: Option<&mut Vault>, connecting: bool) -> Result<(), String> {
        let Some(v) = vault else { return Ok(()) };
        let secrets = self.secrets();
        let theirs = self.team_ref.map(|r| self.team.secrets(r)).unwrap_or_default();
        let mut suffixes = self.draft.secret_suffixes();
        // Hops removed from the draft lose their entries too.
        if let Some(old) = self.saved.as_ref().filter(|o| o.id == self.draft.id) {
            suffixes.extend(old.secret_suffixes());
        }
        for suffix in suffixes {
            let key = format!("{}{suffix}", self.draft.id);
            let mine = secrets.get(&suffix);
            // A personal connection is wholly the person's: an empty field forgets.
            let connecting = connecting && self.team_ref.is_some();
            let theirs = theirs.get(&suffix).map(|s| s.as_str());
            match (team::own_entry(mine.map(|s| s.as_str()), theirs, self.draft.save_password, connecting), mine) {
                (team::Own::Set, Some(s)) => v.set(&key, s).map_err(|e| e.to_string())?,
                (team::Own::Remove, _) => v.remove(&key).map_err(|e| e.to_string())?,
                _ => {}
            }
        }
        self.save_http_key(v, connecting)
    }

    /// The tunnel key is the person's own, so it is not among [`Self::secrets`].
    fn save_http_key(&self, v: &mut Vault, connecting: bool) -> Result<(), String> {
        let key = format!("{}:http", self.draft.id);
        let mine = Some(self.http_key.trim()).filter(|k| !k.is_empty() && self.draft.http_tunnel.enabled);
        let connecting = connecting && self.team_ref.is_some();
        match (team::own_entry(mine, None, self.draft.save_password, connecting), mine) {
            (team::Own::Set, Some(k)) => v.set(&key, k).map_err(|e| e.to_string()),
            (team::Own::Remove, _) => v.remove(&key).map_err(|e| e.to_string()),
            _ => Ok(()),
        }
    }

    /// Keep the person's own parts of the team connection shown. Never writes
    /// to the team file.
    fn save_own(&mut self, r: TeamRef, vault: Option<&mut Vault>, connecting: bool) -> Result<(), String> {
        if !self.team.accepted(r) {
            return Err(tr("Review and accept the team connection first").into());
        }
        self.team.save_personal(r, &self.draft);
        self.save_secrets(vault, connecting)
    }

    /// What a save would change in the shared login of the team file.
    fn login_changes(&self, r: TeamRef) -> Vec<String> {
        // While the passphrase is closed, publishing a login is refused anyway.
        if self.locked() || (self.share_login && !self.team.unlocked(r.attachment)) {
            return Vec::new();
        }
        let Some(entry) = self.team.entry(r) else { return Vec::new() };
        let shared = self.team.file_secrets(r).unwrap_or_default();
        team::login_changes(entry, &self.draft, self.share_login, &self.secrets(), &shared)
    }

    /// The Save button on a team connection: write it to the file, asking first
    /// when that would change the shared login.
    fn save_team(&mut self, ctx: &egui::Context, r: TeamRef, vault: Option<&mut Vault>) -> Result<(), String> {
        self.save_own(r, vault, false)?;
        if self.locked() {
            return Ok(());
        }
        if !self.login_changes(r).is_empty() {
            self.confirm_share = true;
            return Ok(());
        }
        if self.team.differs(r, &self.draft, self.share_login) {
            if self.team.busy() {
                return Err(tr("The team file is still being written").into());
            }
            self.team.publish(ctx, r, &self.draft, self.secrets(), self.share_login)?;
        }
        Ok(())
    }

    /// Save to the file but leave its shared user names and passwords alone.
    fn publish_without_login(&mut self, ctx: &egui::Context, r: TeamRef) -> Result<(), String> {
        let Some(entry) = self.team.entry(r).cloned() else { return Ok(()) };
        let share = team::shares_login(&entry);
        let mut draft = self.draft.clone();
        if share {
            draft.username = entry.connection.username.clone();
            draft.ssh.username = entry.connection.ssh.username.clone();
            for j in &mut draft.ssh.jumps {
                if let Some(old) = entry.connection.ssh.jumps.iter().find(|o| o.id == j.id) {
                    j.username = old.username.clone();
                }
            }
        }
        self.team.publish(ctx, r, &draft, self.team.file_secrets(r)?, share)
    }

    /// The question asked before the team file's login changes.
    fn confirm_share_ui(&mut self, ui: &mut egui::Ui) {
        let Some(r) = self.team_ref.filter(|_| self.confirm_share) else { return };
        let changes = self.login_changes(r);
        let Some(a) = self.team.attachment(r.attachment).filter(|_| !changes.is_empty()) else {
            self.confirm_share = false;
            return;
        };
        let file =
            tr!("Save to the team file “{name}” ({path})? Everyone who opens it is affected:", name = a.name, path = a.path.display());
        ui.label(RichText::new(file).color(theme::warning()));
        egui::ScrollArea::vertical().id_salt("share-changes").max_height(70.0).show(ui, |ui| {
            for line in &changes {
                ui.label(format!("• {line}"));
            }
        });
        let mut result = None;
        ui.horizontal(|ui| {
            if ui.button(tr("Share and save")).clicked() {
                result = Some(self.team.publish(ui.ctx(), r, &self.draft, self.secrets(), self.share_login));
            }
            if ui.button(tr("Save, keep the shared login")).clicked() {
                result = Some(self.publish_without_login(ui.ctx(), r));
            }
            if ui.button(tr("Cancel")).clicked() {
                self.confirm_share = false;
            }
        });
        if let Some(result) = result {
            self.confirm_share = false;
            if let Err(e) = result {
                self.error = Some(e);
            }
        }
    }

    /// Save the draft. `connecting` (the Connect button) keeps only the
    /// person's own parts of a team connection.
    fn save(&mut self, ctx: &egui::Context, store: &mut ProfileStore, vault: Option<&mut Vault>, connecting: bool) -> Result<(), String> {
        self.draft.validate().map_err(|e| e.to_string())?;
        if let Some(r) = self.team_ref {
            return if connecting { self.save_own(r, vault, true) } else { self.save_team(ctx, r, vault) };
        }
        self.save_secrets(vault, connecting)?;
        let mut kept = self.draft.clone();
        kept.ssh.jumps.iter_mut().for_each(|j| j.secret = Secret::default());
        self.saved = Some(kept.clone());
        store.upsert(kept);
        store.save().map_err(|e| e.to_string())?;
        self.selected = Some(self.draft.id);
        Ok(())
    }

    pub fn ui(
        &mut self,
        ctx: &egui::Context,
        store: &mut ProfileStore,
        mut vault: Option<&mut Vault>,
        toasts: &mut crate::toast::Toasts,
    ) -> Option<ManagerAction> {
        if !self.open {
            self.was_open = false;
            return None;
        }
        if !self.was_open {
            self.was_open = true;
            self.center_pending = true;
        }
        if let Some(r) = self.test.take() {
            self.test_result = Some(r);
        }
        self.sync_team(ctx, vault.as_deref_mut(), toasts);
        let mut action = None;
        let mut open = self.open;
        let mut cancel = false;
        let screen = ctx.content_rect();
        let mut window = egui::Window::new(tr("Connect to a server"));
        let size = egui::vec2(860.0f32.min(screen.width() - 40.0), 600.0f32.min(screen.height() - 60.0));
        if self.center_pending && screen.width() > 300.0 {
            window = window.current_pos(screen.center() - size / 2.0);
            self.center_pending = false;
        }
        window.id(egui::Id::unique("conn_manager")).open(&mut open).collapsible(false).resizable(false).show(ctx, |ui| {
            ui.set_width(size.x);
            roomy(ui);
            let body = size.y - 56.0;
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = 14.0;
                let side = 236.0;
                self.sidebar(ui, egui::vec2(side, body), store, vault.as_deref());
                let width = size.x - side - ui.spacing().item_spacing.x;
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    ui.set_width(width);
                    ui.set_min_height(body);
                    let bottom = ui.cursor().top() + body;
                    self.heading(ui);
                    ui.add_space(4.0);
                    self.buttons(ui, store, vault.as_deref_mut(), toasts);
                    self.team_banner(ui, vault.as_deref());
                    ui.add_space(6.0);
                    let message = match (&self.error, &self.test_result) {
                        (Some(e), _) | (None, Some(Err(e))) => Some((theme::danger(), e.clone())),
                        (None, Some(Ok(m))) => Some((theme::success(), m.clone())),
                        _ => None,
                    };
                    let reserved = if message.is_some() { 96.0 } else { 56.0 };
                    self.tabs(ui, bottom - ui.cursor().top() - reserved);
                    if let Some((color, text)) = message {
                        egui::Frame::new().fill(color.gamma_multiply(0.12)).corner_radius(4.0).inner_margin(8.0).show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.colored_label(color, text);
                        });
                    }
                });
            });
            ui.separator();
            let enter = ui.input(|i| i.key_pressed(egui::Key::Enter)) && !self.multiline_focus;
            let big = egui::vec2(120.0, 30.0);
            let ready = !self.blocked();
            ui.horizontal(|ui| {
                if ui.add_enabled(ready && !self.test.is_running(), egui::Button::new(tr("Test connection")).min_size(big)).clicked() {
                    self.start_test(ctx);
                }
                if self.test.is_running() {
                    ui.spinner();
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let text = RichText::new(tr("Connect")).strong().color(egui::Color32::WHITE);
                    let fill = theme::strip(false);
                    let connect = ui.add_enabled(ready, egui::Button::new(text).min_size(big).fill(fill));
                    if ui.add(egui::Button::new(tr("Cancel")).min_size(big)).clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                        cancel = true;
                    }
                    let picked = std::mem::take(&mut self.connect_now);
                    if connect.clicked() || ((enter || picked) && ready && !self.team.window) {
                        match self.save(ctx, store, vault.as_deref_mut(), true) {
                            Ok(()) => action = Some(self.connect_action()),
                            Err(e) => self.error = Some(e),
                        }
                    }
                });
            });
        });
        open &= !cancel;
        self.open = open && action.is_none();
        let selected = self.selected.filter(|_| self.team_ref.is_none()).map(|_| (self.draft.clone(), self.secrets()));
        self.team.window(ctx, vault, selected.as_ref().map(|(p, s)| (p, s.clone())));
        action
    }

    /// The secret of the tunnel the draft uses.
    fn tunnel_secret(&self) -> &Zeroizing<String> {
        if self.draft.http_tunnel.enabled {
            &self.http_key
        } else {
            &self.ssh_secret
        }
    }

    fn connect_action(&self) -> ManagerAction {
        let pw = (self.draft.needs_password() && !self.password.is_empty()).then(|| self.password.clone());
        let secret = self.tunnel_secret();
        let ssh = (!secret.is_empty()).then(|| secret.clone());
        ManagerAction::Connect(self.draft.clone(), pw, ssh)
    }

    fn start_test(&mut self, ctx: &egui::Context) {
        self.test_result = None;
        self.error = None;
        let p = self.draft.clone();
        let pw = (!self.password.is_empty()).then(|| self.password.to_string());
        let secret = self.tunnel_secret();
        let ssh = (!secret.is_empty()).then(|| secret.to_string());
        self.test = runtime::spawn(ctx, async move {
            let r = Session::test_with_ssh(&p, pw.as_deref(), ssh.as_deref()).await.map_err(|e| e.to_string())?;
            Ok(tr!(
                "Connected to {server} as {user} — {connect} ms connect, {ping} ms ping{tls}",
                server = r.info.label(),
                user = r.info.current_user,
                connect = format!("{:.0}", r.connect_time.as_secs_f64() * 1000.0),
                ping = format!("{:.1}", r.ping_time.as_secs_f64() * 1000.0),
                tls = if r.info.tls { ", TLS" } else { "" }
            ))
        });
    }

    /// The brand, the saved connections and the ways to add more.
    fn sidebar(&mut self, ui: &mut egui::Ui, size: egui::Vec2, store: &ProfileStore, vault: Option<&Vault>) {
        let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
        let dark = ui.visuals().dark_mode;
        ui.painter().rect_filled(rect, 6.0, theme::tree_bg(dark));
        let area = egui::UiBuilder::new().max_rect(rect.shrink(10.0)).layout(egui::Layout::top_down(egui::Align::Min));
        let ui = &mut ui.new_child(area);
        let bottom = ui.max_rect().bottom();
        ui.horizontal(|ui| {
            if let Some(logo) = crate::assets::logo_texture(ui.ctx(), dark) {
                ui.add(egui::Image::new(&logo).fit_to_exact_size(egui::vec2(32.0, 32.0)));
            }
            ui.label(RichText::new("SQLvanta").size(18.0).strong());
        });
        ui.add_space(4.0);
        let wide = egui::vec2(ui.available_width(), 30.0);
        let button = |ui: &mut egui::Ui, t: &str| ui.vertical_centered(|ui| ui.add(egui::Button::new(t).min_size(wide))).inner;
        if button(ui, tr("New connection…")).clicked() {
            self.new_profile();
            self.naming = true;
        }
        ui.add_space(6.0);
        ui.label(RichText::new(tr("Saved connections")).strong());
        if store.profiles.len() > 5 || !self.search.is_empty() {
            ui.add(line(&mut self.search).hint_text(tr("Search")).desired_width(f32::INFINITY));
        }
        let mut pick = None;
        let height = (bottom - ui.cursor().top() - 42.0).max(60.0);
        egui::ScrollArea::vertical().id_salt("saved").max_height(height).auto_shrink([false, false]).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            let q = self.search.trim().to_lowercase();
            let wanted = |p: &ConnectionProfile| p.name.to_lowercase().contains(&q) || p.host.to_lowercase().contains(&q);
            let mut row = |ui: &mut egui::Ui, r: Option<TeamRef>, p: &ConnectionProfile| {
                let current = self.selected == Some(p.id);
                let row = connection_row(ui, p, current);
                // Clicking the one shown keeps what was typed.
                if row.clicked() && !current {
                    pick = Some((r, p.clone()));
                }
                self.connect_now |= row.double_clicked();
            };
            let mut groups: std::collections::BTreeMap<&str, Vec<&ConnectionProfile>> = Default::default();
            for p in store.profiles.iter().filter(|p| wanted(p)) {
                groups.entry(&p.group).or_default().push(p);
            }
            for (g, list) in groups {
                if !g.is_empty() {
                    ui.add_space(4.0);
                    ui.label(RichText::new(g).small().strong().color(theme::muted(ui)));
                }
                for p in list {
                    row(ui, None, p);
                }
            }
            for a in &self.team.list.files {
                ui.add_space(4.0);
                let mode = if a.editable { "" } else { tr(" (read-only)") };
                let title = tr!("👥 Team: {name}{mode}", name = a.name, mode = mode);
                ui.label(RichText::new(title).small().strong().color(theme::muted(ui)));
                if let Some(e) = self.team.error_of(a.id) {
                    ui.colored_label(theme::danger(), e);
                }
                for (r, p) in self.team.connections(a).into_iter().filter(|(_, p)| wanted(p)) {
                    row(ui, Some(r), &p);
                }
            }
            if store.profiles.is_empty() && self.team.list.files.is_empty() {
                ui.label(RichText::new(tr("No saved connections yet.")).color(theme::muted(ui)));
            }
        });
        ui.add_space(4.0);
        if button(ui, tr("Team…")).clicked() {
            self.team.window = true;
        }
        if let Some((r, p)) = pick {
            match r {
                Some(r) => self.select_team(r, &p, vault),
                None => self.select(&p, vault),
            }
            self.saved = Some(self.draft.clone());
        }
    }

    /// The name of the connection shown and where it goes.
    fn heading(&mut self, ui: &mut egui::Ui) {
        let locked = self.locked();
        ui.horizontal(|ui| {
            let (rect, _) = ui.allocate_exact_size(egui::vec2(44.0, 44.0), egui::Sense::hover());
            badge(ui, rect, self.draft.engine);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 3.0;
                let name = line(&mut self.draft.name)
                    .hint_text(tr("Connection name"))
                    .font(egui::FontId::proportional(egui::TextStyle::Body.resolve(ui.style()).size + 2.0))
                    .desired_width(f32::INFINITY);
                let r = ui.add_enabled(!locked, name);
                if std::mem::take(&mut self.naming) {
                    r.request_focus();
                }
                let target = RichText::new(self.draft.display_target()).color(theme::muted(ui));
                ui.add(egui::Label::new(target).truncate());
            });
        });
    }

    fn buttons(&mut self, ui: &mut egui::Ui, store: &mut ProfileStore, mut vault: Option<&mut Vault>, toasts: &mut crate::toast::Toasts) {
        let saved = self.selected.is_some();
        let locked = self.locked();
        let ctx = ui.ctx().clone();
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let mut b = |on: bool, t: &str| ui.add_enabled(on, egui::Button::new(t).min_size(egui::vec2(84.0, 26.0))).clicked();
            if b(true, tr("Save")) {
                match self.save(&ctx, store, vault.as_deref_mut(), false) {
                    // A write to a team file reports for itself when it is done,
                    // and one that waits for an answer is not saved yet.
                    Ok(()) if self.team_ref.is_some() && (self.team.busy() || self.confirm_share) => {}
                    Ok(()) => toasts.success(tr!("Saved “{name}”", name = self.draft.name)),
                    Err(e) => self.error = Some(e),
                }
            }
            if b(saved, tr("Clone…")) {
                self.draft.id = Uuid::new_v4();
                self.error = None;
                self.test_result = None;
                self.draft.ephemeral = false;
                self.draft.name = tr!("{name} (copy)", name = self.draft.name);
                self.selected = None;
                self.team_ref = None;
                self.naming = true;
            }
            if b(saved && !locked, tr("Rename…")) {
                self.naming = true;
            }
            if b(saved && !locked, tr("Delete")) {
                self.confirm_delete = true;
            }
        });
        if self.confirm_delete {
            ui.horizontal(|ui| {
                ui.label(match self.team_ref {
                    Some(_) => tr!("Delete “{name}” from the team file, for everyone?", name = self.draft.name),
                    None => tr!("Delete “{name}” and its saved password?", name = self.draft.name),
                });
                if ui.button(RichText::new(tr("Delete")).color(theme::danger())).clicked() {
                    if let Some(r) = self.team_ref {
                        self.team.delete(ui.ctx(), r, &self.draft.name);
                    } else if let Some(id) = self.selected {
                        store.remove(id);
                        if let Err(e) = store.save() {
                            self.error = Some(e.to_string());
                        }
                        // The draft may have lost jump hosts that have entries.
                        for p in self.saved.iter().filter(|p| p.id == id).chain([&self.draft]) {
                            match vault.as_deref_mut() {
                                Some(v) => team::forget_secrets(p, v, secret::delete),
                                None => team::forget_stored(p, secret::delete),
                            }
                        }
                        self.new_profile();
                    }
                    self.confirm_delete = false;
                }
                if ui.button(tr("Keep")).clicked() {
                    self.confirm_delete = false;
                }
            });
        }
    }

    /// Follow changes of the team files.
    fn sync_team(&mut self, ctx: &egui::Context, mut vault: Option<&mut Vault>, toasts: &mut crate::toast::Toasts) {
        self.team.refresh(ctx);
        match self.team.finish(vault.as_deref_mut(), toasts) {
            Some(team::Event::Saved(rev)) => {
                if let Some(r) = &mut self.team_ref {
                    r.rev = rev;
                    let r = *r;
                    // What is now in the file is no longer kept as the person's own.
                    if let Err(e) = self.save_own(r, vault.as_deref_mut(), true) {
                        self.error = Some(e);
                    }
                }
                self.conflict = false;
            }
            Some(team::Event::Conflict) => self.conflict = true,
            Some(team::Event::Deleted) => {
                match vault.as_deref_mut() {
                    Some(v) => team::forget_secrets(&self.draft, v, secret::delete),
                    None => team::forget_stored(&self.draft, secret::delete),
                }
                self.new_profile();
            }
            None => {}
        }
        self.team.open_remembered(ctx, vault.as_deref());
        let Some(r) = self.team_ref else { return };
        // Changed by someone else while shown: take it over, unless the person
        // has edited the draft too (saving then reports the conflict).
        let Some(now) = self.team.entry(r).map(|e| e.rev) else { return };
        if now != r.rev && !self.conflict {
            let fresh = TeamRef { rev: now, ..r };
            let edited = self.saved.as_ref().is_some_and(|s| bare(s) != bare(&self.draft));
            match self.team.attachment(r.attachment).and_then(|a| self.team.connections(a).into_iter().find(|c| c.0 == fresh)) {
                Some((_, p)) if !edited => {
                    self.select_team(fresh, &p, vault.as_deref());
                    self.saved = Some(self.draft.clone());
                    toasts.info(tr!("“{name}” was changed by someone else and has been reloaded", name = p.name));
                }
                _ => self.conflict = true,
            }
        }
    }

    /// What to know about a team connection.
    fn team_banner(&mut self, ui: &mut egui::Ui, vault: Option<&Vault>) {
        let Some(r) = self.team_ref else { return };
        self.confirm_share_ui(ui);
        let Some(a) = self.team.attachment(r.attachment) else { return };
        let (name, editable) = (a.name.clone(), a.editable);
        let entry = self.team.entry(r).cloned();
        if !self.team.accepted(r) {
            let review = a_review(&self.team, r);
            ui.colored_label(theme::warning(), tr!("From the team file “{name}”: new or changed. Check before accepting.", name = name));
            egui::ScrollArea::vertical().id_salt("team-review").max_height(150.0).show(ui, |ui| review_ui(ui, &review));
            // Accepting a new destination is what lets saved passwords go there.
            let own = |key: String| vault.is_some_and(|v| v.get(&key).ok().flatten().is_some());
            let id = self.draft.id;
            let saved = self.draft.secret_suffixes().iter().any(|s| own(format!("{id}{s}"))) || own(format!("{id}:http"));
            let resend = review.new_destination && saved;
            if resend {
                let note = tr("The server or SSH host is new: accepting sends your saved passwords there when you connect.");
                ui.colored_label(theme::danger(), note);
            }
            let label = if resend { tr("Accept and use my saved passwords") } else { tr("Accept these settings") };
            if ui.button(label).clicked() {
                self.team.accept(r);
                if let Some(p) = self.saved.clone() {
                    self.select_team(r, &p, vault);
                }
            }
        } else if self.conflict {
            ui.colored_label(theme::warning(), tr("Someone else changed this connection in the team file."));
            let (mut theirs, mut mine) = (false, false);
            ui.horizontal(|ui| {
                theirs = ui.button(tr("Load theirs")).clicked();
                mine = entry.is_some() && editable && ui.button(tr("Overwrite with mine")).clicked();
            });
            let found =
                self.team.attachment(r.attachment).and_then(|a| self.team.connections(a).into_iter().find(|c| c.0.shared == r.shared));
            match found {
                Some((fresh, p)) if theirs => {
                    self.select_team(fresh, &p, vault);
                    self.saved = Some(self.draft.clone());
                }
                Some((fresh, _)) if mine => {
                    self.team_ref = Some(fresh);
                    self.conflict = false;
                    // Their change is being overwritten, so there is nothing
                    // to agree to first; a change of the login is still asked.
                    if !self.login_changes(fresh).is_empty() {
                        self.confirm_share = true;
                    } else if let Err(e) = self.team.publish(ui.ctx(), fresh, &self.draft, self.secrets(), self.share_login) {
                        self.error = Some(e);
                    }
                }
                None if theirs => self.new_profile(),
                _ => {}
            }
        } else {
            ui.horizontal(|ui| {
                let mode = if editable { tr("Save changes it for everyone.") } else { tr("Read-only: user name and passwords are yours.") };
                ui.label(RichText::new(tr!("👥 Team “{name}”. {mode}", name = name, mode = mode)).color(theme::ACCENT));
                if editable {
                    ui.checkbox(&mut self.share_login, tr("Share login"))
                        .on_hover_text(tr("Put the user names and, encrypted with the team passphrase, the passwords in the file"));
                }
            });
        }
    }

    fn tabs(&mut self, ui: &mut egui::Ui, height: f32) {
        use crate::widgets::strip::{strip, StripEvent, StripTab};
        let net = self.draft.engine.is_networked();
        let names: Vec<&str> =
            if net { vec![mark("Server"), "SSH", "HTTP", "SSL", mark("Advanced")] } else { vec![mark("Server"), mark("Advanced")] };
        self.tab = self.tab.min(names.len() - 1);
        let list: Vec<StripTab> = names
            .iter()
            .map(|n| StripTab { icon: None, label: crate::i18n::tr_or(n).to_string(), tip: String::new(), closable: false, color: None })
            .collect();
        let fill = ui.visuals().widgets.noninteractive.bg_fill;
        if let Some(StripEvent::Select(i)) = strip(ui, egui::Id::unique("conn-tabs"), &list, self.tab, false, fill, &mut |_, _| {}) {
            self.tab = i;
        }
        let line = ui.visuals().widgets.noninteractive.bg_stroke;
        self.multiline_focus = false;
        let locked = self.locked();
        egui::Frame::new().stroke(line).inner_margin(10.0).show(ui, |ui| {
            let size = egui::vec2(ui.available_width(), height.max(120.0));
            ui.set_width(size.x);
            egui::ScrollArea::vertical().id_salt(("conn-body", self.tab)).max_height(size.y).auto_shrink([false, false]).show(ui, |ui| {
                match names[self.tab] {
                    "Server" => self.server_tab(ui, locked),
                    "SSH" => conn_ssh::ui(ui, &mut self.draft, &mut self.ssh_secret, &mut self.ssh_import, locked),
                    "HTTP" => conn_http::ui(ui, &mut self.draft, &mut self.http_key, &mut self.script_saved, locked),
                    "SSL" => self.ssl_tab(ui, locked),
                    _ => {
                        ui.add_enabled_ui(!locked, |ui| self.advanced_tab(ui));
                    }
                }
            });
        });
    }

    fn server_tab(&mut self, ui: &mut egui::Ui, locked: bool) {
        let d = &mut self.draft;
        form_grid("conn_form").show(ui, |ui| {
            ui.label(tr("Database type"));
            let before = d.engine;
            ui.add_enabled_ui(!locked, |ui| {
                egui::ComboBox::from_id_salt("engine").selected_text(d.engine.label()).width(280.0).show_ui(ui, |ui| {
                    for e in EngineKind::ALL {
                        ui.selectable_value(&mut d.engine, e, e.label());
                    }
                });
            });
            if before != d.engine {
                d.set_auth(Default::default());
                d.port = d.engine.default_port();
                // Oracle offers plain TCP or verified TCPS, and local MongoDB and
                // Redis servers speak plain TCP unless set up for TLS.
                if d.engine == EngineKind::Oracle || !d.engine.is_sql() {
                    d.ssl_mode = SslMode::Disabled;
                } else if before == EngineKind::Oracle || !before.is_sql() {
                    d.ssl_mode = SslMode::Preferred;
                }
                if d.username.is_empty() || d.username == before.default_user() {
                    d.username = d.engine.default_user().to_string();
                }
                if d.engine == EngineKind::Sqlite {
                    d.host.clear();
                } else if d.host.is_empty() {
                    d.host = "127.0.0.1".into();
                }
            }
            ui.end_row();
            if d.engine == EngineKind::Sqlite {
                ui.label(tr("Database file"));
                file_row(ui, &mut d.host, "", &["db", "sqlite", "sqlite3"]);
                ui.end_row();
                return;
            }
            ui.label(tr("Host address"));
            let hint = match d.engine {
                EngineKind::MongoDb => tr("name, address or a mongodb:// or mongodb+srv:// connection string"),
                EngineKind::Redis => tr("name, address or a redis:// or rediss:// URL"),
                _ => tr("name, address or a mysql:// style URL"),
            };
            let r = ui.add_enabled(!locked, line(&mut d.host).hint_text(hint));
            if r.lost_focus() && d.host.contains("://") {
                if let Ok((p, pw)) = ConnectionProfile::from_url(&d.name, d.host.trim()) {
                    let (id, name, group) = (d.id, d.name.clone(), d.group.clone());
                    *d = ConnectionProfile { id, name, group, ephemeral: false, ..p };
                    if let Some(pw) = pw {
                        self.password = Zeroizing::new(pw);
                    }
                }
            }
            ui.end_row();
            conn_auth::method_row(ui, d, locked);
            if d.auth_kind().needs_username() {
                ui.label(tr("Username"));
                ui.add(line(&mut d.username));
                ui.end_row();
            }
            // MongoDB shows it before a user name is typed.
            let mongo_password = d.engine == EngineKind::MongoDb && d.mongo.mechanism != MongoMechanism::X509;
            if d.needs_password() || mongo_password {
                ui.label(tr("Password"));
                ui.horizontal(|ui| {
                    ui.add(line(&mut *self.password).password(true).desired_width(200.0));
                    ui.checkbox(&mut d.save_password, tr("Save password")).on_hover_text(tr("Stored encrypted in the vault"));
                });
                ui.end_row();
            }
            conn_auth::option_rows(ui, d, locked);
            let has_port = d.has_port();
            ui.label(tr("Port"));
            ui.add_enabled(!locked && has_port, egui::DragValue::new(&mut d.port).range(1..=65535));
            ui.end_row();
            if !d.engine.is_sql() {
                nosql_rows(ui, d, locked);
                return;
            }
            let several = matches!(d.engine, EngineKind::MySql | EngineKind::SqlServer);
            let label = match d.engine {
                EngineKind::Oracle if d.oracle_sid => "SID",
                EngineKind::Oracle => tr("Service name"),
                _ if several => tr("Database(s)"),
                _ => tr("Database"),
            };
            ui.label(label);
            let hint = match d.engine {
                EngineKind::Postgres => "postgres",
                EngineKind::Oracle if d.oracle_sid => tr("e.g. ORCL"),
                EngineKind::Oracle => tr("e.g. FREEPDB1"),
                _ => "",
            };
            ui.add_enabled(!locked, line(&mut d.database).hint_text(hint));
            ui.end_row();
            if d.engine == EngineKind::Oracle {
                ui.label("");
                ui.add_enabled(!locked, egui::Checkbox::new(&mut d.oracle_sid, tr("Connect by SID instead of service name")));
                ui.end_row();
            }
        });
        if d.engine == EngineKind::Oracle {
            ui.horizontal_wrapped(|ui| {
                ui.label(tr("Needs Oracle Instant Client on this computer (folder: Preferences > Others)."));
                ui.hyperlink_to(tr("Download"), sqlvanta_core::engine::oracle::DOWNLOAD_PAGE);
            });
            ui.label(tr("Write the user as \"sys as sysdba\" to sign in with SYSDBA."));
        }
        if matches!(d.engine, EngineKind::MySql | EngineKind::SqlServer) {
            let note = tr("(Use ';' to separate multiple databases. Leave blank to display all)");
            ui.label(RichText::new(note).small().color(theme::muted(ui)));
        }
        conn_auth::footer(ui, d, &mut self.device);
        ui.add_space(6.0);
        if locked {
            return;
        }
        ui.horizontal(|ui| {
            if d.engine == EngineKind::MySql {
                ui.checkbox(&mut d.compress, tr("Use compressed protocol"));
                ui.add_space(12.0);
            }
            ui.checkbox(&mut d.read_only, tr("Read-only connection")).on_hover_text(tr("Block statements that change data or structure"));
        });
        if !d.engine.is_networked() || !d.engine.is_sql() {
            return;
        }
        ui.add_space(4.0);
        form_grid("conn_times").show(ui, |ui| {
            if d.engine == EngineKind::MySql {
                ui.label(tr("Session idle timeout"));
                ui.horizontal(|ui| {
                    let mut default = d.idle_timeout_secs == 0;
                    if ui.radio(default, tr("Default")).clicked() {
                        default = true;
                        d.idle_timeout_secs = 0;
                    }
                    if ui.radio(!default, "").on_hover_text(tr("Set wait_timeout for this connection")).clicked() && default {
                        d.idle_timeout_secs = 28_800;
                    }
                    // A copy: the range would otherwise turn "default" (0) into 1.
                    let mut secs = d.idle_timeout_secs.max(1);
                    let field = egui::DragValue::new(&mut secs).range(1..=31_536_000);
                    if ui.add_enabled(d.idle_timeout_secs > 0, field).changed() {
                        d.idle_timeout_secs = secs;
                    }
                    ui.label(tr("(seconds)"));
                });
                ui.end_row();
            }
            ui.label(tr("Keep-alive interval"));
            ui.horizontal(|ui| {
                ui.add(egui::DragValue::new(&mut d.keepalive_secs).range(0..=86_400))
                    .on_hover_text(tr("Ping idle query tabs this often. 0 = never."));
                ui.label(tr("(seconds)"));
            });
            ui.end_row();
        });
    }

    fn ssl_tab(&mut self, ui: &mut egui::Ui, locked: bool) {
        let d = &mut self.draft;
        let client_cert = matches!(d.engine, EngineKind::MySql | EngineKind::Postgres) || !d.engine.is_sql();
        // Their TLS libraries cannot check the certificate but not the name.
        let modes: &[SslMode] =
            if d.engine.is_sql() { &SslMode::ALL } else { &[SslMode::Disabled, SslMode::Preferred, SslMode::VerifyIdentity] };
        form_grid("ssl_form").show(ui, |ui| {
            ui.label(tr("Encryption"));
            ui.add_enabled_ui(!locked, |ui| {
                let oracle = d.engine == EngineKind::Oracle;
                let shown = if oracle && d.ssl_mode == SslMode::Preferred { SslMode::Disabled } else { d.ssl_mode };
                let engine = d.engine;
                egui::ComboBox::from_id_salt("ssl").selected_text(tr_or(shown.label_for(engine))).width(280.0).show_ui(ui, |ui| {
                    // Oracle encrypts only with a checked certificate.
                    let unchecked = [SslMode::Preferred, SslMode::Required];
                    for m in modes.iter().copied().filter(|m| !oracle || !unchecked.contains(m)) {
                        ui.selectable_value(&mut d.ssl_mode, m, tr_or(m.label_for(engine)));
                    }
                });
            });
            ui.end_row();
            if matches!(d.ssl_mode, SslMode::VerifyCa | SslMode::VerifyIdentity) {
                if d.engine == EngineKind::Oracle {
                    ui.label(tr("Wallet folder"));
                    ui.add(line(&mut d.ssl_ca_path).hint_text(tr("holds cwallet.sso (empty = client default)")));
                } else {
                    ui.label(tr("CA certificate"));
                    file_row(ui, &mut d.ssl_ca_path, tr("PEM file (empty = system roots)"), &[]);
                }
                ui.end_row();
            }
            if client_cert && d.ssl_mode != SslMode::Disabled {
                ui.label(tr("Client certificate"));
                file_row(ui, &mut d.ssl_cert_path, tr("PEM file, only for mutual TLS"), &[]);
                ui.end_row();
                ui.label(tr("Client key"));
                let hint = if d.engine == EngineKind::MongoDb { tr("PEM file (empty = in the certificate file)") } else { tr("PEM file") };
                file_row(ui, &mut d.ssl_key_path, hint, &[]);
                ui.end_row();
            }
        });
        let note = if d.engine == EngineKind::Oracle {
            tr("Oracle Instant Client does the encryption. The two Verify modes use TCPS: set the port of the TLS listener \
             (usually 2484). Disabled connects with plain TCP; a server may still ask for native network encryption.")
        } else {
            tr("The cipher is negotiated by the built-in TLS library (TLS 1.2 and 1.3); it cannot be chosen per connection.")
        };
        ui.label(RichText::new(note).small().color(theme::muted(ui)));
        if d.ssl_mode == SslMode::VerifyCa && d.ssl_ca_path.trim().is_empty() {
            let note = tr("Without a CA file (or wallet) the host name is checked too.");
            ui.label(RichText::new(note).small().color(theme::muted(ui)));
        }
        if d.tunnelled() && !d.engine.is_sql() {
            let note = tr("Through a tunnel this driver cannot check the server's host name.");
            ui.label(RichText::new(note).small().color(theme::muted(ui)));
        }
    }

    fn advanced_tab(&mut self, ui: &mut egui::Ui) {
        let d = &mut self.draft;
        let mysql = d.engine == EngineKind::MySql;
        form_grid("adv_form").show(ui, |ui| {
            ui.label(tr("Object browser colour"));
            if let Some(c) = theme::color_swatches(ui, d.color) {
                d.color = c;
            }
            ui.end_row();
            ui.label(tr("Folder"));
            ui.add(line(&mut d.group).hint_text(tr("optional, e.g. Production")));
            ui.end_row();
            if d.engine.is_networked() {
                ui.label(tr("Connect timeout"));
                ui.add(egui::DragValue::new(&mut d.connect_timeout_secs).range(1..=300).suffix(" s"));
                ui.end_row();
                if d.engine.is_sql() {
                    ui.label(tr("Pool size"));
                    ui.add(egui::DragValue::new(&mut d.pool_max).range(1..=32));
                    ui.end_row();
                }
            }
            if !mysql {
                return;
            }
            ui.label(tr("Character set"));
            let shown = if d.charset.is_empty() { "utf8mb4" } else { &d.charset };
            egui::ComboBox::from_id_salt("charset").selected_text(shown).width(120.0).show_ui(ui, |ui| {
                ui.selectable_value(&mut d.charset, String::new(), "utf8mb4");
                for c in ["utf8mb3", "latin1", "ascii", "binary"] {
                    ui.selectable_value(&mut d.charset, c.to_string(), c);
                }
            });
            ui.end_row();
            ui.label(tr("SQL mode"));
            ui.horizontal(|ui| {
                let mut global = d.sql_mode.is_none();
                if ui.checkbox(&mut global, tr("Use global value")).changed() {
                    d.sql_mode = (!global).then(String::new);
                }
                if let Some(m) = &mut d.sql_mode {
                    ui.add(line(m).hint_text(tr("empty, or e.g. ANSI,TRADITIONAL")));
                }
            });
            ui.end_row();
            ui.label(tr("Socket file"));
            ui.add_enabled_ui(cfg!(unix), |ui| {
                let hint = if cfg!(unix) { tr("instead of host and port") } else { tr("not available on Windows") };
                file_row(ui, &mut d.socket, hint, &[]);
            })
            .response
            .on_disabled_hover_text(tr("The database driver supports Unix sockets only, not Windows named pipes"));
            ui.end_row();
        });
        if !d.charset.is_empty() {
            let note = tr("A character set other than utf8mb4 is for data stored that way by older programs: text is still read and \
                        written as UTF-8 bytes, so accented letters typed here may be stored wrongly.");
            ui.label(RichText::new(note).small().color(theme::warning()));
        }
        ui.label(tr("Commands to run after connecting"));
        let a = ui.add(egui::TextEdit::multiline(&mut d.init_sql).code_editor().desired_rows(3).desired_width(f32::INFINITY));
        ui.label(tr("Notes"));
        let b = ui.add(egui::TextEdit::multiline(&mut d.notes).desired_rows(2).desired_width(f32::INFINITY));
        self.multiline_focus = a.has_focus() || b.has_focus();
    }
}

fn a_review(team: &TeamHub, r: TeamRef) -> Review {
    let found = team.attachment(r.attachment).zip(team.entry(r));
    found.map(|(a, e)| a.review(e)).unwrap_or_default()
}

/// The words the review puts where there is no value.
fn shown(value: &str) -> &str {
    if value == "none" || value == "yes" {
        tr_or(value)
    } else {
        value
    }
}

/// What changed, then everything that decides where the connection goes.
fn review_ui(ui: &mut egui::Ui, review: &Review) {
    for (label, old, new) in &review.changes {
        ui.label(
            RichText::new(tr!("Changed {label}: was “{old}”, now “{new}”", label = tr_or(label), old = shown(old), new = shown(new)))
                .strong(),
        );
    }
    egui::Grid::new("review").num_columns(2).spacing([12.0, 2.0]).show(ui, |ui| {
        for (label, value) in review.details.iter().filter(|d| d.1 != "none") {
            ui.label(RichText::new(tr_or(label)).small().color(theme::muted(ui)));
            ui.add(egui::Label::new(RichText::new(shown(value)).small()).wrap());
            ui.end_row();
        }
    });
}

/// Without the secrets held in memory, for comparing.
fn bare(p: &ConnectionProfile) -> ConnectionProfile {
    let mut p = p.clone();
    p.ssh.jumps.iter_mut().for_each(|j| j.secret = Secret::default());
    p
}

/// Room to breathe for the controls of this window.
fn roomy(ui: &mut egui::Ui) {
    let s = ui.spacing_mut();
    s.interact_size.y = 26.0;
    s.button_padding = egui::vec2(10.0, 4.0);
}

/// A one-line text field as high as the buttons beside it.
pub fn line(text: &mut dyn egui::TextBuffer) -> egui::TextEdit<'_> {
    egui::TextEdit::singleline(text).margin(egui::Margin::symmetric(8, 5))
}

/// Labels on the left, fields on the right, in line on every page.
fn form_grid(id: &str) -> egui::Grid {
    egui::Grid::new(id).num_columns(2).min_col_width(130.0).spacing([14.0, 9.0])
}

/// A tile with the initials of the database type in its colour.
fn badge(ui: &egui::Ui, rect: egui::Rect, e: EngineKind) {
    let (text, color) = match e {
        EngineKind::MySql => ("My", [0x0b, 0x6e, 0x99]),
        EngineKind::Postgres => ("Pg", [0x33, 0x67, 0x91]),
        EngineKind::SqlServer => ("MS", [0xb3, 0x2d, 0x2a]),
        EngineKind::Sqlite => ("Li", [0x4a, 0x5a, 0x70]),
        EngineKind::Oracle => ("Or", [0xb4, 0x4a, 0x12]),
        EngineKind::MongoDb => ("Mo", [0x1a, 0x7a, 0x45]),
        EngineKind::Redis => ("Re", [0xa8, 0x2a, 0x4a]),
    };
    ui.painter().rect_filled(rect, rect.width() * 0.22, theme::rgb(color));
    let font = egui::FontId::proportional(rect.width() * 0.42);
    ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, text, font, egui::Color32::WHITE);
}

/// One saved connection in the list: type, name, server and colour.
fn connection_row(ui: &mut egui::Ui, p: &ConnectionProfile, selected: bool) -> egui::Response {
    let font = ui.text_style_height(&egui::TextStyle::Body).max(16.0);
    let (rect, r) = ui.allocate_exact_size(egui::vec2(ui.available_width(), font * 2.0 + 8.0), egui::Sense::click());
    r.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, selected, &p.name));
    if ui.is_rect_visible(rect) {
        let v = ui.visuals();
        if selected {
            ui.painter().rect_filled(rect, 5.0, v.selection.bg_fill);
        } else if r.hovered() {
            ui.painter().rect_filled(rect, 5.0, v.selection.bg_fill.gamma_multiply(0.35));
        }
        if r.has_focus() {
            ui.painter().rect_stroke(rect, 5.0, egui::Stroke::new(1.5, theme::ACCENT), egui::StrokeKind::Inside);
        }
        if let Some(c) = p.color {
            let bar = egui::Rect::from_min_size(rect.left_top() + egui::vec2(1.0, 8.0), egui::vec2(3.0, rect.height() - 16.0));
            ui.painter().rect_filled(bar, 1.5, theme::rgb(c));
        }
        let tile = egui::Rect::from_min_size(rect.left_center() + egui::vec2(8.0, -14.0), egui::vec2(28.0, 28.0));
        badge(ui, tile, p.engine);
        let main = if selected { v.selection.stroke.color } else { v.strong_text_color() };
        let small = if selected { main } else { theme::muted(ui) };
        let body = egui::TextStyle::Body.resolve(ui.style()).size;
        // The port is in the tip: there is little room.
        let full = p.display_target();
        let address = full.strip_suffix(&format!(":{}", p.port)).unwrap_or(&full).to_string();
        for (dy, size, text, color) in [(4.0, body, p.name.clone(), main), (5.0 + font, body - 2.0, address, small)] {
            let mut job = egui::text::LayoutJob::simple_singleline(text, egui::FontId::proportional(size), color);
            job.wrap = egui::text::TextWrapping::truncate_at_width(rect.width() - 50.0);
            let galley = ui.painter().layout_job(job);
            ui.painter().galley(egui::pos2(rect.left() + 44.0, rect.top() + dy), galley, color);
        }
    }
    r.on_hover_text(format!("{} · {}", p.engine.label(), p.display_target()))
}

fn file_row(ui: &mut egui::Ui, value: &mut String, hint: &str, ext: &[&str]) {
    ui.horizontal(|ui| {
        ui.add(line(value).hint_text(hint));
        if ui.button("…").clicked() {
            let mut d = rfd::FileDialog::new();
            if !ext.is_empty() {
                d = d.add_filter(tr("Database"), ext).add_filter(tr("All files"), &["*"]);
            }
            if let Some(p) = d.pick_file() {
                *value = p.display().to_string();
            }
        }
    });
}

/// The rows only MongoDB and Redis have.
fn nosql_rows(ui: &mut egui::Ui, d: &mut ConnectionProfile, locked: bool) {
    let mongo = d.engine == EngineKind::MongoDb;
    ui.label(if mongo { tr("Database") } else { tr("Database number") });
    let hint = if mongo { tr("optional: opened first") } else { "0" };
    ui.add_enabled(!locked, line(&mut d.database).hint_text(hint));
    ui.end_row();
    if !mongo {
        return;
    }
    ui.label("DNS");
    ui.add_enabled(!locked, egui::Checkbox::new(&mut d.mongo.srv, tr("SRV record (mongodb+srv)")));
    ui.end_row();
    ui.label(tr("Mechanism"));
    ui.add_enabled_ui(!locked, |ui| {
        egui::ComboBox::from_id_salt("mechanism").selected_text(tr_or(d.mongo.mechanism.label())).width(280.0).show_ui(ui, |ui| {
            for m in MongoMechanism::ALL {
                ui.selectable_value(&mut d.mongo.mechanism, m, tr_or(m.label()));
            }
        });
    });
    ui.end_row();
    if d.mongo.mechanism != MongoMechanism::X509 {
        ui.label(tr("Authentication database"));
        ui.add_enabled(!locked, line(&mut d.mongo.auth_source).hint_text("admin"));
        ui.end_row();
    }
    ui.label(tr("Replica set"));
    ui.add_enabled(!locked, line(&mut d.mongo.replica_set).hint_text(tr("optional")));
    ui.end_row();
    ui.label(tr("Topology"));
    ui.add_enabled(!locked, egui::Checkbox::new(&mut d.mongo.direct, tr("Talk to this server only (direct connection)")));
    ui.end_row();
}

/// Ask for a password that is not stored in the vault.
#[derive(Default)]
pub struct PasswordPrompt {
    pub profile: Option<ConnectionProfile>,
    pub password: Zeroizing<String>,
    pub ssh: Zeroizing<String>,
    /// One per jump host.
    pub hops: Vec<Zeroizing<String>>,
}

impl PasswordPrompt {
    pub fn ui(&mut self, ctx: &egui::Context) -> Option<ManagerAction> {
        let p = self.profile.clone()?;
        self.hops.resize_with(p.ssh.jumps.len(), Default::default);
        let mut result = None;
        let mut cancel = false;
        egui::Modal::new(egui::Id::unique("pw_prompt")).show(ctx, |ui| {
            ui.heading(tr!("Connect to {name}", name = p.name));
            ui.label(p.display_target());
            ui.label(tr("Password"));
            let r = ui.add(line(&mut *self.password).password(true));
            r.request_focus();
            if p.http_tunnel.enabled {
                ui.label(tr("HTTP tunnel key"));
                ui.add(line(&mut *self.ssh).password(true));
            }
            if p.ssh.enabled {
                ui.label(if p.ssh.key_path.is_empty() { tr("SSH password") } else { tr("Key passphrase") });
                ui.add(line(&mut *self.ssh).password(true));
                for (i, (j, secret)) in p.ssh.jumps.iter().zip(&mut self.hops).enumerate() {
                    if !j.use_agent && j.secret.is_empty() {
                        let (number, host) = (i + 1, &j.host);
                        ui.label(if j.key_path.is_empty() {
                            tr!("Jump host {number} ({host}) password", number = number, host = host)
                        } else {
                            tr!("Jump host {number} ({host}) key passphrase", number = number, host = host)
                        });
                        ui.add(line(&mut **secret).password(true));
                    }
                }
            }
            ui.horizontal(|ui| {
                if ui.button(tr("Connect")).clicked() || ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    let mut with = p.clone();
                    for (j, secret) in with.ssh.jumps.iter_mut().zip(&self.hops) {
                        if !secret.is_empty() {
                            j.secret = Secret::new(secret.as_str());
                        }
                    }
                    result =
                        Some(ManagerAction::Connect(with, Some(self.password.clone()), (!self.ssh.is_empty()).then(|| self.ssh.clone())));
                }
                if ui.button(tr("Cancel")).clicked() {
                    cancel = true;
                }
            });
        });
        if result.is_some() || cancel {
            *self = Self::default();
        }
        result
    }
}
