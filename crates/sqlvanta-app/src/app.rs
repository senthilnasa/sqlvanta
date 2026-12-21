//! Application shell: login, menu bar, explorer, tabs, status bar, dialogs.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use egui::{Key, Modifiers, RichText};
use sqlvanta_core::config::{Settings, Theme};
use sqlvanta_core::engine::Session;
use sqlvanta_core::profile::{profiles_from_env, ConnectionProfile};
use sqlvanta_core::store::{History, ProfileStore};
use sqlvanta_core::vault::Vault;
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::connections::{ConnectionManager, ManagerAction, PasswordPrompt};
use crate::explorer::Explorer;
use crate::login::{Login, LoginResult};
use crate::runtime::{self, Task};
use crate::tabs::{query::QueryTab, table::TableTab, Action, AppCtx, ServerHandle, TabView};
use crate::theme;
use crate::toast::Toasts;

type ConnectTask = Task<Result<(ConnectionProfile, Session), String>>;
/// Result message, outcome, and the explorer node to refresh.
type SqlTask = Task<(String, Result<String, String>, Option<(Uuid, Option<String>)>)>;

struct PendingConfirm {
    title: String,
    message: String,
    confirm_label: String,
    danger: bool,
    then: Action,
}

pub struct SqlVantaApp {
    data_dir: PathBuf,
    settings: Settings,
    settings_open: bool,
    vault: Option<Vault>,
    login: Login,
    profiles: ProfileStore,
    env_passwords: HashMap<Uuid, Zeroizing<String>>,
    history: History,
    servers: HashMap<Uuid, ServerHandle>,
    connecting: Vec<(String, ConnectTask)>,
    explorer: Explorer,
    tabs: Vec<Box<dyn TabView>>,
    active: usize,
    query_counter: usize,
    manager: ConnectionManager,
    pw_prompt: PasswordPrompt,
    toasts: Toasts,
    scheduler: crate::tabs::schedules::Scheduler,
    confirm: Option<PendingConfirm>,
    sql_tasks: Vec<SqlTask>,
    close_request: Option<usize>,
    last_activity: Instant,
    applied_theme: Option<(Theme, u32)>,
    show_shortcuts: bool,
    show_about: bool,
    devshot: Option<crate::devshot::DevShot>,
    dev_connect: bool,
    dev_open: Option<String>,
}

impl SqlVantaApp {
    pub fn new(cc: &eframe::CreationContext<'_>, data_dir: PathBuf) -> Self {
        let mut settings = Settings::load(&data_dir).unwrap_or_default();
        settings.sanitize();
        theme::install_fonts(&cc.egui_ctx);
        theme::apply(&cc.egui_ctx, settings.theme, settings.font_size);
        let mut profiles = ProfileStore::load(&data_dir).unwrap_or_else(|e| {
            tracing::error!("cannot load connections: {e}");
            ProfileStore::load(&std::env::temp_dir()).expect("empty store")
        });
        let mut env_passwords = HashMap::new();
        for (p, pw) in profiles_from_env() {
            if let Some(pw) = pw {
                env_passwords.insert(p.id, Zeroizing::new(pw));
            }
            profiles.upsert(p);
        }
        let mut vault = None;
        if let Some(pw) = crate::devshot::dev_var("SQLVANTA_DEV_UNLOCK") {
            vault = if sqlvanta_core::vault::exists(&data_dir) {
                Vault::unlock(&data_dir, &pw).ok()
            } else {
                Vault::create(&data_dir, &pw, sqlvanta_core::vault::Cost::default()).ok()
            };
        }
        let history =
            History::load(&data_dir, settings.history_limit).unwrap_or_else(|_| History::load(&std::env::temp_dir(), 10).expect("history"));
        Self {
            data_dir,
            settings,
            settings_open: false,
            vault,
            login: Login::default(),
            profiles,
            env_passwords,
            history,
            servers: HashMap::new(),
            connecting: Vec::new(),
            explorer: Explorer::default(),
            tabs: Vec::new(),
            active: 0,
            query_counter: 0,
            manager: ConnectionManager::default(),
            pw_prompt: PasswordPrompt::default(),
            toasts: Toasts::default(),
            scheduler: crate::tabs::schedules::Scheduler::new(),
            confirm: None,
            sql_tasks: Vec::new(),
            close_request: None,
            last_activity: Instant::now(),
            applied_theme: None,
            show_shortcuts: false,
            show_about: false,
            devshot: crate::devshot::DevShot::from_env(),
            dev_connect: crate::devshot::dev_var("SQLVANTA_DEV_CONNECT").is_some(),
            dev_open: crate::devshot::dev_var("SQLVANTA_DEV_OPEN"),
        }
    }

