//! The Preferences dialog, with the tabs General, Power tools, Fonts &
//! colours, Editor, Others, Assistant, Security and AI apps.

use crate::i18n::{mark, tr, LANGUAGES};
use std::path::Path;

use egui::{RichText, Ui};
use sqlvanta_core::config::{AreaFont, Settings, StartTab, Theme};
use sqlvanta_core::vault::{Cost, Vault};
use zeroize::Zeroizing;

use crate::login;
use crate::theme::{self, Area};
use crate::widgets::strip::{strip, StripEvent, StripTab};

const TABS: [&str; 8] = [
    mark("General"),
    mark("Power tools"),
    mark("Fonts & colours"),
    mark("Editor"),
    mark("Others"),
    mark("Assistant"),
    mark("Security"),
    mark("AI apps"),
];
/// Index of the assistant's page.
pub const ASSISTANT_TAB: usize = 5;
/// Index of the page for AI apps.
const AI_APPS_TAB: usize = 7;

#[derive(Default)]
pub struct Preferences {
    pub open: bool,
    pub tab: usize,
    assistant: crate::assistant_prefs::AssistantPage,
    security: Security,
    ai_apps: crate::mcp_prefs::AiAppsPage,
}

/// The Security page: auto-lock and changing the master password.
#[derive(Default)]
struct Security {
    current: Zeroizing<String>,
    new: Zeroizing<String>,
    repeated: Zeroizing<String>,
    visible: bool,
    /// Outcome of the last change.
    result: Option<Result<(), String>>,
}

impl Security {
    fn ui(&mut self, ui: &mut Ui, s: &mut Settings, data_dir: &Path, vault: Option<&mut Vault>) {
        grid(ui, "prefs-security", |ui| {
            ui.label(tr("Lock after inactivity"));
            ui.add(
                egui::DragValue::new(&mut s.auto_lock_minutes)
                    .range(0..=1440)
                    .custom_formatter(|v, _| match v as u32 {
                        0 => tr("never").into(),
                        1 => tr("1 minute").into(),
                        n => tr!("{n} minutes", n = n),
                    })
                    .custom_parser(|t| {
                        t.split_whitespace().next().and_then(|t| if t == "never" || t == tr("never") { Some(0.0) } else { t.parse().ok() })
                    }),
            )
            .on_hover_text(tr("Disconnects and asks for the master password again. Drag the number or click it to type; 0 turns it off."));
            ui.end_row();
        });
        ui.add_space(10.0);
        ui.label(RichText::new(tr("Change the master password")).strong());
        ui.label(RichText::new(tr("Your saved connection passwords are kept.")).color(theme::muted(ui)));
        ui.add_space(6.0);
        let Some(vault) = vault else { return };
        ui.scope(|ui| {
            ui.set_max_width(320.0);
            let mut typed = false;
            for (label, value) in [
                (tr("Current master password"), &mut self.current),
                (tr("New master password"), &mut self.new),
                (tr("Repeat the new password"), &mut self.repeated),
            ] {
                typed |= login::password_field(ui, label, value, self.visible).changed();
            }
            if typed {
                self.result = None;
            }
            ui.checkbox(&mut self.visible, tr("Show passwords"));
            ui.add_space(4.0);
            let missing = login::missing(&self.new, &self.repeated);
            match &self.result {
                Some(Ok(())) => {
                    ui.label(RichText::new(tr("✔ The master password was changed. Use the new one from now on.")).color(theme::success()))
                }
                Some(Err(e)) => ui.colored_label(theme::danger(), e),
                None => {
                    login::new_password_hint(ui, missing.as_deref());
                    ui.label("")
                }
            };
            let ready = missing.is_none() && !self.current.is_empty();
            if ui.add_enabled(ready, egui::Button::new(tr("Change password"))).clicked() {
                // Proves that the person at the keyboard knows the old one.
                let r = Vault::unlock(data_dir, &self.current).and_then(|_| vault.change_master(&self.new, Cost::default()));
                *self = Self { result: Some(r.map_err(|e| e.to_string())), ..Self::default() };
            }
        });
    }
}

impl Preferences {
    /// Open the page that connects AI apps.
    pub fn show_ai_apps(&mut self) {
        self.ai_apps.refresh();
        self.tab = AI_APPS_TAB;
        self.open = true;
    }

