//! Connection manager dialog: saved profiles, editing, testing.

use egui::RichText;
use sqlvanta_core::engine::Session;
use sqlvanta_core::profile::{ConnectionProfile, EngineKind, SslMode};
use sqlvanta_core::store::ProfileStore;
use sqlvanta_core::vault::Vault;
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::runtime::{self, Task};
use crate::theme;

pub enum ManagerAction {
    /// Connect to this profile with these secrets (db password, ssh secret).
    Connect(ConnectionProfile, Option<Zeroizing<String>>, Option<Zeroizing<String>>),
}

pub struct ConnectionManager {
    pub open: bool,
    selected: Option<Uuid>,
    draft: ConnectionProfile,
    password: Zeroizing<String>,
    ssh_secret: Zeroizing<String>,
    tab: usize,
    naming: bool,
    naming_open: bool,
    multiline_focus: bool,
    test: Task<Result<String, String>>,
    test_result: Option<Result<String, String>>,
    error: Option<String>,
    search: String,
    confirm_delete: bool,
    /// Centre the window the next time it is drawn with a known screen size.
    center_pending: bool,
    was_open: bool,
}

impl Default for ConnectionManager {
    fn default() -> Self {
        Self {
            open: false,
            selected: None,
            draft: ConnectionProfile::default(),
            password: Zeroizing::new(String::new()),
            ssh_secret: Zeroizing::new(String::new()),
            tab: 0,
            naming: false,
            naming_open: false,
            multiline_focus: false,
            test: Task::idle(),
            test_result: None,
            error: None,
            search: String::new(),
            confirm_delete: false,
            center_pending: true,
            was_open: false,
        }
    }
}

impl ConnectionManager {
    pub fn show_new(&mut self) {
        self.open = true;
        self.new_profile();
    }

    fn new_profile(&mut self) {
        self.selected = None;
        self.draft = ConnectionProfile::default();
        self.password = Zeroizing::new(String::new());
        self.ssh_secret = Zeroizing::new(String::new());
        self.confirm_delete = false;
        self.naming = false;
        self.naming_open = false;
        self.test_result = None;
        self.error = None;
    }

    fn select(&mut self, p: &ConnectionProfile, vault: Option<&Vault>) {
        self.selected = Some(p.id);
        self.draft = p.clone();
        self.password =
            Zeroizing::new(vault.and_then(|v| v.get(&p.id.to_string()).ok().flatten()).map(|s| s.to_string()).unwrap_or_default());
        self.ssh_secret =
            Zeroizing::new(vault.and_then(|v| v.get(&format!("{}:ssh", p.id)).ok().flatten()).map(|s| s.to_string()).unwrap_or_default());
        self.confirm_delete = false;
        self.naming = false;
        self.naming_open = false;
        self.test_result = None;
        self.error = None;
    }