    fn connect(
        &mut self,
        ctx: &egui::Context,
        profile: ConnectionProfile,
        password: Option<Zeroizing<String>>,
        ssh: Option<Zeroizing<String>>,
    ) {
        if self.servers.contains_key(&profile.id) {
            self.toasts.info(format!("{} is already connected", profile.name));
            return;
        }
        // Resolve secrets from the vault or environment when not supplied.
        let password = password.or_else(|| self.env_passwords.get(&profile.id).cloned()).or_else(|| {
            self.vault.as_ref().and_then(|v| v.get(&profile.id.to_string()).ok().flatten()).map(|s| Zeroizing::new(s.to_string()))
        });
        let ssh = ssh.or_else(|| {
            self.vault.as_ref().and_then(|v| v.get(&format!("{}:ssh", profile.id)).ok().flatten()).map(|s| Zeroizing::new(s.to_string()))
        });
        if password.is_none() && !profile.save_password && profile.engine.is_networked() {
            self.pw_prompt.profile = Some(profile);
            return;
        }
        let name = profile.name.clone();
        self.connecting.push((
            name,
            runtime::spawn(ctx, async move {
                let s =
                    Session::connect_with_ssh(profile.clone(), password.as_deref().map(|s| s.as_str()), ssh.as_deref().map(|s| s.as_str()))
                        .await
                        .map_err(|e| e.to_string())?;
                Ok((profile, s))
            }),
        ));
    }

    fn open_query(&mut self, server: Uuid, database: Option<String>, sql: String) {
        let Some(s) = self.servers.get(&server).cloned() else { return };
        self.query_counter += 1;
        let db = database.or_else(|| (!s.session.profile().database.is_empty()).then(|| s.session.profile().database.clone()));
        self.add_tab(Box::new(QueryTab::new(s, db, sql, self.query_counter)));
    }

    fn add_tab(&mut self, tab: Box<dyn TabView>) {
        if let Some(k) = tab.key() {
            if let Some(i) = self.tabs.iter().position(|t| t.key().as_deref() == Some(k.as_str())) {
                self.active = i;
                return;
            }
        }
        self.tabs.push(tab);
        self.active = self.tabs.len() - 1;
    }

    fn handle_actions(&mut self, ctx: &egui::Context, actions: Vec<Action>) {
        for a in actions {
            match a {
                Action::OpenTab(t) => self.add_tab(t),
                Action::OpenQuery { server, database, sql } => self.open_query(server, database, sql),
                Action::OpenTable { server, database, table, is_view } => {
                    if let Some(s) = self.servers.get(&server).cloned() {
                        self.add_tab(Box::new(TableTab::new(s, database, table, is_view, self.settings.page_size)));
                    }
                }
                Action::Refresh { server, database } => self.explorer.refresh(server, database.as_deref()),
                Action::RunSql { server, database, statements, success, refresh } => {
                    let Some(s) = self.servers.get(&server) else { continue };
                    if s.session.profile().read_only {
                        self.toasts.error("This connection is read-only.");
                        continue;
                    }
                    let session = s.session.clone();
                    let db = database.clone();
                    self.sql_tasks.push(runtime::spawn(ctx, async move {
                        let r = async {
                            let mut c = session.conn().await.map_err(|e| e.to_string())?;
                            if let Some(d) = &db {
                                let _ = c.use_database(d).await;
                            }
                            for st in &statements {
                                let out = c.execute_script(st, &Default::default(), &Default::default(), |_, _| {}).await;
                                if let Some(err) = out.iter().find_map(|o| o.error.clone()) {
                                    return Err(err);
                                }
                            }
                            Ok(())
                        }
                        .await;
                        (success, r.map(|_| String::new()), refresh.then_some((server, database)))
                    }));
                }
                Action::Confirm { title, message, confirm_label, danger, then } => {
                    self.confirm = Some(PendingConfirm { title, message, confirm_label, danger, then: *then });
                }
                Action::Disconnect(id) => {
                    if let Some(s) = self.servers.remove(&id) {
                        self.tabs.retain(|t| t.server() != Some(id));
                        self.active = self.active.min(self.tabs.len().saturating_sub(1));
                        self.explorer.forget(id);
                        if let Ok(session) = Arc::try_unwrap(s.session) {
                            runtime::detach(async move { session.disconnect().await });
                        }
                        self.toasts.info(format!("Disconnected from {}", s.name));
                    }
                }
            }
        }
    }

