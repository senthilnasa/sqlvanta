//! The "AI apps" page of the preferences: which connections `sqlvanta-cli mcp`
//! may give to AI apps, what to add to their configuration, and what they ran.

use crate::i18n::tr;
use std::path::Path;

use egui::{RichText, Ui};
use sqlvanta_core::jobs;
use sqlvanta_core::mcp::access::{self, Access, Candidate, Level, Rights};
use sqlvanta_core::mcp::activity::{self, Entry};
use sqlvanta_core::mcp::connect::{App, Places, Server, State};
use sqlvanta_core::vault::Vault;

use crate::runtime::{self, Task};
use crate::theme;

/// Entries of the activity log shown.
const RECENT: usize = 50;

#[derive(Default)]
pub struct AiAppsPage {
    loaded: Option<Loaded>,
    /// What the last change or copy said; true = an error.
    said: Option<(String, bool)>,
    /// An app being connected (true) or disconnected.
    work: Task<(App, bool, Result<(), String>)>,
}

/// Read when the page is opened and after a change, not every frame.
struct Loaded {
    connections: Result<(Vec<Candidate>, Access), String>,
    /// Allowed connections that no password is saved for.
    locked: Vec<uuid::Uuid>,
    /// Those with one in the system's credential store.
    opened: Vec<uuid::Uuid>,
    apps: Vec<(App, State)>,
    recent: Vec<Entry>,
}

impl Loaded {
    fn read(data_dir: &Path) -> Self {
        let read = || Ok::<_, sqlvanta_core::Error>((access::candidates(data_dir)?, Access::load(data_dir)?));
        let connections = read().map_err(|e| e.to_string());
        let (mut locked, mut opened) = (Vec::new(), Vec::new());
        for c in connections.iter().flat_map(|(list, allowed)| list.iter().filter(|c| allowed.level(c.profile.id) != Level::Off)) {
            let p = &c.profile;
            if jobs::secret::get(&jobs::secret_key(p)).is_ok_and(|s| s.is_some()) {
                opened.push(p.id);
            } else if p.needs_password() {
                locked.push(p.id);
            }
        }
        let server = Server::current();
        let places = Places::current();
        let apps = App::ALL.map(|a| (a, places.as_ref().map_or(State::Missing, |p| a.state(p, &server)))).to_vec();
        Self { connections, locked, opened, apps, recent: activity::recent(data_dir, RECENT) }
    }
}

fn note(ui: &mut Ui, text: &str) {
    ui.add(egui::Label::new(RichText::new(text).small().color(theme::muted(ui))).wrap());
}

fn label(level: Level) -> &'static str {
    match level {
        Level::Off => tr("Off"),
        Level::Read => tr("Read only"),
        Level::Write(_) => tr("Read and change"),
    }
}

impl AiAppsPage {
    /// Apps may have been installed or changed since.
    pub fn refresh(&mut self) {
        self.loaded = None;
    }

    /// The list of apps with a button for each.
    fn apps_ui(&mut self, ui: &mut Ui) {
        let Some(loaded) = &self.loaded else { return };
        let busy = self.work.is_running();
        let mut change = None;
        egui::Grid::new("prefs-mcp-apps").num_columns(3).min_col_width(130.0).spacing([16.0, 7.0]).show(ui, |ui| {
            for (app, state) in &loaded.apps {
                ui.label(app.label());
                let (text, color) = match state {
                    State::Missing => (tr("Not on this computer"), theme::muted(ui)),
                    State::Ready => (tr("Not connected"), theme::muted(ui)),
                    State::Connected => (tr("✔ Connected"), theme::success()),
                    State::Outdated => (tr("Connected to another copy"), theme::warning()),
                    State::Unreadable(_) => (tr("Its settings cannot be read"), theme::danger()),
                };
                let label = ui.label(RichText::new(text).color(color));
                if let State::Unreadable(why) = state {
                    label.on_hover_text(why);
                }
                ui.horizontal(|ui| match state {
                    State::Missing => {
                        if ui.button(tr("Get it")).on_hover_text(app.url()).clicked() {
                            ui.ctx().open_url(egui::OpenUrl::new_tab(app.url()));
                        }
                    }
                    State::Ready | State::Outdated => {
                        let name = if *state == State::Ready { tr("Connect") } else { tr("Connect to this one") };
                        let tip = tr("Adds SQLvanta to the app's settings. Everything else in them stays as it is.");
                        if ui.add_enabled(!busy, egui::Button::new(name)).on_hover_text(tip).clicked() {
                            change = Some((*app, true));
                        }
                    }
                    State::Connected => {
                        if ui.add_enabled(!busy, egui::Button::new(tr("Disconnect"))).clicked() {
                            change = Some((*app, false));
                        }
                    }
                    State::Unreadable(_) => {
                        ui.label(RichText::new(tr("Set it up by hand, below")).color(theme::muted(ui)));
                    }
                });
                ui.end_row();
            }
        });
        if let Some((app, connect)) = change {
            self.said = None;
            self.work = runtime::spawn(ui.ctx(), async move {
                // Claude Code is asked to do it itself, which takes a moment.
                let done = tokio::task::spawn_blocking(move || {
                    let places = Places::current().ok_or_else(|| "no home folder".to_string())?;
                    let done = if connect { app.connect(&places, &Server::current()) } else { app.disconnect(&places) };
                    done.map_err(|e| e.to_string())
                });
                (app, connect, done.await.unwrap_or_else(|e| Err(e.to_string())))
            });
        }
        if busy {
            ui.spinner();
        }
    }

