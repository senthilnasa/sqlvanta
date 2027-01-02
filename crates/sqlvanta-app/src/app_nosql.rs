//! Menus, toolbar and shortcuts of MongoDB and Redis / Valkey connections.
//! Only what has a meaning for them is offered.

use crate::i18n::tr;
use std::path::PathBuf;

use sqlvanta_core::config::Theme;
use sqlvanta_core::profile::EngineKind;
use sqlvanta_core::store::{Recent, SavedTab};

use super::{key_text, picked_theme, recent_menu, shortcuts, Do, SqlVantaApp};
use crate::explorer::ObjCmd;
use crate::icons::{self, menu_item, Icon};
use crate::nosql::Menu;
use crate::tabs::Cmd;

impl SqlVantaApp {
    /// The engine of the current connection, when it is not an SQL database.
    pub(super) fn nosql_kind(&self) -> Option<EngineKind> {
        self.current_server().map(|s| s.session.kind()).filter(|k| !k.is_sql())
    }

    /// Whether a shortcut or menu command means anything on the current
    /// connection.
    pub(super) fn allows(&self, d: &Do) -> bool {
        let Some(kind) = self.nosql_kind() else { return true };
        let mongo = kind == EngineKind::MongoDb;
        match d {
            Do::Tab(c) => match c {
                Cmd::RunCurrent | Cmd::Save | Cmd::RefreshData | Cmd::FocusEditor => true,
                Cmd::RunAll => true,
                Cmd::RunSelected
                | Cmd::SaveAs
                | Cmd::OpenHere
                | Cmd::Upper
                | Cmd::Lower
                | Cmd::Comment
                | Cmd::Uncomment
                | Cmd::Find
                | Cmd::FindNext
                | Cmd::FindPrevious
                | Cmd::Replace
                | Cmd::Goto
                | Cmd::NextView
                | Cmd::ShowChart
                | Cmd::ExportResult
                | Cmd::ShowHistory => mongo,
                Cmd::ToggleAssistant => true,
                _ => false,
            },
            Do::Obj(c) => *c == ObjCmd::Refresh,
            Do::Report => false,
            Do::OpenFile => mongo,
            Do::Pane(n) => mongo || *n == 1,
            _ => true,
        }
    }

    /// Open files into statement tabs of the current MongoDB connection.
    pub(super) fn open_scripts(&mut self, paths: Vec<PathBuf>) {
        if self.nosql_kind() != Some(EngineKind::MongoDb) {
            self.toasts.info(tr("Redis connections do not open files; use Keys > Import keys."));
            return;
        }
        let Some(w) = self.spaces.get_mut(self.cur) else { return };
        let (Some(server), Some(browser)) = (&w.server, &w.nosql) else { return };
        let mut tabs = Vec::new();
        for p in paths {
            let text = match std::fs::read_to_string(&p) {
                Ok(t) => t,
                Err(e) => {
                    self.toasts.error(tr!("Cannot read {path}: {e}", path = p.display(), e = e));
                    continue;
                }
            };
            Recent::add(&self.data_dir, false, &p);
            w.counter += 1;
            let title = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let saved = SavedTab { title, sql: text, file: Some(p), database: browser.database(), ..Default::default() };
            tabs.push(browser.restore_tab(server, saved, w.counter));
        }
        for t in tabs {
            w.add(t);
        }
    }

    /// A command that goes to the browser; true when it was one.
    pub(super) fn perform_nosql(&mut self, d: &Do, ctx: &egui::Context, actions: &mut Vec<crate::tabs::Action>) -> bool {
        let Some(w) = self.spaces.get_mut(self.cur) else { return false };
        let Some(browser) = &mut w.nosql else { return false };
        match d {
            Do::Nosql(m) => browser.run(*m, ctx, actions),
            Do::Obj(ObjCmd::Refresh) => browser.refresh(),
            Do::Filter => {
                self.panes.browser = true;
                browser.focus_filter();
            }
            Do::CollapseAll => browser.collapse_all(),
            _ => return false,
        }
        true
    }