    fn poll(&mut self) {
        let mut i = 0;
        while i < self.connecting.len() {
            if let Some(r) = self.connecting[i].1.take() {
                let name = self.connecting.remove(i).0;
                match r {
                    Ok((profile, session)) => {
                        let info = session.info().label();
                        let id = profile.id;
                        self.servers
                            .insert(id, ServerHandle { id, name: profile.name.clone(), session: Arc::new(session), color: profile.color });
                        self.toasts.success(format!("Connected to {name} ({info})"));
                        if self.tabs.is_empty() {
                            self.open_query(id, None, String::new());
                        }
                    }
                    Err(e) => self.toasts.error(format!("{name}: {e}")),
                }
            } else {
                i += 1;
            }
        }
        let mut i = 0;
        while i < self.sql_tasks.len() {
            if let Some((msg, r, refresh)) = self.sql_tasks[i].take() {
                self.sql_tasks.remove(i);
                match r {
                    Ok(_) => self.toasts.success(msg),
                    Err(e) => self.toasts.error(e),
                }
                if let Some((s, d)) = refresh {
                    self.explorer.refresh(s, d.as_deref());
                    if d.is_some() {
                        self.explorer.refresh(s, None);
                    }
                }
            } else {
                i += 1;
            }
        }
    }

    fn menu_bar(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        egui::MenuBar::new().ui(ui, |ui| {
            ui.menu_button("File", |ui| {
                if ui.button("🔌 Connect…  Ctrl+N").clicked() {
                    self.manager.open = true;
                    ui.close();
                }
                let active_server = self.active_server();
                if ui.add_enabled(active_server.is_some(), egui::Button::new("🖹 New query  Ctrl+T")).clicked() {
                    if let Some(s) = active_server {
                        actions.push(Action::OpenQuery { server: s, database: None, sql: String::new() });
                    }
                    ui.close();
                }
                if ui.add_enabled(active_server.is_some(), egui::Button::new("📂 Open SQL file…")).clicked() {
                    if let (Some(s), Some(p)) = (active_server, rfd::FileDialog::new().add_filter("SQL", &["sql", "txt"]).pick_file()) {
                        match std::fs::read_to_string(&p) {
                            Ok(text) => {
                                if let Some(h) = self.servers.get(&s).cloned() {
                                    self.query_counter += 1;
                                    self.add_tab(Box::new(QueryTab::new(h, None, String::new(), self.query_counter).with_file(p, text)));
                                }
                            }
                            Err(e) => self.toasts.error(format!("Cannot open: {e}")),
                        }
                    }
                    ui.close();
                }
                ui.separator();
                if ui.button("⚙ Settings").clicked() {
                    self.settings_open = true;
                    ui.close();
                }
                if ui.button("🔒 Lock vault").clicked() {
                    self.lock();
                    ui.close();
                }
                ui.separator();
                if ui.button("Quit").clicked() {
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                }
            });
            ui.menu_button("Tools", |ui| {
                let s = self.active_server().and_then(|id| self.servers.get(&id).cloned());
                ui.add_enabled_ui(s.is_some(), |ui| {
                    if let Some(s) = s {
                        let caps = s.session.capabilities();
                        if caps.users && ui.button("👥 Users & privileges").clicked() {
                            actions.push(Action::OpenTab(Box::new(crate::tabs::users::UsersTab::new(s.clone()))));
                            ui.close();
                        }
                        if caps.processlist && ui.button("⚙ Process list").clicked() {
                            actions.push(Action::OpenTab(Box::new(crate::tabs::processes::ProcessTab::new(s.clone()))));
                            ui.close();
                        }
                        if ui.button("📈 Server dashboard").clicked() {
                            actions.push(Action::OpenTab(Box::new(crate::tabs::dashboard::DashboardTab::new(s.clone()))));
                            ui.close();
                        }
                        if caps.backup && ui.button("💾 Backup / restore").clicked() {
                            actions.push(Action::OpenTab(Box::new(crate::tabs::backup::BackupTab::new(s.clone(), None))));
                            ui.close();
                        }
                        if caps.schema_compare && ui.button("⬌ Schema & data compare").clicked() {
                            actions.push(Action::OpenTab(Box::new(crate::tabs::compare::CompareTab::new(s.clone(), None))));
                            ui.close();
                        }
                        let db = s.session.profile().database.clone();
                        if ui.button("🔗 ER diagram").clicked() {
                            actions.push(Action::OpenTab(Box::new(crate::tabs::er::ErTab::new(s.clone(), db.clone()))));
                            ui.close();
                        }
                        if ui.button("🔧 Visual query builder").clicked() {
                            actions.push(Action::OpenTab(Box::new(crate::tabs::builder::QueryBuilderTab::new(s.clone(), db))));
                            ui.close();
                        }
                    }
                });
                ui.separator();
                if ui.button("⏰ Scheduled backups").clicked() {
                    actions.push(Action::OpenTab(Box::new(crate::tabs::schedules::SchedulesTab::new())));
                    ui.close();
                }
                if ui.button("✂ Snippets").clicked() {
                    actions.push(Action::OpenTab(Box::new(crate::tabs::snippets::SnippetsTab::new(self.active_server()))));
                    ui.close();
                }
            });
            ui.menu_button("View", |ui| {
                for (t, l) in [(Theme::Dark, "Dark theme"), (Theme::Light, "Light theme"), (Theme::System, "System theme")] {
                    if ui.radio(self.settings.theme == t, l).clicked() {
                        self.settings.theme = t;
                        let _ = self.settings.save(&self.data_dir);
                    }
                }
                ui.separator();
                if ui.button("A+  Larger font  Ctrl+=").clicked() {
                    self.settings.font_size = (self.settings.font_size + 1.0).min(32.0);
                }
                if ui.button("A−  Smaller font  Ctrl+-").clicked() {
                    self.settings.font_size = (self.settings.font_size - 1.0).max(8.0);
                }
            });
            ui.menu_button("Help", |ui| {
                if ui.button("⌨ Keyboard shortcuts").clicked() {
                    self.show_shortcuts = true;
                    ui.close();
                }
                if ui.button("About SQLvanta").clicked() {
                    self.show_about = true;
                    ui.close();
                }
            });
        });
    }