    /// Draw the dialog; true when a setting changed.
    pub fn ui(&mut self, ctx: &egui::Context, s: &mut Settings, data_dir: &Path, vault: Option<&mut Vault>) -> bool {
        if !self.open {
            return false;
        }
        let before = s.clone();
        let mut open = true;
        let window =
            egui::Window::new(tr("Preferences")).id(egui::Id::unique("preferences")).anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0]);
        window.open(&mut open).collapsible(false).resizable(false).show(ctx, |ui| {
            ui.set_width(600.0);
            let list: Vec<StripTab> = TABS
                .iter()
                .map(|n| StripTab { icon: None, label: tr(n).to_string(), tip: String::new(), closable: false, color: None })
                .collect();
            let fill = ui.visuals().widgets.noninteractive.bg_fill;
            if let Some(StripEvent::Select(i)) = strip(ui, egui::Id::unique("prefs-tabs"), &list, self.tab, false, fill, &mut |_, _| {}) {
                self.tab = i;
            }
            ui.add_space(6.0);
            egui::ScrollArea::vertical().max_height(460.0).min_scrolled_height(420.0).auto_shrink([false, false]).show(ui, |ui| match self
                .tab
            {
                0 => general(ui, s),
                1 => power_tools(ui, s),
                2 => fonts(ui, s),
                3 => editor(ui, s),
                ASSISTANT_TAB => self.assistant.ui(ui, &mut s.assistant, vault),
                6 => self.security.ui(ui, s, data_dir, vault),
                AI_APPS_TAB => self.ai_apps.ui(ui, data_dir, vault),
                _ => others(ui, s),
            });
            if std::mem::take(&mut self.assistant.to_ai_apps) {
                self.tab = AI_APPS_TAB;
            }
            ui.separator();
            ui.label(RichText::new(tr!("Data folder: {path}", path = data_dir.display())).small().color(theme::muted(ui)));
        });
        self.open = open;
        if !open {
            self.assistant.closed();
            self.security = Security::default();
            self.ai_apps = Default::default();
        }
        s.sanitize();
        *s != before
    }
}

fn grid(ui: &mut Ui, id: &str, add: impl FnOnce(&mut Ui)) {
    egui::Grid::new(id).num_columns(2).spacing([16.0, 7.0]).show(ui, add);
}

fn general(ui: &mut Ui, s: &mut Settings) {
    ui.checkbox(&mut s.backquotes, tr("Generate queries using backquotes"))
        .on_hover_text(tr("For the query builder and Paste SQL statement. Off: quote only names that need it."));
    ui.checkbox(&mut s.prompt_unsaved, tr("Prompt if a tab with unsaved changes is closed"))
        .on_hover_text(tr("Unsaved rows in a grid are always asked about."));
    ui.checkbox(&mut s.confirm_destructive, tr("Confirm DROP / TRUNCATE / DELETE or UPDATE without WHERE"));
    ui.checkbox(&mut s.dblclick_pastes_name, tr("Paste the object name into the editor on double-click"));
    ui.checkbox(&mut s.results_on_top, tr("Show the result, Table Data, Info and History tabs above the editor"));
    ui.add_space(8.0);
    grid(ui, "prefs-general", |ui| {
        ui.label(tr("Result row limit"));
        ui.add(egui::DragValue::new(&mut s.result_row_limit).range(0..=10_000_000)).on_hover_text(tr("0 = unlimited"));
        ui.end_row();
        ui.label(tr("Statement timeout (s)"));
        ui.add(egui::DragValue::new(&mut s.query_timeout_secs).range(0..=86_400)).on_hover_text(tr("0 = none. Applies to new query tabs."));
        ui.end_row();
    });
}

fn power_tools(ui: &mut Ui, s: &mut Settings) {
    ui.checkbox(&mut s.notify_finished, tr("Signal when a long task has finished"))
        .on_hover_text(tr("Asks for attention in the task bar and marks the tab, for tasks of 5 seconds or more."));
    ui.add_space(8.0);
    grid(ui, "prefs-power", |ui| {
        ui.label(tr("History entries kept"));
        ui.add(egui::DragValue::new(&mut s.history_limit).range(10..=100_000));
        ui.end_row();
    });
}