    fn save(&mut self, store: &mut ProfileStore, vault: Option<&mut Vault>) -> Result<(), String> {
        self.draft.validate().map_err(|e| e.to_string())?;
        if let Some(v) = vault {
            let key = self.draft.id.to_string();
            if self.draft.save_password && !self.password.is_empty() {
                v.set(&key, &self.password).map_err(|e| e.to_string())?;
            } else {
                v.remove(&key).map_err(|e| e.to_string())?;
            }
            let skey = format!("{}:ssh", self.draft.id);
            if self.draft.ssh.enabled && self.draft.save_password && !self.ssh_secret.is_empty() {
                v.set(&skey, &self.ssh_secret).map_err(|e| e.to_string())?;
            } else {
                v.remove(&skey).map_err(|e| e.to_string())?;
            }
        }
        store.upsert(self.draft.clone());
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
        let mut action = None;
        let mut open = self.open;
        let mut cancel = false;
        let screen = ctx.content_rect();
        let mut window = egui::Window::new("Connect to a server");
        let size = egui::vec2(700.0f32.min(screen.width() - 40.0), 470.0f32.min(screen.height() - 40.0));
        if self.center_pending && screen.width() > 300.0 {
            window = window.current_pos(screen.center() - size / 2.0);
            self.center_pending = false;
        }
        window.id(egui::Id::unique("conn_manager")).open(&mut open).fixed_size(size).collapsible(false).resizable(false).show(ctx, |ui| {
            ui.set_min_size(size);
            ui.horizontal_top(|ui| {
                self.artwork(ui, egui::vec2(150.0, size.y - 46.0));
                ui.vertical(|ui| {
                    ui.set_min_height(size.y - 46.0);
                    self.buttons(ui, store, vault.as_deref_mut(), toasts);
                    ui.add_space(6.0);
                    self.picker(ui, store, vault.as_deref());
                    ui.add_space(8.0);
                    self.tabs(ui);
                    match (&self.error, &self.test_result) {
                        (Some(e), _) | (None, Some(Err(e))) => {
                            ui.colored_label(theme::DANGER, e);
                        }
                        (None, Some(Ok(m))) => {
                            ui.colored_label(theme::SUCCESS, m);
                        }
                        _ => {}
                    }
                });
            });
            ui.separator();
            let enter = ui.input(|i| i.key_pressed(egui::Key::Enter)) && !self.multiline_focus;
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let big = egui::vec2(130.0, 24.0);
                if ui.add_enabled(!self.test.is_running(), egui::Button::new("Test connection").min_size(big)).clicked() {
                    self.start_test(ctx);
                }
                if self.test.is_running() {
                    ui.spinner();
                }
                if ui.add(egui::Button::new("Cancel").min_size(big)).clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                    cancel = true;
                }
                let connect = ui.add(egui::Button::new("Connect").min_size(big).stroke(egui::Stroke::new(1.5, theme::ACCENT)));
                if connect.clicked() || enter {
                    match self.save(store, vault) {
                        Ok(()) => action = Some(self.connect_action()),
                        Err(e) => self.error = Some(e),
                    }
                }
            });
        });
        open &= !cancel;
        self.open = open && action.is_none();
        action
    }

    fn connect_action(&self) -> ManagerAction {
        let pw = (!self.password.is_empty()).then(|| self.password.clone());
        let ssh = (!self.ssh_secret.is_empty()).then(|| self.ssh_secret.clone());
        ManagerAction::Connect(self.draft.clone(), pw, ssh)
    }

    fn start_test(&mut self, ctx: &egui::Context) {
        self.test_result = None;
        self.error = None;
        let p = self.draft.clone();
        let pw = (!self.password.is_empty()).then(|| self.password.to_string());
        let ssh = (!self.ssh_secret.is_empty()).then(|| self.ssh_secret.to_string());
        self.test = runtime::spawn(ctx, async move {
            let r = Session::test_with_ssh(&p, pw.as_deref(), ssh.as_deref()).await.map_err(|e| e.to_string())?;
            Ok(format!(
                "Connected to {} as {} — {:.0} ms connect, {:.1} ms ping{}",
                r.info.label(),
                r.info.current_user,
                r.connect_time.as_secs_f64() * 1000.0,
                r.ping_time.as_secs_f64() * 1000.0,
                if r.info.tls { ", TLS" } else { "" }
            ))
        });
    }

    /// Brand panel on the left of the dialog.
    fn artwork(&self, ui: &mut egui::Ui, size: egui::Vec2) {
        let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
        let dark = ui.visuals().dark_mode;
        ui.painter().rect_filled(rect, 3.0, theme::strip(dark));
        if let Some(logo) = crate::assets::logo_texture(ui.ctx()) {
            let r = egui::Rect::from_center_size(rect.center() - egui::vec2(0.0, 50.0), egui::vec2(92.0, 92.0));
            egui::Image::new(&logo).paint_at(ui, r);
        }
        let text = |dy: f32, t: &str, s: f32| {
            let font = egui::FontId::proportional(s);
            ui.painter().text(rect.center() + egui::vec2(0.0, dy), egui::Align2::CENTER_CENTER, t, font, egui::Color32::WHITE);
        };
        text(22.0, "SQLvanta", 20.0);
        text(64.0, "MySQL · MariaDB", 12.0);
        text(82.0, "PostgreSQL · SQLite", 12.0);
        text(100.0, "SQL Server", 12.0);
    }

    fn buttons(&mut self, ui: &mut egui::Ui, store: &mut ProfileStore, mut vault: Option<&mut Vault>, toasts: &mut crate::toast::Toasts) {
        let saved = self.selected.is_some();
        ui.horizontal(|ui| {
            let mut b = |on: bool, t: &str| ui.add_enabled(on, egui::Button::new(t).min_size(egui::vec2(92.0, 22.0))).clicked();
            if b(true, "New…") {
                self.new_profile();
                self.naming = true;
            }
            if b(saved, "Clone…") {
                self.draft.id = Uuid::new_v4();
                self.draft.ephemeral = false;
                self.draft.name = format!("{} (copy)", self.draft.name);
                self.selected = None;
                self.naming = true;
            }
            if b(true, "Save") {
                match self.save(store, vault.as_deref_mut()) {
                    Ok(()) => toasts.success(format!("Saved “{}”", self.draft.name)),
                    Err(e) => self.error = Some(e),
                }
            }
            if b(saved, "Rename…") {
                self.naming = true;
            }
            if b(saved, "Delete") {
                self.confirm_delete = true;
            }
        });
        if self.confirm_delete {
            ui.horizontal(|ui| {
                ui.label(format!("Delete “{}” and its saved password?", self.draft.name));
                if ui.button(RichText::new("Delete").color(theme::DANGER)).clicked() {
                    if let Some(id) = self.selected {
                        store.remove(id);
                        if let Err(e) = store.save() {
                            self.error = Some(e.to_string());
                        }
                        if let Some(v) = vault {
                            let _ = v.remove(&id.to_string());
                            let _ = v.remove(&format!("{id}:ssh"));
                        }
                        self.new_profile();
                    }
                    self.confirm_delete = false;
                }
                if ui.button("Keep").clicked() {
                    self.confirm_delete = false;
                }
            });
        }
    }

    /// Saved connections list, or the name field while naming one.
    fn picker(&mut self, ui: &mut egui::Ui, store: &ProfileStore, vault: Option<&Vault>) {
        let mut pick = None;
        ui.horizontal(|ui| {
            if self.naming || self.selected.is_none() {
                ui.label("Connection name");
                let r = ui.add(egui::TextEdit::singleline(&mut self.draft.name).desired_width(220.0));
                if std::mem::take(&mut self.naming) && !r.has_focus() {
                    r.request_focus();
                    self.naming_open = true;
                }
                if self.naming_open && r.lost_focus() {
                    self.naming_open = false;
                }
                self.naming = self.naming_open && self.selected.is_some();
            } else {
                ui.label("Saved connections");
            }
            let shown = match self.selected {
                Some(_) => self.draft.name.clone(),
                None => format!("{} saved", store.profiles.len()),
            };
            egui::ComboBox::from_id_salt("saved").selected_text(shown).width(ui.available_width() - 34.0).height(360.0).show_ui(ui, |ui| {
                if store.profiles.len() > 8 {
                    ui.add(egui::TextEdit::singleline(&mut self.search).hint_text("Search"));
                }
                let q = self.search.to_lowercase();
                let mut groups: std::collections::BTreeMap<&str, Vec<&ConnectionProfile>> = Default::default();
                for p in store.profiles.iter().filter(|p| p.name.to_lowercase().contains(&q) || p.host.contains(&self.search)) {
                    groups.entry(&p.group).or_default().push(p);
                }
                for (g, list) in groups {
                    if !g.is_empty() {
                        ui.label(RichText::new(g).strong());
                    }
                    for p in list {
                        let mut text = RichText::new(format!("{} {}", engine_icon(p.engine), p.name));
                        if let Some(c) = p.color {
                            text = text.color(theme::rgb(c));
                        }
                        if ui.selectable_label(self.selected == Some(p.id), text).on_hover_text(p.display_target()).clicked() {
                            pick = Some(p.clone());
                        }
                    }
                }
                if store.profiles.is_empty() {
                    ui.label(RichText::new("No saved connections yet.").color(theme::muted(ui)));
                }
            });
        });
        if let Some(p) = pick {
            self.select(&p, vault);
        }
    }

    fn tabs(&mut self, ui: &mut egui::Ui) {
        use crate::widgets::strip::{strip, StripEvent, StripTab};
        let net = self.draft.engine.is_networked();
        let names: Vec<&str> = if net { vec!["Server", "SSH", "SSL", "Advanced"] } else { vec!["Server", "Advanced"] };
        self.tab = self.tab.min(names.len() - 1);
        let list: Vec<StripTab> =
            names.iter().map(|n| StripTab { icon: None, label: n.to_string(), tip: String::new(), closable: false, color: None }).collect();
        let fill = ui.visuals().widgets.noninteractive.bg_fill;
        if let Some(StripEvent::Select(i)) = strip(ui, egui::Id::unique("conn-tabs"), &list, self.tab, false, fill, &mut |_, _| {}) {
            self.tab = i;
        }
        let line = ui.visuals().widgets.noninteractive.bg_stroke;
        self.multiline_focus = false;
        egui::Frame::new().stroke(line).inner_margin(10.0).show(ui, |ui| {
            ui.set_min_size(egui::vec2(ui.available_width(), 270.0));
            match names[self.tab] {
                "Server" => self.server_tab(ui),
                "SSH" => self.ssh_tab(ui),
                "SSL" => self.ssl_tab(ui),
                _ => self.advanced_tab(ui),
            }
        });
    }

    fn server_tab(&mut self, ui: &mut egui::Ui) {
        let d = &mut self.draft;
        egui::Grid::new("conn_form").num_columns(2).spacing([12.0, 7.0]).show(ui, |ui| {
            ui.label("Database type");
            let before = d.engine;
            egui::ComboBox::from_id_salt("engine").selected_text(d.engine.label()).width(220.0).show_ui(ui, |ui| {
                for e in EngineKind::ALL {
                    ui.selectable_value(&mut d.engine, e, format!("{} {}", engine_icon(e), e.label()));
                }
            });
            if before != d.engine {
                d.port = d.engine.default_port();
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
                ui.label("Database file");
                file_row(ui, &mut d.host, "", &["db", "sqlite", "sqlite3"]);
                ui.end_row();
                return;
            }
            ui.label("Host address");
            let r = ui.add(egui::TextEdit::singleline(&mut d.host).hint_text("name, address or a mysql:// style URL"));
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
            ui.label("Username");
            ui.text_edit_singleline(&mut d.username);
            ui.end_row();
            ui.label("Password");
            ui.horizontal(|ui| {
                ui.add(egui::TextEdit::singleline(&mut *self.password).password(true).desired_width(180.0));
                ui.checkbox(&mut d.save_password, "Save password").on_hover_text("Stored encrypted in the vault");
            });
            ui.end_row();
            ui.label("Port");
            ui.add(egui::DragValue::new(&mut d.port).range(1..=65535));
            ui.end_row();
            ui.label("Database");
            let hint = if d.engine == EngineKind::Postgres { "postgres" } else { "leave blank to show all" };
            ui.add(egui::TextEdit::singleline(&mut d.database).hint_text(hint));
            ui.end_row();
        });
        ui.add_space(8.0);
        ui.checkbox(&mut d.read_only, "Read-only connection").on_hover_text("Block statements that change data or structure");
    }

    fn ssh_tab(&mut self, ui: &mut egui::Ui) {
        let d = &mut self.draft;
        ui.checkbox(&mut d.ssh.enabled, "Use SSH tunneling");
        ui.add_space(4.0);
        ui.add_enabled_ui(d.ssh.enabled, |ui| {
            egui::Grid::new("ssh_form").num_columns(2).spacing([12.0, 7.0]).show(ui, |ui| {
                ui.label("SSH host address");
                ui.text_edit_singleline(&mut d.ssh.host);
                ui.end_row();
                ui.label("SSH port");
                ui.add(egui::DragValue::new(&mut d.ssh.port).range(1..=65535));
                ui.end_row();
                ui.label("SSH username");
                ui.text_edit_singleline(&mut d.ssh.username);
                ui.end_row();
                ui.label("Private key file");
                file_row(ui, &mut d.ssh.key_path, "empty = use a password", &[]);
                ui.end_row();
                ui.label(if d.ssh.key_path.is_empty() { "SSH password" } else { "Key passphrase" });
                ui.add(egui::TextEdit::singleline(&mut *self.ssh_secret).password(true));
                ui.end_row();
            });
            let note = "The host on the Server tab is looked up from the SSH server. New host keys are remembered; a changed key blocks the connection.";
            ui.label(RichText::new(note).small().color(theme::muted(ui)));
        });
    }

    fn ssl_tab(&mut self, ui: &mut egui::Ui) {
        let d = &mut self.draft;
        egui::Grid::new("ssl_form").num_columns(2).spacing([12.0, 7.0]).show(ui, |ui| {
            ui.label("Encryption");
            egui::ComboBox::from_id_salt("ssl").selected_text(d.ssl_mode.label()).width(220.0).show_ui(ui, |ui| {
                for m in SslMode::ALL {
                    ui.selectable_value(&mut d.ssl_mode, m, m.label());
                }
            });
            ui.end_row();
            if matches!(d.ssl_mode, SslMode::VerifyCa | SslMode::VerifyIdentity) {
                ui.label("CA certificate");
                file_row(ui, &mut d.ssl_ca_path, "PEM file (empty = system roots)", &[]);
                ui.end_row();
            }
        });
    }

    fn advanced_tab(&mut self, ui: &mut egui::Ui) {
        let d = &mut self.draft;
        egui::Grid::new("adv_form").num_columns(2).spacing([12.0, 7.0]).show(ui, |ui| {
            ui.label("Colour");
            ui.horizontal(|ui| {
                if ui.selectable_label(d.color.is_none(), "none").clicked() {
                    d.color = None;
                }
                for c in theme::TAG_COLORS {
                    let (rect, r) = ui.allocate_exact_size(egui::vec2(18.0, 18.0), egui::Sense::click());
                    ui.painter().rect_filled(rect, 4.0, theme::rgb(c));
                    if d.color == Some(c) {
                        let st = egui::Stroke::new(2.0, ui.visuals().strong_text_color());
                        ui.painter().rect_stroke(rect, 4.0, st, egui::StrokeKind::Outside);
                    }
                    if r.clicked() {
                        d.color = Some(c);
                    }
                }
            });
            ui.end_row();
            ui.label("Folder");
            ui.add(egui::TextEdit::singleline(&mut d.group).hint_text("optional, e.g. Production"));
            ui.end_row();
            if d.engine.is_networked() {
                ui.label("Connect timeout");
                ui.add(egui::DragValue::new(&mut d.connect_timeout_secs).range(1..=300).suffix(" s"));
                ui.end_row();
                ui.label("Pool size");
                ui.add(egui::DragValue::new(&mut d.pool_max).range(1..=32));
                ui.end_row();
            }
        });
        ui.label("Commands to run after connecting");
        let a = ui.add(egui::TextEdit::multiline(&mut d.init_sql).code_editor().desired_rows(3).desired_width(f32::INFINITY));
        ui.label("Notes");
        let b = ui.add(egui::TextEdit::multiline(&mut d.notes).desired_rows(2).desired_width(f32::INFINITY));
        self.multiline_focus = a.has_focus() || b.has_focus();
    }
}