    pub fn ui(&mut self, ui: &mut Ui, data_dir: &Path, vault: Option<&mut Vault>) {
        if self.work.poll() {
            if let Some((app, connect, done)) = self.work.take() {
                self.said = Some(match done {
                    Ok(()) if connect => (
                        tr!(
                            "{app} is connected. Close it completely and start it again, then ask it about your database.",
                            app = app.label()
                        ),
                        false,
                    ),
                    Ok(()) => (tr!("{app} is disconnected. It notices this after a restart.", app = app.label()), false),
                    Err(e) => (e, true),
                });
                self.loaded = None;
            }
        }
        self.loaded.get_or_insert_with(|| Loaded::read(data_dir));
        note(ui, tr("Ask Claude, ChatGPT or another AI app about your databases, with the plan you already have. No API key is needed."));
        ui.add_space(8.0);
        ui.label(RichText::new(tr("1. Connect your AI app")).strong());
        self.apps_ui(ui);
        if let Some((said, error)) = &self.said {
            let color = if *error { theme::danger() } else { theme::success() };
            ui.add(egui::Label::new(RichText::new(said).color(color)).wrap());
        }
        note(ui, tr("These are apps on this computer. Claude and ChatGPT in the browser cannot reach it."));
        ui.add_space(8.0);
        ui.separator();
        ui.label(RichText::new(tr("2. Choose what it may use")).strong());
        note(ui, tr("AI apps see only the connections you turn on. What a query returns goes to the app and to its AI model. They never get passwords."));
        note(ui, tr("Read only: no edit, no delete, no create, no drop. To allow some of these, choose Read and change and tick them."));
        let Some(loaded) = &self.loaded else { return };
        let mut password = None;
        let mut change = None;
        match &loaded.connections {
            Err(e) => {
                ui.colored_label(theme::danger(), e);
            }
            Ok((candidates, _)) if candidates.is_empty() => note(ui, tr("No saved connections yet.")),
            Ok((candidates, allowed)) => {
                egui::Grid::new("prefs-mcp").num_columns(3).spacing([16.0, 7.0]).show(ui, |ui| {
                    for c in candidates {
                        let p = &c.profile;
                        ui.label(&p.name);
                        ui.label(RichText::new(p.engine.label()).color(theme::muted(ui)));
                        // A read-only connection is never written to.
                        let writable = !p.read_only && p.engine.is_sql();
                        let now = match allowed.level(p.id) {
                            Level::Write(_) if !writable => Level::Read,
                            level => level,
                        };
                        ui.horizontal(|ui| {
                            // Deleting and dropping are never on unless ticked.
                            let some = Rights { edit: true, ..Rights::NONE };
                            for level in [Level::Off, Level::Read, Level::Write(some)] {
                                let same = std::mem::discriminant(&now) == std::mem::discriminant(&level);
                                let button = egui::Button::selectable(same, label(level));
                                let enabled = !matches!(level, Level::Write(_)) || writable;
                                let why = if p.read_only { tr("This connection is read-only.") } else { tr("AI apps can only read it.") };
                                if ui.add_enabled(enabled, button).on_disabled_hover_text(why).clicked() && !same {
                                    change = Some((p.id, p.name.clone(), level));
                                }
                            }
                        });
                        ui.end_row();
                        if let Level::Write(rights) = now {
                            let mut new = rights;
                            ui.label("");
                            ui.label("");
                            ui.horizontal(|ui| {
                                ui.checkbox(&mut new.edit, tr("Edit rows")).on_hover_text(tr("Add rows and change them (INSERT, UPDATE)"));
                                ui.checkbox(&mut new.delete, tr("Delete rows")).on_hover_text(tr("Delete rows and empty tables (DELETE, TRUNCATE)"));
                                ui.checkbox(&mut new.create, tr("Create tables"))
                                    .on_hover_text(tr("Create tables, views and indexes, and change their structure (CREATE, ALTER)"));
                                ui.checkbox(&mut new.drop, tr("Drop tables")).on_hover_text(tr("Drop tables, views, indexes and columns (DROP)"));
                            });
                            ui.end_row();
                            if new != rights {
                                change = Some((p.id, p.name.clone(), if new.any() { Level::Write(new) } else { Level::Read }));
                            }
                        }
                        if loaded.locked.contains(&p.id) || loaded.opened.contains(&p.id) {
                            ui.label("");
                            ui.label("");
                        if loaded.locked.contains(&p.id) {
                            let tip = tr("Copies the password from SQLvanta's vault to the credential store of your system, so that AI apps and jobs can connect while SQLvanta is closed.");
                            let saved = vault.as_ref().is_some();
                            if ui.add_enabled(saved, egui::Button::new(RichText::new(tr("⚠ Allow saved password")).color(theme::warning()))).on_hover_text(tip).clicked() {
                                password = Some((p.clone(), true));
                            }
                        } else if loaded.opened.contains(&p.id) {
                            let tip = tr("The password is in the credential store of your system, for AI apps and jobs. Removing it there keeps it in SQLvanta.");
                            if ui.button(tr("Remove password")).on_hover_text(tip).clicked() {
                                password = Some((p.clone(), false));
                            }
                        }
                            ui.end_row();
                        }
                    }
                });
                note(ui, tr("Triggers and functions in the database can change more than the statement says. A database user with few rights is the safest."));
            }
        }
        if let Some((id, name, level)) = change {
            self.said = access::set_level(data_dir, id, &name, level).err().map(|e| (e.to_string(), true));
            self.loaded = None;
        }
        if let Some((p, allow)) = password {
            let done = match (allow, vault) {
                (true, Some(v)) => jobs::store_secrets(data_dir, &p, v),
                _ => jobs::forget_secrets(&p).map(|()| true),
            };
            self.said = match done {
                Ok(true) => None,
                Ok(false) => Some((tr!("No password is saved for {name}. Save it in the connection first.", name = p.name), true)),
                Err(e) => Some((e.to_string(), true)),
            };
            self.loaded = None;
        }

        ui.add_space(8.0);
        ui.separator();
        egui::CollapsingHeader::new(tr("Set up by hand, or another app")).id_salt("prefs-mcp-manual").show(ui, |ui| self.manual_ui(ui));
        self.recent_ui(ui, data_dir);
    }