fn fonts(ui: &mut Ui, s: &mut Settings) {
    grid(ui, "prefs-theme", |ui| {
        ui.label(tr("Language"));
        language_combo(ui, &mut s.language);
        ui.end_row();
        ui.label(tr("Theme"));
        ui.horizontal(|ui| {
            ui.selectable_value(&mut s.theme, Theme::Light, tr("Light"));
            ui.selectable_value(&mut s.theme, Theme::Dark, tr("Dark"));
            ui.selectable_value(&mut s.theme, Theme::System, tr("Same as the system"));
        });
        ui.end_row();
        ui.label(tr("General font size"));
        ui.add(egui::DragValue::new(&mut s.font_size).range(9.0..=24.0).speed(0.1).suffix(tr(" pt")));
        ui.end_row();
    });
    ui.add_space(6.0);
    ui.label(RichText::new(tr("Fonts per area")).strong());
    let files = theme::system_fonts();
    let general = s.font_size;
    egui::Grid::new("prefs-fonts").num_columns(3).spacing([12.0, 7.0]).show(ui, |ui| {
        for area in Area::ALL {
            let f = &mut s.fonts;
            let font = match area {
                Area::Editor => &mut f.editor,
                Area::Grid => &mut f.grid,
                Area::Tree => &mut f.tree,
                Area::Messages => &mut f.messages,
            };
            ui.label(area.label());
            font_file(ui, area, font, &files);
            let mut size = font.size_or(general);
            ui.horizontal(|ui| {
                if ui.add(egui::DragValue::new(&mut size).range(8.0..=32.0).suffix(tr(" pt"))).changed() {
                    font.size = size;
                }
                if ui.add_enabled(font.size > 0.0, egui::Button::new(tr("general"))).clicked() {
                    font.size = 0.0;
                }
            });
            ui.end_row();
        }
    });
    ui.add_space(8.0);
    let dark = ui.visuals().dark_mode;
    ui.label(RichText::new(if dark { tr("Editor colours of the dark theme") } else { tr("Editor colours of the light theme") }).strong());
    let colors = if dark { &mut s.dark_colors } else { &mut s.light_colors };
    egui::Grid::new("prefs-colors").num_columns(4).spacing([12.0, 6.0]).show(ui, |ui| {
        for (i, (name, label)) in theme::COLOR_NAMES.map(|(name, label)| (name, tr(label))).into_iter().enumerate() {
            ui.label(label);
            let d = theme::default_color(dark, name);
            let mut rgb = colors.get(name).copied().unwrap_or([d.r(), d.g(), d.b()]);
            if color_button(ui, &mut rgb) {
                colors.insert(name.to_string(), rgb);
            }
            if i % 2 == 1 {
                ui.end_row();
            }
        }
    });
    if ui.add_enabled(!colors.is_empty(), egui::Button::new(tr("Restore the theme's colours"))).clicked() {
        colors.clear();
    }
    ui.add_space(8.0);
    ui.horizontal(|ui| {
        ui.label(tr("Object browser colour"));
        let t = theme::tree_bg(dark);
        let mut rgb = s.tree_color.unwrap_or([t.r(), t.g(), t.b()]);
        if color_button(ui, &mut rgb) {
            s.tree_color = Some(rgb);
        }
        if ui.add_enabled(s.tree_color.is_some(), egui::Button::new(tr("theme's"))).clicked() {
            s.tree_color = None;
        }
    });
    ui.label(RichText::new(tr("A connection's own colour replaces it.")).small().color(theme::muted(ui)));
}

/// "System default" and the languages this computer can draw.
fn language_combo(ui: &mut Ui, language: &mut String) {
    let known = LANGUAGES.iter().find(|l| l.code == language.as_str());
    let shown = known.map_or_else(|| tr("System default"), |l| l.name);
    egui::ComboBox::from_id_salt("language").selected_text(shown).width(170.0).height(300.0).show_ui(ui, |ui| {
        ui.selectable_value(language, String::new(), tr("System default"));
        for l in LANGUAGES.iter().filter(|l| crate::i18n::can_show(l.code)) {
            ui.selectable_value(language, l.code.to_string(), l.name);
        }
    });
}

/// A colour button with an outline, so that white shows on white.
fn color_button(ui: &mut Ui, rgb: &mut [u8; 3]) -> bool {
    let r = ui.color_edit_button_srgb(rgb);
    let line = egui::Stroke::new(1.0, theme::muted(ui));
    ui.painter().rect_stroke(r.rect, 2.0, line, egui::StrokeKind::Outside);
    r.changed()
}