    pub(super) fn nosql_menu_bar(&self, ui: &mut egui::Ui, out: &mut Vec<Do>) {
        let keys = shortcuts(self.settings.execute_f5);
        let mongo = self.nosql_kind() == Some(EngineKind::MongoDb);
        let w = self.spaces.get(self.cur);
        let tab = w.and_then(|w| w.tabs.get(w.active));
        // The statement editor of MongoDB, or the Redis console.
        let editor = tab.is_some_and(|t| t.icon() == Icon::NewQuery);
        let shell = editor && mongo;
        let browser = w.and_then(|w| w.nosql.as_ref());
        let on = |m| browser.is_some_and(|b| b.enabled(m));
        let mut add = |ui: &mut egui::Ui, enabled: bool, icon: Option<Icon>, label: &str, d: Do| {
            let key = keys.iter().rev().filter(|k| k.2 == d).min_by_key(|k| (k.1 == egui::Key::F4, k.0.command as u8 + k.0.shift as u8));
            let key = key.map(|k| key_text(k.0, k.1)).unwrap_or_default();
            if menu_item(ui, enabled, icon, label, &key) {
                out.push(d);
            }
        };
        let t = Do::Tab;
        let new_tab = if mongo { tr("New query") } else { tr("New console") };
        egui::MenuBar::new().ui(ui, |ui| {
            ui.menu_button(tr("File"), |ui| {
                add(ui, true, Some(Icon::Plug), tr("New connection…"), Do::Connect);
                add(ui, true, None, tr("New connection using current settings"), Do::CloneConnection);
                ui.separator();
                add(ui, true, Some(Icon::NewQuery), new_tab, Do::NewQuery);
                if mongo {
                    add(ui, true, Some(Icon::Folder), tr("Open in new tab…"), Do::OpenFile);
                    add(ui, shell, None, tr("Open in current tab…"), t(Cmd::OpenHere));
                    add(ui, shell, Some(Icon::Save), tr("Save"), t(Cmd::Save));
                    add(ui, shell, None, tr("Save as…"), t(Cmd::SaveAs));
                    ui.menu_button(crate::icons::indented(tr("Recent files")), |ui| {
                        for p in recent_menu(ui, Recent::load(&self.data_dir).sql) {
                            add(ui, true, None, &p.display().to_string(), Do::OpenRecent(p.clone()));
                        }
                    });
                }
                add(ui, true, None, tr("Open session…"), Do::OpenSession);
                add(ui, true, None, tr("Save session as…"), Do::SaveSession);
                ui.separator();
                add(ui, editor, None, tr("Rename tab…"), Do::RenameTab);
                add(ui, true, None, tr("Close tab"), Do::CloseTab);
                add(ui, true, None, tr("Close all tabs"), Do::CloseAllTabs);
                ui.separator();
                add(ui, true, None, tr("Disconnect"), Do::Disconnect);
                add(ui, true, None, tr("Disconnect all"), Do::DisconnectAll);
                add(ui, true, None, tr("Lock (disconnect and ask for the master password)"), Do::Lock);
                ui.separator();
                add(ui, true, None, tr("Exit"), Do::Quit);
            });
            ui.menu_button(tr("Edit"), |ui| {
                let run = if mongo { tr("Run statement") } else { tr("Run command") };
                add(ui, editor, Some(Icon::Run), run, t(Cmd::RunCurrent));
                if mongo {
                    add(ui, shell, Some(Icon::RunAll), tr("Run all statements"), t(Cmd::RunAll));
                    add(ui, shell, Some(Icon::Stop), tr("Stop"), t(Cmd::Stop));
                    add(ui, shell, Some(Icon::Chart), tr("Explain"), t(Cmd::Explain));
                    ui.separator();
                    for (l, d) in [
                        (tr("Undo"), Do::Undo),
                        (tr("Redo"), Do::Redo),
                        (tr("Cut"), Do::Cut),
                        (tr("Copy"), Do::Copy),
                        (tr("Paste"), Do::PasteText),
                    ] {
                        add(ui, shell, None, l, d);
                    }
                    add(ui, shell, None, tr("Select all"), Do::SelectAll);
                    ui.separator();
                    add(ui, shell, Some(Icon::Search), tr("Find…"), t(Cmd::Find));
                    add(ui, shell, None, tr("Find next"), t(Cmd::FindNext));
                    add(ui, shell, None, tr("Find previous"), t(Cmd::FindPrevious));
                    add(ui, shell, None, tr("Replace…"), t(Cmd::Replace));
                    add(ui, shell, None, tr("Go to line…"), t(Cmd::Goto));
                    ui.menu_button(crate::icons::indented(tr("Advanced")), |ui| {
                        add(ui, shell, None, tr("Make selection upper case"), t(Cmd::Upper));
                        add(ui, shell, None, tr("Make selection lower case"), t(Cmd::Lower));
                        add(ui, shell, None, tr("Comment lines"), t(Cmd::Comment));
                        add(ui, shell, None, tr("Remove comment"), t(Cmd::Uncomment));
                        add(ui, shell, None, tr("Insert from file…"), t(Cmd::InsertFile));
                    });
                    ui.separator();
                    add(ui, tab.is_some(), Some(Icon::Export), tr("Export documents shown…"), t(Cmd::ExportResult));
                    add(ui, tab.is_some(), None, tr("Switch table / tree / JSON / chart view"), t(Cmd::NextView));
                    add(ui, tab.is_some(), Some(Icon::Chart), tr("Chart"), t(Cmd::ShowChart));
                } else {
                    add(ui, tab.is_some(), Some(Icon::Save), tr("Save value"), t(Cmd::Save));
                }
                ui.separator();
                add(ui, tab.is_some(), Some(Icon::Refresh), tr("Refresh tab"), t(Cmd::RefreshData));
                add(ui, true, None, tr("Refresh browser"), Do::Obj(ObjCmd::Refresh));
                add(ui, true, None, tr("Collapse all in browser"), Do::CollapseAll);
            });
            let items: &[&[Menu]] = if mongo {
                &[
                    &[Menu::NewDatabase, Menu::DropDatabase],
                    &[Menu::NewCollection, Menu::Open, Menu::RenameCollection, Menu::DropCollection],
                    &[Menu::Indexes, Menu::Schema, Menu::Validation],
                    &[Menu::Import, Menu::Export, Menu::Backup, Menu::Restore],
                    &[Menu::CopyName],
                ]
            } else {
                &[
                    &[Menu::NewKey, Menu::Open, Menu::RenameKey, Menu::ExpireKey, Menu::DeleteKey],
                    &[Menu::DeletePattern],
                    &[Menu::ExportKeys, Menu::ImportKeys],
                    &[Menu::CopyName],
                ]
            };
            ui.menu_button(if mongo { tr("Database") } else { tr("Keys") }, |ui| {
                for (i, group) in items.iter().enumerate() {
                    if i > 0 {
                        ui.separator();
                    }
                    for m in *group {
                        add(ui, on(*m), None, m.label(), Do::Nosql(*m));
                    }
                }
            });
            ui.menu_button(tr("Tools"), |ui| {
                let server: &[Menu] = if mongo {
                    &[Menu::Users, Menu::Status, Menu::Operations]
                } else {
                    &[Menu::Info, Menu::SlowLog, Menu::Clients, Menu::PubSub, Menu::Users]
                };
                for m in server {
                    let label = if *m == Menu::Users && !mongo { tr("Users (ACL)") } else { m.label() };
                    add(ui, on(*m), None, label, Do::Nosql(*m));
                }
                ui.separator();
                if mongo {
                    add(ui, shell, Some(Icon::Clock), tr("History"), t(Cmd::ShowHistory));
                }
                ui.menu_button(crate::icons::indented(tr("Theme")), |ui| {
                    for (theme, l) in [(Theme::Light, tr("Light")), (Theme::Dark, tr("Dark")), (Theme::System, tr("Same as the system"))] {
                        if ui.radio(self.settings.theme == theme, l).clicked() {
                            picked_theme(ui, theme);
                        }
                    }
                });
                add(ui, true, None, tr("Larger text"), Do::Font(1.0));
                add(ui, true, None, tr("Smaller text"), Do::Font(-1.0));
                ui.separator();
                add(ui, true, None, tr("Export connection details…"), Do::ExportConnections);
                add(ui, true, None, tr("Import connection details…"), Do::ImportConnections);
                add(ui, true, None, tr("Connect an AI app…"), Do::AiApps);
                add(ui, true, None, tr("Preferences…"), Do::Settings);
            });
            ui.menu_button(tr("Window"), |ui| {
                add(ui, true, None, if self.panes.browser { tr("Hide browser") } else { tr("Show browser") }, Do::Pane(1));
                if mongo {
                    add(ui, true, None, if self.panes.results { tr("Hide results") } else { tr("Show results") }, Do::Pane(2));
                    add(ui, true, None, if self.panes.editor { tr("Hide editor") } else { tr("Show editor") }, Do::Pane(3));
                }
                add(ui, editor, Some(Icon::Message), tr("AI assistant"), t(Cmd::ToggleAssistant));
                ui.separator();
                add(ui, true, None, tr("Next tab"), Do::NextTab(1));
                add(ui, true, None, tr("Previous tab"), Do::NextTab(-1));
                ui.separator();
                for (i, w) in self.spaces.iter().enumerate() {
                    let name = w.server.as_ref().map(|s| s.name.as_str()).unwrap_or(tr("Tools"));
                    add(ui, true, Some(Icon::Server), name, Do::Connection(i + 1));
                }
            });
            ui.menu_button(tr("Help"), |ui| {
                add(ui, true, None, tr("Help for this screen"), Do::Help);
                add(ui, true, None, tr("Keyboard shortcuts"), Do::Shortcuts);
                add(ui, true, None, tr("Documentation"), Do::Website("https://sqlvanta.senthilnasa.me"));
                ui.separator();
                add(ui, true, None, tr("Check for updates…"), Do::CheckUpdates);
                add(ui, true, None, tr("Open log folder"), Do::OpenLog);
                add(ui, true, Some(Icon::Info), tr("About SQLvanta"), Do::About);
            });
        });
        if let Some(t) = ui.data_mut(|d| d.remove_temp::<Theme>(egui::Id::unique("picked-theme"))) {
            out.push(Do::Theme(t));
        }
    }