    fn active_server(&self) -> Option<Uuid> {
        self.tabs.get(self.active).and_then(|t| t.server()).or_else(|| self.servers.keys().next().copied())
    }

    fn lock(&mut self) {
        let ids: Vec<Uuid> = self.servers.keys().copied().collect();
        let mut actions = Vec::new();
        for id in ids {
            actions.push(Action::Disconnect(id));
        }
        self.handle_actions(&egui::Context::default(), actions);
        self.vault = None;
        self.tabs.clear();
    }

    fn tab_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal_wrapped(|ui| {
            let mut close = None;
            for (i, t) in self.tabs.iter().enumerate() {
                let selected = i == self.active;
                let color = t.server().and_then(|s| self.servers.get(&s)).and_then(|s| s.color);
                let mut text = RichText::new(format!("{} {}", t.icon(), t.title()));
                if selected {
                    text = text.strong();
                }
                let frame = egui::Frame::new()
                    .inner_margin(egui::Margin::symmetric(6, 3))
                    .corner_radius(egui::CornerRadius { nw: 6, ne: 6, sw: 0, se: 0 })
                    .fill(if selected { ui.visuals().extreme_bg_color } else { ui.visuals().faint_bg_color });
                let shown = frame.show(ui, |ui| {
                    ui.horizontal(|ui| {
                        if let Some(c) = color {
                            let (rect, _) = ui.allocate_exact_size(egui::vec2(4.0, 14.0), egui::Sense::hover());
                            ui.painter().rect_filled(rect, 1.0, theme::rgb(c));
                        }
                        let l = ui.add(egui::Label::new(text).sense(egui::Sense::click()));
                        let x = ui.add(egui::Button::new(RichText::new("✖").small()).frame(false));
                        (l, x)
                    })
                    .inner
                });
                if selected {
                    let rect = shown.response.rect;
                    ui.painter().line_segment(
                        [rect.left_top() + egui::vec2(4.0, 0.0), rect.right_top() - egui::vec2(4.0, 0.0)],
                        egui::Stroke::new(2.0, theme::ACCENT),
                    );
                }
                let r = shown.inner;
                if r.0.clicked() {
                    self.active = i;
                }
                if r.1.clicked() || r.0.middle_clicked() {
                    close = Some(i);
                }
            }
            if let Some(i) = close {
                self.request_close(i);
            }
        });
    }

    fn request_close(&mut self, i: usize) {
        if self.tabs.get(i).map(|t| t.dirty()).unwrap_or(false) {
            self.close_request = Some(i);
        } else {
            self.close_tab(i);
        }
    }

    fn close_tab(&mut self, i: usize) {
        if i < self.tabs.len() {
            self.tabs.remove(i);
            if self.active >= self.tabs.len() {
                self.active = self.tabs.len().saturating_sub(1);
            } else if self.active > i {
                self.active -= 1;
            }
        }
    }

    fn status_bar(&self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            if let Some(s) = self.active_server().and_then(|id| self.servers.get(&id)) {
                let info = s.session.info();
                ui.label(RichText::new("⏺").color(theme::SUCCESS));
                ui.label(format!("{} — {} — {}", s.name, info.label(), s.session.profile().display_target()));
                if info.tls {
                    ui.label(RichText::new("🔒 TLS").color(theme::SUCCESS)).on_hover_text("Encrypted connection");
                } else if s.session.profile().engine.is_networked() {
                    ui.label(RichText::new("🔓 plain").color(theme::WARNING)).on_hover_text("The connection is not encrypted");
                }
                if s.session.profile().ssh.enabled {
                    ui.label("🔐 SSH");
                }
                if s.session.profile().read_only {
                    ui.label(RichText::new("read-only").color(theme::WARNING));
                }
            } else {
                ui.label(RichText::new("○ Not connected").color(theme::muted(ui)));
            }
            if !self.connecting.is_empty() {
                ui.spinner();
                ui.label(format!("Connecting to {}…", self.connecting.iter().map(|c| c.0.as_str()).collect::<Vec<_>>().join(", ")));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(RichText::new(format!("v{}", env!("CARGO_PKG_VERSION"))).small().color(theme::muted(ui)));
                ui.label(RichText::new(format!("{} connection(s)", self.servers.len())).small().color(theme::muted(ui)));
            });
        });
    }

    fn settings_ui(&mut self, ctx: &egui::Context) {
        if !self.settings_open {
            return;
        }
        let mut open = true;
        let mut changed = false;
        egui::Window::new("Settings").open(&mut open).collapsible(false).resizable(false).show(ctx, |ui| {
            let s = &mut self.settings;
            egui::Grid::new("settings").num_columns(2).spacing([16.0, 8.0]).show(ui, |ui| {
                ui.label("Theme");
                ui.horizontal(|ui| {
                    changed |= ui.selectable_value(&mut s.theme, Theme::Dark, "Dark").changed();
                    changed |= ui.selectable_value(&mut s.theme, Theme::Light, "Light").changed();
                    changed |= ui.selectable_value(&mut s.theme, Theme::System, "System").changed();
                });
                ui.end_row();
                ui.label("Font size");
                changed |= ui.add(egui::Slider::new(&mut s.font_size, 9.0..=24.0)).changed();
                ui.end_row();
                ui.label("Result row limit");
                changed |=
                    ui.add(egui::DragValue::new(&mut s.result_row_limit).range(0..=10_000_000)).on_hover_text("0 = unlimited").changed();
                ui.end_row();
                ui.label("Rows per page");
                changed |= ui.add(egui::DragValue::new(&mut s.page_size).range(10..=100_000)).changed();
                ui.end_row();
                ui.label("Statement timeout (s)");
                changed |= ui
                    .add(egui::DragValue::new(&mut s.query_timeout_secs).range(0..=86_400))
                    .on_hover_text("0 = none. Applies to new query tabs.")
                    .changed();
                ui.end_row();
                ui.label("Safety");
                changed |= ui.checkbox(&mut s.confirm_destructive, "Confirm DROP / TRUNCATE / DELETE or UPDATE without WHERE").changed();
                ui.end_row();
                ui.label("Scripts");
                changed |= ui.checkbox(&mut s.stop_on_error, "Stop at the first error").changed();
                ui.end_row();
                ui.label("Editor");
                changed |= ui.checkbox(&mut s.show_line_numbers, "Line numbers").changed();
                ui.end_row();
                ui.label("Auto-lock (min)");
                changed |= ui
                    .add(egui::DragValue::new(&mut s.auto_lock_minutes).range(0..=1440))
                    .on_hover_text("Lock the vault and disconnect after this much inactivity. 0 = never.")
                    .changed();
                ui.end_row();
                ui.label("History entries");
                changed |= ui.add(egui::DragValue::new(&mut s.history_limit).range(10..=100_000)).changed();
                ui.end_row();
            });
            ui.separator();
            ui.label(RichText::new(format!("Data folder: {}", self.data_dir.display())).small().color(theme::muted(ui)));
        });
        if changed {
            self.settings.sanitize();
            if let Err(e) = self.settings.save(&self.data_dir) {
                self.toasts.error(format!("Cannot save settings: {e}"));
            }
        }
        self.settings_open = open;
    }

    fn dialogs(&mut self, ctx: &egui::Context, actions: &mut Vec<Action>) {
        if let Some(c) = &self.confirm {
            let mut decision = None;
            egui::Modal::new(egui::Id::unique("confirm")).show(ctx, |ui| {
                ui.set_max_width(480.0);
                ui.heading(if c.danger { RichText::new(format!("⚠ {}", c.title)).color(theme::DANGER) } else { RichText::new(&c.title) });
                ui.add_space(4.0);
                ui.label(&c.message);
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    let b = egui::Button::new(if c.danger {
                        RichText::new(&c.confirm_label).color(theme::DANGER)
                    } else {
                        RichText::new(&c.confirm_label)
                    });
                    if ui.add(b).clicked() {
                        decision = Some(true);
                    }
                    if ui.button("Cancel").clicked() || ui.input(|i| i.key_pressed(Key::Escape)) {
                        decision = Some(false);
                    }
                });
            });
            match decision {
                Some(true) => {
                    if let Some(c) = self.confirm.take() {
                        actions.push(c.then);
                    }
                }
                Some(false) => self.confirm = None,
                None => {}
            }
        }
        if let Some(i) = self.close_request {
            let title = self.tabs.get(i).map(|t| t.title()).unwrap_or_default();
            let mut decision = None;
            egui::Modal::new(egui::Id::unique("close_tab")).show(ctx, |ui| {
                ui.heading("Unsaved changes");
                ui.label(format!("“{title}” has unsaved changes. Close it anyway?"));
                ui.horizontal(|ui| {
                    if ui.button(RichText::new("Discard and close").color(theme::DANGER)).clicked() {
                        decision = Some(true);
                    }
                    if ui.button("Cancel").clicked() {
                        decision = Some(false);
                    }
                });
            });
            match decision {
                Some(true) => {
                    self.close_request = None;
                    self.close_tab(i);
                }
                Some(false) => self.close_request = None,
                None => {}
            }
        }
        if self.show_shortcuts {
            egui::Window::new("Keyboard shortcuts").open(&mut self.show_shortcuts).collapsible(false).show(ctx, |ui| {
                egui::Grid::new("keys").striped(true).show(ui, |ui| {
                    for (k, d) in [
                        ("Ctrl+N", "Connection manager"),
                        ("Ctrl+T", "New query tab"),
                        ("Ctrl+W", "Close tab"),
                        ("Ctrl+Tab / Ctrl+Shift+Tab", "Next / previous tab"),
                        ("Ctrl+Enter, F9", "Run statement at cursor (or selection)"),
                        ("Ctrl+Shift+Enter, F5", "Run whole script"),
                        ("Esc", "Cancel running query"),
                        ("Ctrl+Space", "Autocomplete"),
                        ("Ctrl+Shift+F", "Format SQL"),
                        ("Ctrl+E", "Explain"),
                        ("Ctrl+S", "Save file / save grid changes"),
                        ("F2", "Edit grid cell"),
                        ("Delete", "Mark selected rows for deletion"),
                        ("Ctrl+C", "Copy cell / rows"),
                        ("Ctrl+= / Ctrl+-", "Font size"),
                    ] {
                        ui.label(RichText::new(k).monospace().strong());
                        ui.label(d);
                        ui.end_row();
                    }
                });
            });
        }
        if self.show_about {
            egui::Window::new("About").open(&mut self.show_about).collapsible(false).resizable(false).show(ctx, |ui| {
                ui.heading("SQLvanta");
                ui.label(format!("Version {}", env!("CARGO_PKG_VERSION")));
                ui.label("A fast, native database client for MySQL, MariaDB, PostgreSQL, SQL Server and SQLite, written in Rust.");
                ui.hyperlink("https://sqlvanta.senthilnasa.me");
                ui.label("MIT licensed.");
            });
        }
    }
}

