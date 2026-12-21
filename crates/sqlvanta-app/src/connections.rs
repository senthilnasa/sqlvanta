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
    password_changed: bool,
    ssh_changed: bool,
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
            password_changed: false,
            ssh_changed: false,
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
        self.password_changed = false;
        self.ssh_changed = false;
        self.test_result = None;
        self.error = None;
    }

    fn select(&mut self, p: &ConnectionProfile, vault: Option<&Vault>) {
        self.selected = Some(p.id);
        self.draft = p.clone();
        self.password = Zeroizing::new(
            vault
                .and_then(|v| v.get(&p.id.to_string()).ok().flatten())
                .map(|s| s.to_string())
                .unwrap_or_default(),
        );
        self.ssh_secret = Zeroizing::new(
            vault
                .and_then(|v| v.get(&format!("{}:ssh", p.id)).ok().flatten())
                .map(|s| s.to_string())
                .unwrap_or_default(),
        );
        self.password_changed = false;
        self.ssh_changed = false;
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

    pub fn ui(&mut self, ctx: &egui::Context, store: &mut ProfileStore, mut vault: Option<&mut Vault>, toasts: &mut crate::toast::Toasts) -> Option<ManagerAction> {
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
        let screen = ctx.content_rect();
        let mut window = egui::Window::new("Connections");
        if self.center_pending && screen.width() > 300.0 {
            let size = egui::vec2(820.0f32.min(screen.width() - 40.0), 560.0f32.min(screen.height() - 40.0));
            window = window.current_pos(screen.center() - size / 2.0);
            self.center_pending = false;
        }
        window
            .id(egui::Id::unique("conn_manager"))
            .open(&mut open)
            .default_size([820.0, 560.0])

            .collapsible(false)
            .show(ctx, |ui| {
                egui::Panel::left("conn_list").resizable(true).default_size(230.0).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        if ui.button("➕ New").clicked() {
                            self.new_profile();
                        }
                        if ui.button("⬆ Import URL").on_hover_text("Create from mysql://, postgres://, sqlserver:// or sqlite:// URL in the clipboard field").clicked() {
                            self.error = Some("Paste a URL in the Host field and press Tab — or type it below.".into());
                        }
                    });
                    ui.add(egui::TextEdit::singleline(&mut self.search).hint_text("Search"));
                    ui.separator();
                    egui::ScrollArea::vertical().show(ui, |ui| {
                        let mut groups: std::collections::BTreeMap<String, Vec<ConnectionProfile>> = Default::default();
                        for p in &store.profiles {
                            if self.search.is_empty() || p.name.to_lowercase().contains(&self.search.to_lowercase()) || p.host.contains(&self.search) {
                                groups.entry(p.group.clone()).or_default().push(p.clone());
                            }
                        }
                        for (g, list) in groups {
                            if !g.is_empty() {
                                ui.label(RichText::new(format!("📁 {g}")).strong());
                            }
                            for p in list {
                                let mut text = RichText::new(format!("{} {}", engine_icon(p.engine), p.name));
                                if let Some(c) = p.color {
                                    text = text.color(theme::rgb(c));
                                }
                                let r = ui.selectable_label(self.selected == Some(p.id), text).on_hover_text(p.display_target());
                                if r.clicked() {
                                    let v = vault.as_deref();
                                    self.select(&p, v);
                                }
                                if r.double_clicked() {
                                    action = Some(self.connect_action(vault.as_deref()));
                                }
                            }
                        }
                        if store.profiles.is_empty() {
                            ui.label(RichText::new("No saved connections yet.").color(theme::muted(ui)));
                        }
                    });
                });
                egui::CentralPanel::default().show(ui, |ui| {
                    egui::ScrollArea::vertical().show(ui, |ui| self.form(ui));
                    ui.separator();
                    if let Some(e) = &self.error {
                        ui.colored_label(theme::DANGER, e);
                    }
                    match &self.test_result {
                        Some(Ok(m)) => {
                            ui.colored_label(theme::SUCCESS, format!("✔ {m}"));
                        }
                        Some(Err(e)) => {
                            ui.colored_label(theme::DANGER, format!("✖ {e}"));
                        }
                        None => {}
                    }
                    ui.horizontal(|ui| {
                        if ui.add_enabled(!self.test.is_running(), egui::Button::new("🔌 Test")).clicked() {
                            self.test_result = None;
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
                        if self.test.is_running() {
                            ui.spinner();
                        }
                        if ui.button("💾 Save").clicked() {
                            match self.save(store, vault.as_deref_mut()) {
                                Ok(()) => toasts.success(format!("Saved “{}”", self.draft.name)),
                                Err(e) => self.error = Some(e),
                            }
                        }
                        if ui.button(RichText::new("▶ Connect").color(theme::SUCCESS)).clicked() {
                            if let Err(e) = self.draft.validate() {
                                self.error = Some(e.to_string());
                            } else {
                                if self.selected.is_some() || !self.draft.name.is_empty() {
                                    if let Err(e) = self.save(store, vault.as_deref_mut()) {
                                        self.error = Some(e);
                                        return;
                                    }
                                }
                                action = Some(self.connect_action(vault.as_deref()));
                            }
                        }
                        if self.selected.is_some() {
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if self.confirm_delete {
                                    if ui.button(RichText::new("Really delete").color(theme::DANGER)).clicked() {
                                        if let Some(id) = self.selected {
                                            store.remove(id);
                                            let _ = store.save();
                                            if let Some(v) = vault.as_deref_mut() {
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
                                } else if ui.button("🗑 Delete").clicked() {
                                    self.confirm_delete = true;
                                }
                                if ui.button("🗐 Duplicate").clicked() {
                                    self.draft.id = Uuid::new_v4();
                                    self.draft.name = format!("{} (copy)", self.draft.name);
                                    self.selected = None;
                                }
                            });
                        }
                    });
                });
            });
        self.open = open && action.is_none();
        action
    }

    fn connect_action(&self, _vault: Option<&Vault>) -> ManagerAction {
        let pw = (!self.password.is_empty()).then(|| self.password.clone());
        let ssh = (!self.ssh_secret.is_empty()).then(|| self.ssh_secret.clone());
        ManagerAction::Connect(self.draft.clone(), pw, ssh)
    }

    fn form(&mut self, ui: &mut egui::Ui) {
        let d = &mut self.draft;
        egui::Grid::new("conn_form").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
            ui.label("Name");
            ui.text_edit_singleline(&mut d.name);
            ui.end_row();
            ui.label("Engine");
            let before = d.engine;
            egui::ComboBox::from_id_salt("engine").selected_text(d.engine.label()).show_ui(ui, |ui| {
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
            ui.label("Folder");
            ui.add(egui::TextEdit::singleline(&mut d.group).hint_text("optional, e.g. Production"));
            ui.end_row();
            if d.engine == EngineKind::Sqlite {
                ui.label("Database file");
                ui.horizontal(|ui| {
                    ui.text_edit_singleline(&mut d.host);
                    if ui.button("…").clicked() {
                        if let Some(p) = rfd::FileDialog::new().add_filter("SQLite", &["db", "sqlite", "sqlite3"]).pick_file() {
                            d.host = p.display().to_string();
                        }
                    }
                });
                ui.end_row();
            } else {
                ui.label("Host");
                let r = ui.text_edit_singleline(&mut d.host);
                if r.lost_focus() && d.host.contains("://") {
                    if let Ok((p, pw)) = ConnectionProfile::from_url(&d.name, d.host.trim()) {
                        let (id, name, group) = (d.id, d.name.clone(), d.group.clone());
                        *d = ConnectionProfile { id, name, group, ephemeral: false, ..p };
                        if let Some(pw) = pw {
                            self.password = Zeroizing::new(pw);
                            self.password_changed = true;
                        }
                    }
                }
                ui.end_row();
                ui.label("Port");
                ui.add(egui::DragValue::new(&mut d.port).range(1..=65535));
                ui.end_row();
                ui.label("User");
                ui.text_edit_singleline(&mut d.username);
                ui.end_row();
                ui.label("Password");
                ui.horizontal(|ui| {
                    if ui.add(egui::TextEdit::singleline(&mut *self.password).password(true)).changed() {
                        self.password_changed = true;
                    }
                    ui.checkbox(&mut d.save_password, "Save in vault");
                });
                ui.end_row();
                ui.label(if d.engine == EngineKind::Postgres { "Database" } else { "Default database" });
                ui.add(egui::TextEdit::singleline(&mut d.database).hint_text(if d.engine == EngineKind::Postgres { "postgres" } else { "optional" }));
                ui.end_row();
                ui.label("SSL / TLS");
                egui::ComboBox::from_id_salt("ssl").selected_text(d.ssl_mode.label()).show_ui(ui, |ui| {
                    for m in SslMode::ALL {
                        ui.selectable_value(&mut d.ssl_mode, m, m.label());
                    }
                });
                ui.end_row();
                if matches!(d.ssl_mode, SslMode::VerifyCa | SslMode::VerifyIdentity) {
                    ui.label("CA certificate");
                    ui.horizontal(|ui| {
                        ui.add(egui::TextEdit::singleline(&mut d.ssl_ca_path).hint_text("PEM file (empty = system roots)"));
                        if ui.button("…").clicked() {
                            if let Some(p) = rfd::FileDialog::new().pick_file() {
                                d.ssl_ca_path = p.display().to_string();
                            }
                        }
                    });
                    ui.end_row();
                }
                ui.label("Timeout (s)");
                ui.add(egui::DragValue::new(&mut d.connect_timeout_secs).range(1..=300));
                ui.end_row();
            }
            ui.label("Read-only");
            ui.checkbox(&mut d.read_only, "Block statements that modify data or schema");
            ui.end_row();
            ui.label("Colour");
            ui.horizontal(|ui| {
                if ui.selectable_label(d.color.is_none(), "none").clicked() {
                    d.color = None;
                }
                for c in theme::TAG_COLORS {
                    let (rect, r) = ui.allocate_exact_size(egui::vec2(18.0, 18.0), egui::Sense::click());
                    ui.painter().rect_filled(rect, 4.0, theme::rgb(c));
                    if d.color == Some(c) {
                        ui.painter().rect_stroke(rect, 4.0, egui::Stroke::new(2.0, ui.visuals().strong_text_color()), egui::StrokeKind::Outside);
                    }
                    if r.clicked() {
                        d.color = Some(c);
                    }
                }
            });
            ui.end_row();
        });

        if d.engine.is_networked() {
            ui.add_space(6.0);
            ui.collapsing("SSH tunnel", |ui| {
                ui.checkbox(&mut d.ssh.enabled, "Connect through an SSH server");
                ui.add_enabled_ui(d.ssh.enabled, |ui| {
                    egui::Grid::new("ssh_form").num_columns(2).show(ui, |ui| {
                        ui.label("SSH host");
                        ui.text_edit_singleline(&mut d.ssh.host);
                        ui.end_row();
                        ui.label("SSH port");
                        ui.add(egui::DragValue::new(&mut d.ssh.port).range(1..=65535));
                        ui.end_row();
                        ui.label("SSH user");
                        ui.text_edit_singleline(&mut d.ssh.username);
                        ui.end_row();
                        ui.label("Private key");
                        ui.horizontal(|ui| {
                            ui.add(egui::TextEdit::singleline(&mut d.ssh.key_path).hint_text("empty = password auth"));
                            if ui.button("…").clicked() {
                                if let Some(p) = rfd::FileDialog::new().pick_file() {
                                    d.ssh.key_path = p.display().to_string();
                                }
                            }
                        });
                        ui.end_row();
                        ui.label(if d.ssh.key_path.is_empty() { "SSH password" } else { "Key passphrase" });
                        if ui.add(egui::TextEdit::singleline(&mut *self.ssh_secret).password(true)).changed() {
                            self.ssh_changed = true;
                        }
                        ui.end_row();
                    });
                    ui.label(RichText::new("The host above is resolved from the SSH server. First-seen host keys are trusted and remembered; a changed key blocks the connection.").small().color(theme::muted(ui)));
                });
            });
            ui.collapsing("Advanced", |ui| {
                ui.label("SQL run after connecting (one statement per line or ;-separated):");
                ui.add(egui::TextEdit::multiline(&mut d.init_sql).code_editor().desired_rows(3).desired_width(f32::INFINITY));
                ui.horizontal(|ui| {
                    ui.label("Pool size");
                    ui.add(egui::DragValue::new(&mut d.pool_max).range(1..=32));
                });
                ui.label("Notes");
                ui.add(egui::TextEdit::multiline(&mut d.notes).desired_rows(2).desired_width(f32::INFINITY));
            });
        }
    }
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