fn file_row(ui: &mut egui::Ui, value: &mut String, hint: &str, ext: &[&str]) {
    ui.horizontal(|ui| {
        ui.add(egui::TextEdit::singleline(value).hint_text(hint));
        if ui.button("…").clicked() {
            let mut d = rfd::FileDialog::new();
            if !ext.is_empty() {
                d = d.add_filter("Database", ext).add_filter("All files", &["*"]);
            }
            if let Some(p) = d.pick_file() {
                *value = p.display().to_string();
            }
        }
    });
}

pub fn engine_icon(e: EngineKind) -> &'static str {
    match e {
        EngineKind::MySql => "🐬",
        EngineKind::Postgres => "🐘",
        EngineKind::SqlServer => "🖥",
        EngineKind::Sqlite => "🗄",
    }
}

/// Ask for a password that is not stored in the vault.
#[derive(Default)]
pub struct PasswordPrompt {
    pub profile: Option<ConnectionProfile>,
    pub password: Zeroizing<String>,
    pub ssh: Zeroizing<String>,
}

impl PasswordPrompt {
    pub fn ui(&mut self, ctx: &egui::Context) -> Option<ManagerAction> {
        let p = self.profile.clone()?;
        let mut result = None;
        let mut cancel = false;
        egui::Modal::new(egui::Id::unique("pw_prompt")).show(ctx, |ui| {
            ui.heading(format!("Connect to {}", p.name));
            ui.label(p.display_target());
            ui.label("Password");
            let r = ui.add(egui::TextEdit::singleline(&mut *self.password).password(true));
            r.request_focus();
            if p.ssh.enabled {
                ui.label(if p.ssh.key_path.is_empty() { "SSH password" } else { "Key passphrase" });
                ui.add(egui::TextEdit::singleline(&mut *self.ssh).password(true));
            }
            ui.horizontal(|ui| {
                if ui.button("Connect").clicked() || ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    result = Some(ManagerAction::Connect(
                        p.clone(),
                        Some(self.password.clone()),
                        (!self.ssh.is_empty()).then(|| self.ssh.clone()),
                    ));
                }
                if ui.button("Cancel").clicked() {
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