impl eframe::App for SqlVantaApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if let Some(d) = &mut self.devshot {
            d.frame(&ctx);
        }
        let key = (self.settings.theme, (self.settings.font_size * 10.0) as u32);
        if self.applied_theme != Some(key) {
            theme::apply(&ctx, self.settings.theme, self.settings.font_size);
            self.applied_theme = Some(key);
        }

        // Login screen until the vault is unlocked.
        if self.vault.is_none() {
            if let Some(LoginResult::Unlocked(v)) = self.login.ui(ui, &self.data_dir) {
                self.vault = Some(v);
                self.last_activity = Instant::now();
                if self.profiles.profiles.is_empty() {
                    self.manager.show_new();
                } else {
                    self.manager.open = true;
                }
            }
            self.toasts.show(&ctx);
            return;
        }

        // Auto-lock after inactivity.
        if ctx.input(|i| !i.events.is_empty() || i.pointer.is_moving()) {
            self.last_activity = Instant::now();
        }
        if self.settings.auto_lock_minutes > 0 && self.last_activity.elapsed().as_secs() > self.settings.auto_lock_minutes * 60 {
            self.lock();
            self.toasts.info("The vault was locked after inactivity.");
            return;
        }

        self.poll();
        if std::mem::take(&mut self.dev_connect) {
            for p in self.profiles.profiles.clone() {
                if p.ephemeral {
                    self.connect(&ctx, p, None, None);
                }
            }
        }
        self.scheduler.tick(&ctx, &self.servers, &self.data_dir, &mut self.toasts);
        let mut actions: Vec<Action> = Vec::new();
        if let Some(target) = self.dev_open.clone() {
            // First environment profile that connected, once all attempts finished.
            let first = self.profiles.profiles.iter().find(|p| self.servers.contains_key(&p.id)).map(|p| p.id);
            if let (true, Some(id)) = (self.connecting.is_empty(), first) {
                self.dev_open = None;
                let s = self.servers[&id].clone();
                let db = s.session.profile().database.clone();
                if let Some(sql) = target.strip_prefix("query:") {
                    actions.push(Action::OpenQuery { server: id, database: None, sql: sql.into() });
                } else if let Some(d) = target.strip_prefix("er:") {
                    actions.push(Action::OpenTab(Box::new(crate::tabs::er::ErTab::new(s, d.into()))));
                } else if target == "dashboard" {
                    actions.push(Action::OpenTab(Box::new(crate::tabs::dashboard::DashboardTab::new(s))));
                } else if target == "builder" {
                    actions.push(Action::OpenTab(Box::new(crate::tabs::builder::QueryBuilderTab::new(s, db))));
                } else if target == "connections" {
                    self.manager.open = true;
                } else if let Some((d, t)) = target.split_once('.') {
                    actions.push(Action::OpenTable { server: id, database: d.into(), table: t.into(), is_view: false });
                }
            }
        }

        // Global shortcuts.
        let (new_conn, new_query, close, next, prev, bigger, smaller) = ctx.input_mut(|i| {
            (
                i.consume_key(Modifiers::COMMAND, Key::N),
                i.consume_key(Modifiers::COMMAND, Key::T),
                i.consume_key(Modifiers::COMMAND, Key::W),
                i.consume_key(Modifiers::COMMAND, Key::Tab),
                i.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::Tab),
                i.consume_key(Modifiers::COMMAND, Key::Equals) || i.consume_key(Modifiers::COMMAND, Key::Plus),
                i.consume_key(Modifiers::COMMAND, Key::Minus),
            )
        });
        if new_conn {
            self.manager.open = true;
        }
        if new_query {
            if let Some(s) = self.active_server() {
                actions.push(Action::OpenQuery { server: s, database: None, sql: String::new() });
            }
        }
        if close && !self.tabs.is_empty() {
            self.request_close(self.active);
        }
        if next && !self.tabs.is_empty() {
            self.active = (self.active + 1) % self.tabs.len();
        }
        if prev && !self.tabs.is_empty() {
            self.active = (self.active + self.tabs.len() - 1) % self.tabs.len();
        }
        if bigger {
            self.settings.font_size = (self.settings.font_size + 1.0).min(32.0);
        }
        if smaller {
            self.settings.font_size = (self.settings.font_size - 1.0).max(8.0);
        }

        egui::Panel::top("menu").frame(theme::chrome_frame(&ctx)).show(ui, |ui| {
            self.menu_bar(ui, &mut actions);
            ui.horizontal(|ui| {
                if ui.button(RichText::new("🔌 Connect").strong()).on_hover_text("Ctrl+N").clicked() {
                    self.manager.open = true;
                }
                // Quick-connect to saved profiles.
                ui.menu_button("Saved ⏷", |ui| {
                    let profiles = self.profiles.profiles.clone();
                    for p in profiles {
                        let connected = self.servers.contains_key(&p.id);
                        if ui
                            .add_enabled(!connected, egui::Button::new(format!("{} {}", crate::connections::engine_icon(p.engine), p.name)))
                            .clicked()
                        {
                            self.connect(&ctx, p, None, None);
                            ui.close();
                        }
                    }
                });
                if let Some(s) = self.active_server() {
                    if ui.button("🖹 New query").on_hover_text("Ctrl+T").clicked() {
                        actions.push(Action::OpenQuery { server: s, database: None, sql: String::new() });
                    }
                }
            });
        });
        egui::Panel::bottom("status").frame(theme::chrome_frame(&ctx)).show(ui, |ui| self.status_bar(ui));
        egui::Panel::left("explorer")
            .frame(theme::chrome_frame(&ctx).inner_margin(egui::Margin::symmetric(8, 6)))
            .resizable(true)
            .default_size(280.0)
            .min_size(180.0)
            .show(ui, |ui| {
                ui.add_space(4.0);
                ui.label(RichText::new("EXPLORER").small().strong().color(theme::muted(ui)));
                self.explorer.ui(ui, &self.servers, &mut actions, &mut self.toasts);
            });
        egui::CentralPanel::default().show(ui, |ui| {
            if self.tabs.is_empty() {
                ui.vertical_centered(|ui| {
                    ui.add_space(ui.available_height() * 0.3);
                    ui.label(RichText::new("SQLvanta").size(28.0).strong().color(theme::ACCENT));
                    ui.label(
                        RichText::new("Connect to a server (Ctrl+N), then double-click a table or open a query tab (Ctrl+T).")
                            .color(theme::muted(ui)),
                    );
                });
                return;
            }
            self.tab_bar(ui);
            ui.separator();
            let dark = theme::is_dark(self.settings.theme, &ctx);
            let mut actx = AppCtx {
                settings: &self.settings,
                servers: &self.servers,
                history: &mut self.history,
                toasts: &mut self.toasts,
                actions: &mut actions,
                data_dir: &self.data_dir,
                dark,
            };
            if let Some(tab) = self.tabs.get_mut(self.active) {
                ui.push_id(self.active, |ui| tab.ui(ui, &mut actx));
            }
        });

        if let Some(ManagerAction::Connect(p, pw, ssh)) = self.manager.ui(&ctx, &mut self.profiles, self.vault.as_mut(), &mut self.toasts) {
            self.connect(&ctx, p, pw, ssh);
        }
        if let Some(ManagerAction::Connect(p, pw, ssh)) = self.pw_prompt.ui(&ctx) {
            self.connect(&ctx, p, pw, ssh);
        }
        self.settings_ui(&ctx);
        self.dialogs(&ctx, &mut actions);
        self.handle_actions(&ctx, actions);
        self.toasts.show(&ctx);
    }

    fn save(&mut self, _storage: &mut dyn eframe::Storage) {
        let _ = self.settings.save(&self.data_dir);
    }
}