fn font_file(ui: &mut Ui, area: Area, font: &mut AreaFont, files: &[(&str, &str)]) {
    let name = |file: &str| {
        let known = files.iter().find(|f| f.1 == file).map(|f| f.0.to_string());
        known.unwrap_or_else(|| Path::new(file).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default())
    };
    let shown = if font.file.is_empty() { tr("Default").to_string() } else { name(&font.file) };
    egui::ComboBox::from_id_salt(("font", area.label())).selected_text(shown).width(170.0).height(300.0).show_ui(ui, |ui| {
        ui.selectable_value(&mut font.file, String::new(), tr("Default"));
        for (label, file) in files {
            ui.selectable_value(&mut font.file, file.to_string(), *label);
        }
        if ui.button(tr("Choose a font file…")).clicked() {
            if let Some(p) = rfd::FileDialog::new().add_filter(tr("Fonts"), &["ttf", "otf", "ttc"]).pick_file() {
                font.file = p.display().to_string();
            }
            ui.close();
        }
    });
}

fn editor(ui: &mut Ui, s: &mut Settings) {
    grid(ui, "prefs-editor", |ui| {
        ui.label(tr("Execute queries with"));
        ui.horizontal(|ui| {
            ui.selectable_value(&mut s.execute_f5, false, "F9").on_hover_text(tr("F5 refreshes the object browser"));
            ui.selectable_value(&mut s.execute_f5, true, "F5").on_hover_text(tr("F9 refreshes the object browser"));
        });
        ui.end_row();
    });
    ui.add_space(6.0);
    crate::widgets::editor::editor_settings_ui(ui, s);
}

fn others(ui: &mut Ui, s: &mut Settings) {
    ui.checkbox(&mut s.restore_session, tr("Restore session on startup"))
        .on_hover_text(tr("Connections with a saved password and their query tabs. Passwords are never written to the session file."));
    ui.checkbox(&mut s.refresh_table_on_focus, tr("Automatically refresh the Table Data tab when it is opened"));
    ui.checkbox(&mut s.auto_paging, tr("Show table data page by page"));
    // Also in the right-click menu of the grid.
    let mut auto = crate::widgets::prefs::get(|p| p.auto_save);
    if ui.checkbox(&mut auto, tr("Save when moving to another row")).changed() {
        crate::widgets::prefs::update(|p| p.auto_save = auto);
    }
    if crate::help::own_updates() {
        ui.checkbox(&mut s.check_updates, tr("Tell me when a newer version is available")).on_hover_text(tr(
            "Asks GitHub for the latest release at start and once a day. Nothing about you or your connections is sent.",
        ));
    }
    ui.add_space(8.0);
    grid(ui, "prefs-others", |ui| {
        ui.label(tr("Rows per page"));
        ui.add(egui::DragValue::new(&mut s.page_size).range(10..=100_000));
        ui.end_row();
        ui.label(tr("Tab shown in a new query tab"));
        let tabs = [
            (StartTab::Messages, tr("Messages")),
            (StartTab::TableData, tr("Table Data")),
            (StartTab::Info, tr("Info")),
            (StartTab::History, tr("History")),
        ];
        let shown = tabs.iter().find(|t| t.0 == s.start_tab).map(|t| t.1).unwrap_or_default();
        egui::ComboBox::from_id_salt("start-tab").selected_text(shown).show_ui(ui, |ui| {
            for (t, l) in tabs {
                ui.selectable_value(&mut s.start_tab, t, l);
            }
        });
        ui.end_row();
        ui.label(tr("Oracle client folder"));
        ui.horizontal(|ui| {
            let hint = tr("empty = the system's library path");
            ui.add(egui::TextEdit::singleline(&mut s.oracle_client_dir).hint_text(hint).desired_width(260.0))
                .on_hover_text(tr("Folder of Oracle Instant Client. A change takes effect after a restart once Oracle has been used."));
            if ui.button("…").clicked() {
                if let Some(p) = rfd::FileDialog::new().pick_folder() {
                    s.oracle_client_dir = p.display().to_string();
                }
            }
            ui.hyperlink_to(tr("Download"), sqlvanta_core::engine::oracle::DOWNLOAD_PAGE);
        });
        ui.end_row();
    });
}