    /// The text for apps without a button.
    fn manual_ui(&mut self, ui: &mut Ui) {
        note(ui, tr("Any app that can start a local MCP server works. Copy the text and add it to the app's configuration."));
        note(ui, tr("ChatGPT desktop app: add the text to config.toml in the folder .codex of your home folder and restart ChatGPT, or enter the command under Settings, MCP servers, Add server. ChatGPT in the browser cannot reach programs on this computer."));
        let Server { cli, data_dir } = Server::current();
        ui.horizontal_wrapped(|ui| {
            for (app, text) in access::client_configs(&cli, data_dir.as_deref()) {
                if ui.button(tr!("Copy for {app}", app = app)).on_hover_text(&text).clicked() {
                    ui.ctx().copy_text(text);
                    self.said = Some((tr!("Copied the configuration for {app}.", app = app), false));
                }
            }
        });
    }

    fn recent_ui(&mut self, ui: &mut Ui, data_dir: &Path) {
        ui.add_space(8.0);
        ui.separator();
        ui.horizontal(|ui| {
            ui.label(RichText::new(tr("Recent activity")).strong());
            if ui.small_button(tr("Refresh")).clicked() {
                self.loaded = None;
            }
        });
        let Some(loaded) = &self.loaded else { return };
        if loaded.recent.is_empty() {
            note(ui, tr("Nothing yet."));
            return;
        }
        for e in &loaded.recent {
            let outcome = match &e.error {
                Some(error) => error.clone(),
                None => trn!("{rows} row(s)", "{rows} row(s)", e.rows, rows = e.rows),
            };
            let head = format!("{}  {}  {}  {}", e.time, e.connection, e.tool, e.statement.replace('\n', " "));
            ui.add(egui::Label::new(RichText::new(head).small()).truncate()).on_hover_text(format!("{}\n\n{outcome}", e.statement));
            if e.error.is_some() {
                ui.add(egui::Label::new(RichText::new(outcome).small().color(theme::warning())).truncate());
            }
        }
        note(ui, &tr!("Kept in {path}", path = activity::path(data_dir).display()));
    }
}
