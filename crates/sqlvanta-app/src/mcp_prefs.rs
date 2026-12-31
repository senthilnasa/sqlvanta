//! The "AI apps" page of the preferences: which connections `sqlvanta-cli mcp`
//! may give to AI apps, what to add to their configuration, and what they ran.

use crate::i18n::tr;
use std::path::Path;

use egui::{RichText, Ui};
use sqlvanta_core::config;
use sqlvanta_core::mcp::access::{self, Access, Candidate, Level};
use sqlvanta_core::mcp::activity::{self, Entry};

use crate::theme;

/// Entries of the activity log shown.
const RECENT: usize = 50;

#[derive(Default)]
pub struct AiAppsPage {
    loaded: Option<Loaded>,
    /// What the last change or copy said; true = an error.
    said: Option<(String, bool)>,
}

/// Read when the page is opened and after a change, not every frame.
struct Loaded {
    connections: Result<(Vec<Candidate>, Access), String>,
    recent: Vec<Entry>,
}

impl Loaded {
    fn read(data_dir: &Path) -> Self {
        let read = || Ok::<_, sqlvanta_core::Error>((access::candidates(data_dir)?, Access::load(data_dir)?));
        Self { connections: read().map_err(|e| e.to_string()), recent: activity::recent(data_dir, RECENT) }
    }
}

fn note(ui: &mut Ui, text: &str) {
    ui.add(egui::Label::new(RichText::new(text).small().color(theme::muted(ui))).wrap());
}

fn label(level: Level) -> &'static str {
    match level {
        Level::Off => tr("Off"),
        Level::Read => tr("Read only"),
        Level::Write => tr("Read and write"),
    }
}

impl AiAppsPage {
    pub fn ui(&mut self, ui: &mut Ui, data_dir: &Path) {
        let loaded = self.loaded.get_or_insert_with(|| Loaded::read(data_dir));
        note(ui, tr("Let AI apps such as ChatGPT, Claude, Codex, Cursor or VS Code use your databases through sqlvanta-cli (Model Context Protocol). They see only the connections you turn on here. What a query returns goes to the app and to its AI model."));
        note(ui, tr("Passwords are never given to them. They connect with passwords saved for unattended use: run sqlvanta-cli job set-password with the connection's name once."));
        ui.add_space(8.0);
        ui.label(RichText::new(tr("Connections")).strong());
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
                            Level::Write if !writable => Level::Read,
                            level => level,
                        };
                        ui.horizontal(|ui| {
                            for level in [Level::Off, Level::Read, Level::Write] {
                                let button = egui::Button::selectable(now == level, label(level));
                                let enabled = level != Level::Write || writable;
                                let why = if p.read_only { tr("This connection is read-only.") } else { tr("AI apps can only read it.") };
                                if ui.add_enabled(enabled, button).on_disabled_hover_text(why).clicked() && now != level {
                                    change = Some((p.id, p.name.clone(), level));
                                }
                            }
                        });
                        ui.end_row();
                    }
                });
                note(ui, tr("Read and write lets the AI change and delete data, as far as the database user may. A database user with few rights is the safest."));
            }
        }
        if let Some((id, name, level)) = change {
            self.said = access::set_level(data_dir, id, &name, level).err().map(|e| (e.to_string(), true));
            self.loaded = None;
        }

        ui.add_space(8.0);
        ui.separator();
        ui.label(RichText::new(tr("Set up an AI app")).strong());
        note(ui, tr("Copy the text for your app and add it to the app's configuration. SQLvanta does not change other programs' files."));
        note(ui, tr("ChatGPT desktop app: add the text to config.toml in the folder .codex of your home folder and restart ChatGPT, or enter the command under Settings, MCP servers, Add server. ChatGPT in the browser cannot reach programs on this computer."));
        let cli = std::env::current_exe().map(|e| access::cli_path(&e)).unwrap_or_else(|_| "sqlvanta-cli".into());
        let variable = std::env::var(config::ENV_DATA_DIR).ok().filter(|v| !v.trim().is_empty());
        ui.horizontal_wrapped(|ui| {
            for (app, text) in access::client_configs(&cli, variable.as_deref()) {
                if ui.button(tr!("Copy for {app}", app = app)).on_hover_text(&text).clicked() {
                    ui.ctx().copy_text(text);
                    self.said = Some((tr!("Copied the configuration for {app}.", app = app), false));
                }
            }
        });
        if let Some((said, error)) = &self.said {
            let color = if *error { theme::danger() } else { theme::success() };
            ui.add(egui::Label::new(RichText::new(said).color(color)).wrap());
        }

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