    pub(super) fn nosql_toolbar(&mut self, ui: &mut egui::Ui, out: &mut Vec<Do>) {
        let mongo = self.nosql_kind() == Some(EngineKind::MongoDb);
        let w = self.spaces.get(self.cur);
        let tab = w.and_then(|w| w.tabs.get(w.active));
        let editor = tab.filter(|t| t.icon() == Icon::NewQuery);
        let q = editor.is_some();
        let running = editor.is_some_and(|t| t.running());
        let browser = w.and_then(|w| w.nosql.as_ref());
        let mut b = |ui: &mut egui::Ui, icon: Icon, enabled: bool, tip: &str, d: Do| {
            if icons::button(ui, icon, 18.0, enabled, false, tip).clicked() {
                out.push(d);
            }
        };
        ui.spacing_mut().item_spacing.x = 1.0;
        let run = if self.settings.execute_f5 { "F5" } else { "F9" };
        b(ui, Icon::Plug, true, tr("New connection (Ctrl+M)"), Do::Connect);
        b(ui, Icon::NewQuery, true, if mongo { tr("New query (Ctrl+T)") } else { tr("New console (Ctrl+T)") }, Do::NewQuery);
        ui.separator();
        b(ui, Icon::Run, q && !running, &tr!("Run ({run})", run = run), Do::Tab(Cmd::RunCurrent));
        if mongo {
            b(ui, Icon::RunAll, q && !running, &tr!("Run all statements (Shift+{run})", run = run), Do::Tab(Cmd::RunAll));
            b(ui, Icon::Stop, running, tr("Stop (Esc)"), Do::Tab(Cmd::Stop));
            b(ui, Icon::Chart, q && !running, tr("Explain"), Do::Tab(Cmd::Explain));
        }
        // "AI" as text: Redis already shows the speech bubble for publish/subscribe.
        let assistant = ui.add_enabled(q, egui::Button::new("AI"));
        let ask_ai = assistant.on_hover_text(icons::keys(tr("AI assistant (Ctrl+Shift+A)"))).clicked();
        ui.separator();
        b(ui, Icon::Refresh, true, tr("Refresh browser"), Do::Obj(ObjCmd::Refresh));
        let cur = editor.and_then(|t| t.database()).or_else(|| browser.and_then(|b| b.database()));
        let mut pick = None;
        let shown = cur.clone().map(|c| if mongo { c } else { format!("db{c}") }).unwrap_or_default();
        egui::ComboBox::from_id_salt("toolbar-db").selected_text(shown).width(180.0).height(420.0).show_ui(ui, |ui| {
            for d in browser.map(|b| b.databases()).unwrap_or_default() {
                let label = if mongo { d.clone() } else { format!("db{d}") };
                if ui.selectable_label(cur.as_deref() == Some(d.as_str()), label).clicked() {
                    pick = Some(d);
                }
            }
        });
        ui.separator();
        let buttons: &[(Icon, Menu)] = if mongo {
            &[
                (Icon::TableAdd, Menu::NewCollection),
                (Icon::Table, Menu::Open),
                (Icon::Index, Menu::Indexes),
                (Icon::DbImport, Menu::Import),
                (Icon::DbExport, Menu::Backup),
                (Icon::User, Menu::Users),
                (Icon::Clock, Menu::Operations),
                (Icon::Info, Menu::Status),
            ]
        } else {
            &[
                (Icon::RowAdd, Menu::NewKey),
                (Icon::DbImport, Menu::ImportKeys),
                (Icon::DbExport, Menu::ExportKeys),
                (Icon::Info, Menu::Info),
                (Icon::Clock, Menu::SlowLog),
                (Icon::Server, Menu::Clients),
                (Icon::Message, Menu::PubSub),
                (Icon::User, Menu::Users),
            ]
        };
        for (icon, m) in buttons {
            b(ui, *icon, browser.is_some_and(|x| x.enabled(*m)), m.label(), Do::Nosql(*m));
        }
        if let Some(d) = pick {
            if let Some(w) = self.spaces.get_mut(self.cur) {
                if let Some(browser) = &mut w.nosql {
                    browser.select_database(&d);
                }
            }
            out.push(Do::Tab(Cmd::SetDatabase(d)));
        }
        if ask_ai {
            out.push(Do::Tab(Cmd::ToggleAssistant));
        }
    }
}
