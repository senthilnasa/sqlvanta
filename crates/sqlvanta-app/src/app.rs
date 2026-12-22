//! Application shell: one workspace per connection (object browser and
//! tabs), menu bar, toolbar, shortcuts, status bar and dialogs.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use egui::{Key, KeyboardShortcut, Modifiers, RichText};
use sqlvanta_core::config::{Settings, Theme};
use sqlvanta_core::db::meta::ObjectKind;
use sqlvanta_core::engine::Session;
use sqlvanta_core::profile::{profiles_from_env, ConnectionProfile};
use sqlvanta_core::store::{History, ProfileStore};
use sqlvanta_core::vault::Vault;
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::connections::{ConnectionManager, ManagerAction, PasswordPrompt};
use crate::explorer::{self, Explorer, ObjCmd, Paste};
use crate::icons::{self, menu_item, Icon};
use crate::login::{Login, LoginResult};
use crate::runtime::{self, Task};
use crate::tabs::{query::QueryTab, table::TableTab, Action, AppCtx, Cmd, Panes, Selection, ServerHandle, TabStatus, TabView};
use crate::theme;
use crate::toast::Toasts;
use crate::widgets::strip::{strip, StripEvent, StripTab};
use sqlvanta_core::db::ops::Diagnostic;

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

/// One connection tab: its object browser and its query / tool tabs.
struct Workspace {
    /// `None` only for the workspace holding tools that need no server.
    server: Option<ServerHandle>,
    explorer: Explorer,
    tabs: Vec<Box<dyn TabView>>,
    active: usize,
    counter: usize,
}

impl Workspace {
    fn new(server: Option<ServerHandle>) -> Self {
        Self { server, explorer: Explorer::default(), tabs: Vec::new(), active: 0, counter: 0 }
    }

    fn id(&self) -> Option<Uuid> {
        self.server.as_ref().map(|s| s.id)
    }

    fn add(&mut self, tab: Box<dyn TabView>) {
        if let Some(k) = tab.key() {
            if let Some(i) = self.tabs.iter().position(|t| t.key().as_deref() == Some(k.as_str())) {
                self.active = i;
                return;
            }
        }
        self.tabs.push(tab);
        self.active = self.tabs.len() - 1;
    }

    fn close(&mut self, i: usize) {
        if i < self.tabs.len() {
            self.tabs.remove(i);
            if self.active > i || self.active >= self.tabs.len() {
                self.active = self.active.saturating_sub(1);
            }
        }
    }

    fn new_query(&mut self, database: Option<String>, sql: String) {
        let Some(s) = self.server.clone() else { return };
        self.counter += 1;
        let db = database
            .or_else(|| self.explorer.selected.database().map(str::to_string))
            .or_else(|| (!s.session.profile().database.is_empty()).then(|| s.session.profile().database.clone()));
        self.add(Box::new(QueryTab::new(s, db, sql, self.counter)));
    }

    fn dirty(&self) -> bool {
        self.tabs.iter().any(|t| t.dirty())
    }
}

/// Something that waits for "unsaved changes" to be confirmed.
#[derive(Clone, Copy, PartialEq)]
enum Closing {
    Tab(usize),
    OtherTabs(usize),
    AllTabs,
    Connection(usize),
    AllConnections,
    Quit,
}

/// Everything a menu, toolbar button or shortcut can ask for.
#[derive(Clone, Debug, PartialEq)]
enum Do {
    Tab(Cmd),
    Obj(ObjCmd),
    Connect,
    CloneConnection,
    Disconnect,
    DisconnectAll,
    NextConnection(isize),
    Connection(usize),
    NewQuery,
    OpenFile,
    CloseTab,
    CloseAllTabs,
    NextTab(isize),
    RenameTab,
    Settings,
    Lock,
    Quit,
    Schedules,
    Snippets,
    Shortcuts,
    About,
    Browser,
    Filter,
    CollapseAll,
    Pane(u8),
    Font(f32),
    Theme(Theme),
    Undo,
    Redo,
    Cut,
    Copy,
    PasteText,
    SelectAll,
    Website(&'static str),
}

const CTRL: Modifiers = Modifiers::COMMAND;
const SHIFT: Modifiers = Modifiers::SHIFT;
const ALT: Modifiers = Modifiers::ALT;
const NONE: Modifiers = Modifiers::NONE;

/// Every global shortcut: keys, action and its line in the shortcut list.
/// The first entry for an action is the one shown in the menus.
fn shortcuts() -> Vec<(Modifiers, Key, Do, &'static str)> {
    let cs = CTRL | SHIFT;
    let ca = CTRL | ALT;
    let sa = SHIFT | ALT;
    let t = Do::Tab;
    let o = Do::Obj;
    let mut v = vec![
        (CTRL, Key::M, Do::Connect, "New connection"),
        (CTRL, Key::N, Do::CloneConnection, "New connection with the current settings"),
        (CTRL, Key::W, Do::Disconnect, "Disconnect"),
        (CTRL, Key::F4, Do::Disconnect, "Disconnect"),
        (CTRL, Key::Tab, Do::NextConnection(1), "Next connection"),
        (cs, Key::Tab, Do::NextConnection(-1), "Previous connection"),
        (CTRL, Key::T, Do::NewQuery, "New query editor"),
        (ALT, Key::L, Do::CloseTab, "Close the current tab"),
        (ALT, Key::F2, Do::RenameTab, "Rename the current tab"),
        (CTRL, Key::PageDown, Do::NextTab(1), "Next tab"),
        (CTRL, Key::PageUp, Do::NextTab(-1), "Previous tab"),
        (CTRL, Key::O, Do::OpenFile, "Open a file in a new tab"),
        (cs, Key::O, t(Cmd::OpenHere), "Open a file in the current tab"),
        (CTRL, Key::S, t(Cmd::Save), "Save the file or the edited rows"),
        (ALT, Key::S, t(Cmd::Save), "Save the file or the edited rows"),
        (cs, Key::S, t(Cmd::SaveAs), "Save as"),
        (NONE, Key::F9, t(Cmd::RunCurrent), "Execute the current query"),
        (CTRL, Key::Enter, t(Cmd::RunCurrent), "Execute the current query"),
        (CTRL, Key::F9, t(Cmd::RunSelected), "Execute the selected query"),
        (SHIFT, Key::F9, t(Cmd::RunAll), "Execute all queries"),
        (cs, Key::Enter, t(Cmd::RunAll), "Execute all queries"),
        (NONE, Key::F8, t(Cmd::RunEdit), "Execute the query and edit its result"),
        (NONE, Key::F12, t(Cmd::FormatCurrent), "Format the current query"),
        (CTRL, Key::F12, t(Cmd::FormatSelected), "Format the selected query"),
        (SHIFT, Key::F12, t(Cmd::FormatAll), "Format all queries"),
        (cs, Key::U, t(Cmd::Upper), "Selection to upper case"),
        (cs, Key::L, t(Cmd::Lower), "Selection to lower case"),
        (cs, Key::C, t(Cmd::Comment), "Comment lines"),
        (cs, Key::R, t(Cmd::Uncomment), "Remove comment"),
        (CTRL, Key::F, t(Cmd::Find), "Find"),
        (NONE, Key::F3, t(Cmd::FindNext), "Find next"),
        (CTRL, Key::H, t(Cmd::Replace), "Replace"),
        (CTRL, Key::G, t(Cmd::Goto), "Go to line"),
        (cs, Key::T, Do::Snippets, "SQL templates (snippets)"),
        (CTRL, Key::E, t(Cmd::FocusEditor), "Go to the SQL editor"),
        (CTRL, Key::R, t(Cmd::FocusResults), "Go to the result"),
        (CTRL, Key::L, t(Cmd::NextView), "Switch grid, form and text view"),
        (cs, Key::E, t(Cmd::ExportResult), "Export the result or table data"),
        (ALT, Key::F5, t(Cmd::RefreshData), "Refresh the result or table data"),
        (cs, Key::I, t(Cmd::ShowInfo), "Show the Info tab"),
        (cs, Key::H, t(Cmd::ShowHistory), "Show the History tab"),
        (NONE, Key::F5, o(ObjCmd::Refresh), "Refresh the object browser"),
        (CTRL, Key::B, Do::Browser, "Go to the object browser"),
        (cs, Key::B, Do::Filter, "Go to the object browser filter"),
        (NONE, Key::F11, o(ObjCmd::OpenTable), "Open the selected table"),
        (CTRL, Key::F11, o(ObjCmd::OpenTableNewTab), "Open the selected table in a new tab"),
        (sa, Key::I, o(ObjCmd::Paste(Paste::Insert)), "Paste an INSERT statement"),
        (sa, Key::U, o(ObjCmd::Paste(Paste::Update)), "Paste an UPDATE statement"),
        (sa, Key::D, o(ObjCmd::Paste(Paste::Delete)), "Paste a DELETE statement"),
        (sa, Key::S, o(ObjCmd::Paste(Paste::Select)), "Paste a SELECT statement"),
        (CTRL, Key::D, o(ObjCmd::CreateDatabase), "Create a database"),
        (NONE, Key::F4, o(ObjCmd::Create(ObjectKind::Table)), "Create a table"),
        (NONE, Key::F6, o(ObjCmd::Alter), "Alter the selected object"),
        (NONE, Key::F7, o(ObjCmd::ManageIndexes), "Manage indexes"),
        (NONE, Key::F10, o(ObjCmd::ForeignKeys), "Relationships / foreign keys"),
        (ca, Key::E, o(ObjCmd::Backup), "Backup as SQL dump"),
        (ca, Key::C, o(ObjCmd::ExportData), "Export table data"),
        (ca, Key::T, o(ObjCmd::Diagnostics(Diagnostic::Analyze)), "Table diagnostics"),
        (ca, Key::F, o(ObjCmd::Flush), "Flush"),
        (ca, Key::R, o(ObjCmd::ReorderColumns), "Reorder columns"),
        (ca | SHIFT, Key::S, o(ObjCmd::SchemaDoc), "Create the schema of a database in HTML"),
        (cs, Key::Q, o(ObjCmd::Restore), "Execute an SQL script"),
        (cs, Key::M, o(ObjCmd::Import), "Import CSV or JSON data"),
        (CTRL, Key::Q, o(ObjCmd::Compare), "Schema synchronization"),
        (ca, Key::W, o(ObjCmd::Compare), "Data synchronization"),
        (ca, Key::D, o(ObjCmd::ErDiagram), "Schema designer"),
        (CTRL, Key::K, o(ObjCmd::QueryBuilder), "Query builder"),
        (CTRL, Key::U, o(ObjCmd::Users), "User manager"),
        (ca, Key::S, Do::Schedules, "Scheduled backups"),
        (cs, Key::Num1, Do::Pane(1), "Show or hide the object browser"),
        (cs, Key::Num2, Do::Pane(2), "Show or hide the results"),
        (cs, Key::Num3, Do::Pane(3), "Show or hide the SQL editor"),
        (CTRL, Key::Plus, Do::Font(1.0), "Larger text"),
        (CTRL, Key::Equals, Do::Font(1.0), "Larger text"),
        (CTRL, Key::Minus, Do::Font(-1.0), "Smaller text"),
        (NONE, Key::F1, Do::Shortcuts, "This list"),
    ];
    const NUM: [Key; 9] = [Key::Num1, Key::Num2, Key::Num3, Key::Num4, Key::Num5, Key::Num6, Key::Num7, Key::Num8, Key::Num9];
    for (i, k) in NUM.into_iter().enumerate() {
        v.push((CTRL, k, Do::Connection(i + 1), if i == 0 { "Connection 1 to 8, 9 = last" } else { "" }));
        v.push((ALT, k, t(Cmd::LowerTab(i + 1)), if i == 0 { "Result tab 1 to 8, 9 = last" } else { "" }));
    }
    // More specific modifiers must be consumed first.
    v.sort_by_key(|s| std::cmp::Reverse(s.0.command as u8 + s.0.shift as u8 + s.0.alt as u8));
    v
}

fn key_text(m: Modifiers, k: Key) -> String {
    let mut s = String::new();
    for (on, n) in [(m.command, "Ctrl+"), (m.alt, "Alt+"), (m.shift, "Shift+")] {
        if on {
            s.push_str(n);
        }
    }
    s + match k {
        Key::Equals => "=",
        Key::Minus => "-",
        Key::Plus => "+",
        Key::PageUp => "PgUp",
        Key::PageDown => "PgDn",
        k => k.name(),
    }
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
    spaces: Vec<Workspace>,
    cur: usize,
    manager: ConnectionManager,
    pw_prompt: PasswordPrompt,
    toasts: Toasts,
    scheduler: crate::tabs::schedules::Scheduler,
    confirm: Option<PendingConfirm>,
    sql_tasks: Vec<SqlTask>,
    closing: Option<Closing>,
    rename: Option<(usize, String)>,
    export: Option<Box<crate::export::ExportJob>>,
    panes: Panes,
    last_activity: Instant,
    applied_theme: Option<(Theme, u32)>,
    show_shortcuts: bool,
    show_about: bool,
    allow_quit: bool,
    title: String,
    /// Input events to feed to the focused text field on the next frame.
    inject: Vec<egui::Event>,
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
            spaces: Vec::new(),
            cur: 0,
            manager: ConnectionManager::default(),
            pw_prompt: PasswordPrompt::default(),
            toasts: Toasts::default(),
            scheduler: crate::tabs::schedules::Scheduler::new(),
            confirm: None,
            sql_tasks: Vec::new(),
            closing: None,
            rename: None,
            export: None,
            panes: Panes::default(),
            last_activity: Instant::now(),
            applied_theme: None,
            show_shortcuts: false,
            show_about: false,
            allow_quit: false,
            title: String::new(),
            inject: Vec::new(),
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
        if self.servers.contains_key(&profile.id) || self.connecting.iter().any(|c| c.0 == profile.name) {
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

    fn workspace(&mut self, server: Uuid) -> Option<&mut Workspace> {
        self.spaces.iter_mut().find(|w| w.id() == Some(server))
    }

    fn goto_server(&mut self, server: Uuid) {
        if let Some(i) = self.spaces.iter().position(|w| w.id() == Some(server)) {
            self.cur = i;
        }
    }

    fn current_server(&self) -> Option<ServerHandle> {
        self.spaces.get(self.cur).and_then(|w| w.server.clone())
    }

    fn add_tab(&mut self, tab: Box<dyn TabView>) {
        match tab.server() {
            Some(id) => {
                self.goto_server(id);
                if let Some(w) = self.workspace(id) {
                    w.add(tab);
                }
            }
            None => {
                if self.spaces.is_empty() {
                    self.spaces.push(Workspace::new(None));
                    self.cur = 0;
                }
                self.spaces[self.cur].add(tab);
            }
        }
    }

    /// Colour a connection's tab and object browser, and remember it.
    fn set_color(&mut self, server: Uuid, color: Option<[u8; 3]>) {
        if let Some(h) = self.servers.get_mut(&server) {
            h.color = color;
        }
        if let Some(h) = self.workspace(server).and_then(|w| w.server.as_mut()) {
            h.color = color;
        }
        if let Some(p) = self.profiles.profiles.iter_mut().find(|p| p.id == server) {
            p.color = color;
            if let Err(e) = self.profiles.save() {
                self.toasts.error(e.to_string());
            }
        }
    }

    /// Run a command on the current tab of the current connection.
    fn tab_command(&mut self, cmd: &Cmd, ctx: &egui::Context, actions: &mut Vec<Action>) -> bool {
        let dark = theme::is_dark(self.settings.theme, ctx);
        let Some(w) = self.spaces.get_mut(self.cur) else { return false };
        let selection = selection_of(&w.explorer);
        let mut a = AppCtx {
            settings: &self.settings,
            servers: &self.servers,
            history: &mut self.history,
            toasts: &mut self.toasts,
            actions,
            data_dir: &self.data_dir,
            dark,
            selection,
            panes: self.panes,
        };
        w.tabs.get_mut(w.active).map(|t| t.command(cmd, &mut a, ctx)).unwrap_or(false)
    }

    /// Commands that need a query tab open one when the current tab has none.
    fn query_command(&mut self, cmd: &Cmd, ctx: &egui::Context, actions: &mut Vec<Action>) {
        if self.tab_command(cmd, ctx, actions) {
            return;
        }
        let Some(w) = self.spaces.get_mut(self.cur) else { return };
        // The last query tab, else a new one.
        match w.tabs.iter().rposition(|t| t.icon() == Icon::NewQuery) {
            Some(i) => w.active = i,
            None => w.new_query(None, String::new()),
        }
        self.tab_command(cmd, ctx, actions);
    }

    fn handle_actions(&mut self, ctx: &egui::Context, actions: Vec<Action>) {
        let mut more = Vec::new();
        for a in actions {
            match a {
                Action::OpenTab(t) => self.add_tab(t),
                Action::OpenQuery { server, database, sql } => {
                    self.goto_server(server);
                    if let Some(w) = self.workspace(server) {
                        w.new_query(database, sql);
                    }
                }
                Action::OpenTable { server, database, table, is_view, new_tab } => {
                    self.goto_server(server);
                    let size = self.settings.page_size;
                    if let Some(w) = self.workspace(server) {
                        let kind = if is_view { ObjectKind::View } else { ObjectKind::Table };
                        w.explorer.reveal(explorer::Node::Object(database.clone(), kind, table.clone()));
                        if new_tab {
                            let s = w.server.clone().expect("workspace of a server");
                            w.add(Box::new(TableTab::new(s, database, table, is_view, size)));
                        } else {
                            self.panes.results = true;
                            self.query_command(&Cmd::ShowTable { database, table, is_view }, ctx, &mut more);
                        }
                    }
                }
                Action::InsertSql { server, sql } => {
                    self.goto_server(server);
                    self.query_command(&Cmd::Insert(sql), ctx, &mut more);
                }
                Action::Export(job) => self.export = Some(job),
                Action::Reveal { server, node } => {
                    if let Some(w) = self.workspace(server) {
                        w.explorer.reveal(node);
                    }
                }
                Action::ShowInfo { server } => {
                    self.goto_server(server);
                    self.panes.results = true;
                    self.query_command(&Cmd::ShowInfo, ctx, &mut more);
                }
                Action::SetColor { server, color } => self.set_color(server, color),
                Action::Command { server, cmd } => {
                    if let Some(w) = self.workspace(server) {
                        if let Some(s) = w.server.clone() {
                            w.explorer.exec(cmd, ctx, &s, &mut more);
                        }
                    }
                }
                Action::Refresh { server, database } => {
                    if let Some(w) = self.workspace(server) {
                        w.explorer.refresh(database.as_deref());
                    }
                }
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
                    if let Some(i) = self.spaces.iter().position(|w| w.id() == Some(id)) {
                        self.request_close(Closing::Connection(i), ctx);
                    }
                }
            }
        }
        if !more.is_empty() {
            self.handle_actions(ctx, more);
        }
    }

    fn disconnect(&mut self, i: usize) {
        if i >= self.spaces.len() {
            return;
        }
        let w = self.spaces.remove(i);
        if self.cur > i || self.cur >= self.spaces.len() {
            self.cur = self.cur.saturating_sub(1);
        }
        let Workspace { server, tabs, .. } = w;
        drop(tabs);
        if let Some(s) = server {
            self.servers.remove(&s.id);
            if let Ok(session) = Arc::try_unwrap(s.session) {
                runtime::detach(async move { session.disconnect().await });
            }
            self.toasts.info(format!("Disconnected from {}", s.name));
        }
    }

    /// Close something, asking first when edits would be lost.
    fn request_close(&mut self, c: Closing, ctx: &egui::Context) {
        let w = self.spaces.get(self.cur);
        let tab = |i: usize| w.and_then(|w| w.tabs.get(i)).is_some_and(|t| t.dirty());
        let dirty = match c {
            Closing::Tab(i) => tab(i),
            Closing::OtherTabs(k) => w.is_some_and(|w| (0..w.tabs.len()).any(|i| i != k && tab(i))),
            Closing::AllTabs => w.is_some_and(|w| w.dirty()),
            Closing::Connection(i) => self.spaces.get(i).is_some_and(|w| w.dirty()),
            Closing::AllConnections | Closing::Quit => self.spaces.iter().any(|w| w.dirty()),
        };
        if dirty {
            self.closing = Some(c);
        } else {
            self.do_close(c, ctx);
        }
    }

    fn do_close(&mut self, c: Closing, ctx: &egui::Context) {
        match c {
            Closing::Tab(i) => {
                if let Some(w) = self.spaces.get_mut(self.cur) {
                    w.close(i);
                }
            }
            Closing::OtherTabs(k) => {
                if let Some(w) = self.spaces.get_mut(self.cur) {
                    for i in (0..w.tabs.len()).rev().filter(|i| *i != k) {
                        w.close(i);
                    }
                    w.active = 0;
                }
            }
            Closing::AllTabs => {
                if let Some(w) = self.spaces.get_mut(self.cur) {
                    w.tabs.clear();
                    w.active = 0;
                }
            }
            Closing::Connection(i) => self.disconnect(i),
            Closing::AllConnections => {
                while !self.spaces.is_empty() {
                    self.disconnect(0);
                }
            }
            Closing::Quit => {
                self.allow_quit = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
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
                        let db = profile.database.clone();
                        let h = ServerHandle { id, name: profile.name.clone(), session: Arc::new(session), color: profile.color };
                        self.servers.insert(id, h.clone());
                        let mut w = Workspace::new(Some(h));
                        if !db.is_empty() {
                            w.explorer.reveal(explorer::Node::Folder(db, ObjectKind::Table));
                        }
                        w.new_query(None, String::new());
                        self.spaces.push(w);
                        self.cur = self.spaces.len() - 1;
                        self.toasts.success(format!("Connected to {name} ({info})"));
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
                    if let Some(w) = self.workspace(s) {
                        w.explorer.refresh(d.as_deref());
                    }
                }
            } else {
                i += 1;
            }
        }
    }

    fn lock(&mut self) {
        while !self.spaces.is_empty() {
            self.disconnect(0);
        }
        self.vault = None;
    }

    /// Open a second connection with the settings of the current one.
    fn clone_connection(&mut self, ctx: &egui::Context) {
        let Some(s) = self.current_server() else {
            self.manager.open = true;
            return;
        };
        let old = s.session.profile().clone();
        let secret = |k: String| self.vault.as_ref().and_then(|v| v.get(&k).ok().flatten()).map(|s| Zeroizing::new(s.to_string()));
        let pw = self.env_passwords.get(&old.id).cloned().or_else(|| secret(old.id.to_string()));
        let ssh = secret(format!("{}:ssh", old.id));
        let base = old.name.split(" (").next().unwrap_or(&old.name).to_string();
        let name = (2..).map(|n| format!("{base} ({n})")).find(|n| !self.servers.values().any(|s| s.name == *n)).unwrap_or(base);
        let p = ConnectionProfile { id: Uuid::new_v4(), name, ephemeral: true, save_password: pw.is_some() && old.save_password, ..old };
        if let Some(pw) = &pw {
            self.env_passwords.insert(p.id, pw.clone());
        }
        self.connect(ctx, p, pw, ssh);
    }

    fn open_files(&mut self, paths: Vec<PathBuf>) {
        for p in paths {
            let text = match std::fs::read(&p) {
                Ok(b) => String::from_utf8(b).unwrap_or_else(|e| e.into_bytes().iter().map(|b| *b as char).collect()),
                Err(e) => {
                    self.toasts.error(format!("Cannot open {}: {e}", p.display()));
                    continue;
                }
            };
            let Some(s) = self.current_server() else {
                self.toasts.warn("Connect to a server first, then open the file.");
                return;
            };
            let w = &mut self.spaces[self.cur];
            w.counter += 1;
            let db = w.explorer.selected.database().map(str::to_string);
            let n = w.counter;
            w.add(Box::new(QueryTab::new(s, db, String::new(), n).with_file(p, text)));
        }
    }

    fn perform(&mut self, d: Do, ctx: &egui::Context, actions: &mut Vec<Action>) {
        match d {
            Do::Tab(c) => match c {
                Cmd::OpenHere | Cmd::Insert(_) | Cmd::ShowInfo | Cmd::ShowHistory | Cmd::FocusEditor => {
                    self.query_command(&c, ctx, actions)
                }
                c => {
                    self.tab_command(&c, ctx, actions);
                }
            },
            Do::Obj(c) => {
                if let Some(w) = self.spaces.get_mut(self.cur) {
                    if let Some(s) = w.server.clone() {
                        w.explorer.exec(c, ctx, &s, actions);
                    }
                }
            }
            Do::Connect => self.manager.open = true,
            Do::CloneConnection => self.clone_connection(ctx),
            Do::Disconnect => {
                if self.cur < self.spaces.len() {
                    self.request_close(Closing::Connection(self.cur), ctx);
                }
            }
            Do::DisconnectAll => self.request_close(Closing::AllConnections, ctx),
            Do::NextConnection(d) => {
                let n = self.spaces.len() as isize;
                if n > 0 {
                    self.cur = (self.cur as isize + d).rem_euclid(n) as usize;
                }
            }
            Do::Connection(n) => {
                let i = if n == 9 { self.spaces.len().saturating_sub(1) } else { n - 1 };
                if i < self.spaces.len() {
                    self.cur = i;
                }
            }
            Do::NewQuery => match self.spaces.get_mut(self.cur) {
                Some(w) if w.server.is_some() => w.new_query(None, String::new()),
                _ => self.manager.open = true,
            },
            Do::OpenFile => {
                if let Some(p) = rfd::FileDialog::new().add_filter("SQL", &["sql", "txt"]).pick_files() {
                    self.open_files(p);
                }
            }
            Do::CloseTab => {
                if let Some(i) = self.spaces.get(self.cur).filter(|w| !w.tabs.is_empty()).map(|w| w.active) {
                    self.request_close(Closing::Tab(i), ctx);
                }
            }
            Do::CloseAllTabs => self.request_close(Closing::AllTabs, ctx),
            Do::NextTab(d) => {
                if let Some(w) = self.spaces.get_mut(self.cur).filter(|w| !w.tabs.is_empty()) {
                    w.active = (w.active as isize + d).rem_euclid(w.tabs.len() as isize) as usize;
                }
            }
            Do::RenameTab => {
                if let Some(w) = self.spaces.get(self.cur) {
                    if let Some(t) = w.tabs.get(w.active).filter(|t| t.icon() == Icon::NewQuery) {
                        self.rename = Some((w.active, t.title().trim_end_matches(" •").to_string()));
                    }
                }
            }
            Do::Settings => self.settings_open = true,
            Do::Lock => self.request_close(Closing::AllConnections, ctx),
            Do::Quit => self.request_close(Closing::Quit, ctx),
            Do::Schedules => self.add_tab(Box::new(crate::tabs::schedules::SchedulesTab::new())),
            Do::Snippets => {
                let s = self.current_server().map(|s| s.id);
                self.add_tab(Box::new(crate::tabs::snippets::SnippetsTab::new(s)));
            }
            Do::Shortcuts => self.show_shortcuts = true,
            Do::About => self.show_about = true,
            Do::Browser | Do::Filter => {
                self.panes.browser = true;
                if let Some(w) = self.spaces.get_mut(self.cur) {
                    if d == Do::Browser {
                        w.explorer.focus_tree = true;
                    } else {
                        w.explorer.focus_filter = true;
                    }
                }
            }
            Do::CollapseAll => {
                if let Some(w) = self.spaces.get_mut(self.cur) {
                    w.explorer.collapse_all();
                }
            }
            Do::Pane(n) => {
                let p = &mut self.panes;
                match n {
                    1 => p.browser = !p.browser,
                    2 => p.results = !p.results,
                    _ => p.editor = !p.editor,
                }
                // Keep at least one of editor and results visible.
                if !p.editor && !p.results {
                    p.results = n != 2;
                    p.editor = n == 2;
                }
            }
            Do::Font(d) => {
                self.settings.font_size = (self.settings.font_size + d).clamp(8.0, 32.0);
                let _ = self.settings.save(&self.data_dir);
            }
            Do::Theme(t) => {
                self.settings.theme = t;
                let _ = self.settings.save(&self.data_dir);
            }
            Do::Undo | Do::Redo | Do::SelectAll => {
                self.tab_command(&Cmd::FocusEditor, ctx, actions);
                let key = match d {
                    Do::Undo => Key::Z,
                    Do::Redo => Key::Y,
                    _ => Key::A,
                };
                let modifiers = Modifiers { ctrl: !cfg!(target_os = "macos"), mac_cmd: cfg!(target_os = "macos"), ..CTRL };
                self.inject.push(egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers });
            }
            Do::Cut | Do::Copy | Do::PasteText => {
                self.tab_command(&Cmd::FocusEditor, ctx, actions);
                ctx.send_viewport_cmd(match d {
                    Do::Cut => egui::ViewportCommand::RequestCut,
                    Do::Copy => egui::ViewportCommand::RequestCopy,
                    _ => egui::ViewportCommand::RequestPaste,
                });
            }
            Do::Website(url) => ctx.open_url(egui::OpenUrl::new_tab(url)),
        }
    }

    fn menu_bar(&self, ui: &mut egui::Ui, out: &mut Vec<Do>) {
        let keys = shortcuts();
        let server = self.current_server();
        let on = server.is_some();
        let ex = self.spaces.get(self.cur).map(|w| &w.explorer);
        let is_query = self.spaces.get(self.cur).and_then(|w| w.tabs.get(w.active)).is_some_and(|t| t.icon() == Icon::NewQuery);
        let mut add = |ui: &mut egui::Ui, enabled: bool, icon: Option<Icon>, label: &str, d: Do| {
            let key = keys.iter().rev().filter(|k| k.2 == d).min_by_key(|k| (k.1 == Key::F4, k.0.command as u8 + k.0.shift as u8));
            let key = key.map(|k| key_text(k.0, k.1)).unwrap_or_default();
            if menu_item(ui, enabled, icon, label, &key) {
                out.push(d);
            }
        };
        let mut picked = None;
        let mut obj = |ui: &mut egui::Ui, c: ObjCmd| {
            if let (Some(ex), Some(s)) = (ex, &server) {
                explorer::item(ui, ex, s, &mut picked, c);
            } else {
                let (l, i, k) = explorer::describe(c);
                menu_item(ui, false, i, &l, k);
            }
        };
        egui::MenuBar::new().ui(ui, |ui| {
            ui.menu_button("File", |ui| {
                add(ui, true, Some(Icon::Plug), "New connection…", Do::Connect);
                add(ui, on, None, "New connection using current settings", Do::CloneConnection);
                ui.separator();
                add(ui, on, Some(Icon::NewQuery), "New query editor", Do::NewQuery);
                obj(ui, ObjCmd::QueryBuilder);
                obj(ui, ObjCmd::ErDiagram);
                ui.separator();
                add(ui, on, Some(Icon::Folder), "Open in new tab…", Do::OpenFile);
                add(ui, is_query, None, "Open in current tab…", Do::Tab(Cmd::OpenHere));
                add(ui, on, Some(Icon::Save), "Save", Do::Tab(Cmd::Save));
                add(ui, is_query, None, "Save as…", Do::Tab(Cmd::SaveAs));
                ui.separator();
                add(ui, is_query, None, "Rename tab…", Do::RenameTab);
                add(ui, on, None, "Close tab", Do::CloseTab);
                add(ui, on, None, "Close all tabs", Do::CloseAllTabs);
                ui.separator();
                add(ui, on, None, "Disconnect", Do::Disconnect);
                add(ui, on, None, "Disconnect all", Do::DisconnectAll);
                add(ui, true, None, "Lock (disconnect and close the vault)", Do::Lock);
                ui.separator();
                add(ui, true, None, "Exit", Do::Quit);
            });
            ui.menu_button("Edit", |ui| {
                let t = Do::Tab;
                add(ui, is_query, Some(Icon::Run), "Execute query", t(Cmd::RunCurrent));
                add(ui, is_query, None, "Execute selected query", t(Cmd::RunSelected));
                add(ui, is_query, Some(Icon::RunAll), "Execute all queries", t(Cmd::RunAll));
                add(ui, is_query, Some(Icon::RunEdit), "Execute and edit result", t(Cmd::RunEdit));
                add(ui, is_query, Some(Icon::Stop), "Stop", t(Cmd::Stop));
                add(ui, is_query, Some(Icon::Chart), "Explain query", t(Cmd::Explain));
                ui.separator();
                for (l, d) in [("Undo", Do::Undo), ("Redo", Do::Redo), ("Cut", Do::Cut), ("Copy", Do::Copy), ("Paste", Do::PasteText)] {
                    add(ui, is_query, None, l, d);
                }
                add(ui, is_query, None, "Select all", Do::SelectAll);
                ui.separator();
                add(ui, is_query, Some(Icon::Search), "Find…", t(Cmd::Find));
                add(ui, is_query, None, "Find next", t(Cmd::FindNext));
                add(ui, is_query, None, "Replace…", t(Cmd::Replace));
                add(ui, is_query, None, "Go to line…", t(Cmd::Goto));
                ui.separator();
                ui.menu_button("      SQL formatter", |ui| {
                    add(ui, is_query, Some(Icon::Format), "Format current query", t(Cmd::FormatCurrent));
                    add(ui, is_query, None, "Format selected query", t(Cmd::FormatSelected));
                    add(ui, is_query, None, "Format all queries", t(Cmd::FormatAll));
                });
                ui.menu_button("      Advanced", |ui| {
                    add(ui, is_query, None, "Make selection upper case", t(Cmd::Upper));
                    add(ui, is_query, None, "Make selection lower case", t(Cmd::Lower));
                    add(ui, is_query, None, "Comment lines", t(Cmd::Comment));
                    add(ui, is_query, None, "Remove comment", t(Cmd::Uncomment));
                    ui.separator();
                    add(ui, is_query, None, "Insert from file…", t(Cmd::InsertFile));
                    add(ui, true, None, "Insert template…", Do::Snippets);
                    add(ui, is_query, None, "Reload autocomplete names", t(Cmd::ReloadCompletion));
                });
                ui.separator();
                add(ui, on, Some(Icon::Export), "Export result / table data…", t(Cmd::ExportResult));
                add(ui, on, None, "Refresh result / table data", t(Cmd::RefreshData));
                add(ui, on, None, "Switch grid / form / text view", t(Cmd::NextView));
                ui.separator();
                add(ui, on, None, "Refresh object browser", Do::Obj(ObjCmd::Refresh));
                add(ui, on, None, "Collapse all in object browser", Do::CollapseAll);
            });
            ui.menu_button("Favorites", |ui| {
                add(ui, true, Some(Icon::Text), "Organize favorites and templates…", Do::Snippets);
            });
            ui.menu_button("Database", |ui| {
                for c in [ObjCmd::CreateDatabase, ObjCmd::AlterDatabase] {
                    obj(ui, c);
                }
                ui.menu_button("      Create", |ui| {
                    for k in [
                        ObjectKind::Table,
                        ObjectKind::View,
                        ObjectKind::Procedure,
                        ObjectKind::Function,
                        ObjectKind::Trigger,
                        ObjectKind::Event,
                    ] {
                        obj(ui, ObjCmd::Create(k));
                    }
                });
                ui.menu_button("      More database operations", |ui| {
                    for c in [ObjCmd::DropDatabase, ObjCmd::TruncateDatabase, ObjCmd::EmptyDatabase, ObjCmd::RenameDatabase] {
                        obj(ui, c);
                    }
                });
                ui.separator();
                for c in [ObjCmd::Backup, ObjCmd::ExportData, ObjCmd::ScheduledBackup, ObjCmd::Restore] {
                    obj(ui, c);
                }
                ui.separator();
                for c in [ObjCmd::SchemaDoc, ObjCmd::ErDiagram, ObjCmd::ChangeColour] {
                    obj(ui, c);
                }
            });
            ui.menu_button("Table", |ui| {
                ui.menu_button("      Paste SQL statement", |ui| {
                    for p in [Paste::Insert, Paste::Update, Paste::Delete, Paste::Select] {
                        obj(ui, ObjCmd::Paste(p));
                    }
                });
                ui.separator();
                for c in [
                    ObjCmd::OpenTable,
                    ObjCmd::OpenTableNewTab,
                    ObjCmd::Create(ObjectKind::Table),
                    ObjCmd::Alter,
                    ObjCmd::ManageIndexes,
                    ObjCmd::ForeignKeys,
                ] {
                    obj(ui, c);
                }
                ui.menu_button("      More table operations", |ui| {
                    for c in [
                        ObjCmd::Rename,
                        ObjCmd::Truncate,
                        ObjCmd::Drop,
                        ObjCmd::ReorderColumns,
                        ObjCmd::Duplicate,
                        ObjCmd::ViewProperties,
                        ObjCmd::ChangeType,
                        ObjCmd::Optimizer,
                        ObjCmd::ShowCreate,
                    ] {
                        obj(ui, c);
                    }
                });
                ui.menu_button("      Table diagnostics", |ui| {
                    for d in Diagnostic::ALL {
                        obj(ui, ObjCmd::Diagnostics(d));
                    }
                });
                ui.separator();
                for c in [ObjCmd::Backup, ObjCmd::ExportData, ObjCmd::Import, ObjCmd::DataGen] {
                    obj(ui, c);
                }
                ui.separator();
                obj(ui, ObjCmd::Create(ObjectKind::Trigger));
            });
            ui.menu_button("Others", |ui| {
                // Follows the selection: its own entries, then the rest.
                let selected = ex.map(|e| e.selected.clone());
                let kinds = [ObjectKind::View, ObjectKind::Procedure, ObjectKind::Function, ObjectKind::Trigger, ObjectKind::Event];
                for k in kinds {
                    let mine = matches!(&selected, Some(explorer::Node::Object(_, o, _) | explorer::Node::Folder(_, o)) if *o == k)
                        || k == ObjectKind::Trigger && matches!(selected, Some(explorer::Node::TableTrigger(..)));
                    let word = match k {
                        ObjectKind::Procedure => "Stored procedure",
                        ObjectKind::View => "View",
                        ObjectKind::Function => "Function",
                        ObjectKind::Trigger => "Trigger",
                        _ => "Event",
                    };
                    ui.menu_button(format!("      {word}"), |ui| {
                        obj(ui, ObjCmd::Create(k));
                        if mine {
                            for c in [ObjCmd::Alter, ObjCmd::Rename, ObjCmd::Drop, ObjCmd::ShowCreate, ObjCmd::CopyName] {
                                obj(ui, c);
                            }
                        }
                    });
                }
                let part = match selected {
                    Some(explorer::Node::Column(..)) => Some("Column"),
                    Some(explorer::Node::Index(..)) => Some("Index"),
                    Some(explorer::Node::ForeignKey(..)) => Some("Foreign key"),
                    _ => None,
                };
                if let Some(word) = part {
                    ui.menu_button(format!("      {word}"), |ui| {
                        for c in [ObjCmd::Add, ObjCmd::Alter, ObjCmd::Drop, ObjCmd::CopyName] {
                            obj(ui, c);
                        }
                    });
                }
            });
            ui.menu_button("Tools", |ui| {
                obj(ui, ObjCmd::Users);
                obj(ui, ObjCmd::Flush);
                obj(ui, ObjCmd::Diagnostics(Diagnostic::Analyze));
                ui.separator();
                add(ui, on, Some(Icon::Info), "Info", Do::Tab(Cmd::ShowInfo));
                add(ui, on, Some(Icon::Clock), "History", Do::Tab(Cmd::ShowHistory));
                ui.separator();
                obj(ui, ObjCmd::Processes);
                obj(ui, ObjCmd::Dashboard);
                ui.separator();
                ui.menu_button("      Theme", |ui| {
                    for (t, l) in [(Theme::Light, "Light"), (Theme::Dark, "Dark"), (Theme::System, "Same as the system")] {
                        if ui.radio(self.settings.theme == t, l).clicked() {
                            picked_theme(ui, t);
                        }
                    }
                });
                add(ui, true, None, "Larger text", Do::Font(1.0));
                add(ui, true, None, "Smaller text", Do::Font(-1.0));
                add(ui, true, None, "Preferences…", Do::Settings);
            });
            ui.menu_button("Powertools", |ui| {
                obj(ui, ObjCmd::Compare);
                add(ui, true, Some(Icon::Clock), "Scheduled backups…", Do::Schedules);
                obj(ui, ObjCmd::Import);
                ui.separator();
                obj(ui, ObjCmd::QueryBuilder);
                obj(ui, ObjCmd::ErDiagram);
                obj(ui, ObjCmd::DataGen);
            });
            ui.menu_button("Window", |ui| {
                add(ui, true, None, if self.panes.browser { "Hide object browser" } else { "Show object browser" }, Do::Pane(1));
                add(ui, true, None, if self.panes.results { "Hide results" } else { "Show results" }, Do::Pane(2));
                add(ui, true, None, if self.panes.editor { "Hide SQL editor" } else { "Show SQL editor" }, Do::Pane(3));
                ui.separator();
                add(ui, on, None, "Next tab", Do::NextTab(1));
                add(ui, on, None, "Previous tab", Do::NextTab(-1));
                ui.separator();
                for (i, w) in self.spaces.iter().enumerate() {
                    let name = w.server.as_ref().map(|s| s.name.as_str()).unwrap_or("Tools");
                    add(ui, true, Some(Icon::Server), name, Do::Connection(i + 1));
                }
            });
            ui.menu_button("Help", |ui| {
                add(ui, true, None, "Keyboard shortcuts", Do::Shortcuts);
                add(ui, true, None, "Documentation", Do::Website("https://sqlvanta.senthilnasa.me"));
                ui.separator();
                add(ui, true, Some(Icon::Info), "About SQLvanta", Do::About);
            });
        });
        if let Some(c) = picked {
            out.push(Do::Obj(c));
        }
        if let Some(t) = ui.data_mut(|d| d.remove_temp::<Theme>(egui::Id::unique("picked-theme"))) {
            out.push(Do::Theme(t));
        }
    }

    fn toolbar(&mut self, ui: &mut egui::Ui, out: &mut Vec<Do>) {
        let s = self.current_server();
        let on = s.is_some();
        let w = self.spaces.get(self.cur);
        let query = w.and_then(|w| w.tabs.get(w.active)).filter(|t| t.icon() == Icon::NewQuery);
        let q = query.is_some();
        let running = query.is_some_and(|t| t.status().message.starts_with("Running"));
        let ok = |c: ObjCmd| match (w, &s) {
            (Some(w), Some(s)) => w.explorer.enabled(c, s),
            _ => false,
        };
        let mut b = |ui: &mut egui::Ui, icon: Icon, enabled: bool, tip: &str, d: Do| {
            if icons::button(ui, icon, 18.0, enabled, false, tip).clicked() {
                out.push(d);
            }
        };
        ui.spacing_mut().item_spacing.x = 1.0;
        let t = Do::Tab;
        b(ui, Icon::Plug, true, "New connection (Ctrl+M)", Do::Connect);
        b(ui, Icon::NewQuery, on, "New query editor (Ctrl+T)", Do::NewQuery);
        ui.separator();
        b(ui, Icon::Run, q && !running, "Execute query (F9)", t(Cmd::RunCurrent));
        b(ui, Icon::RunAll, q && !running, "Execute all queries (Shift+F9)", t(Cmd::RunAll));
        b(ui, Icon::RunEdit, q && !running, "Execute query and edit the result (F8)", t(Cmd::RunEdit));
        b(ui, Icon::Stop, running, "Stop the running query (Esc)", t(Cmd::Stop));
        ui.separator();
        b(ui, Icon::Refresh, on, "Refresh object browser (F5)", Do::Obj(ObjCmd::Refresh));
        let cur = query.and_then(|t| t.database()).or_else(|| w.and_then(|w| w.explorer.selected.database().map(str::to_string)));
        let mut pick = None;
        ui.add_enabled_ui(on, |ui| {
            egui::ComboBox::from_id_salt("toolbar-db").selected_text(cur.clone().unwrap_or_default()).width(180.0).height(420.0).show_ui(
                ui,
                |ui| {
                    for d in w.map(|w| w.explorer.databases()).unwrap_or_default() {
                        if ui.selectable_label(cur.as_deref() == Some(d.as_str()), &d).clicked() {
                            pick = Some(d);
                        }
                    }
                },
            )
        });
        ui.separator();
        for (i, c) in [
            (Icon::User, ObjCmd::Users),
            (Icon::DbImport, ObjCmd::Restore),
            (Icon::DbExport, ObjCmd::Backup),
            (Icon::TableAdd, ObjCmd::Create(ObjectKind::Table)),
            (Icon::Table, ObjCmd::OpenTable),
            (Icon::TableEdit, ObjCmd::Alter),
            (Icon::Index, ObjCmd::ManageIndexes),
            (Icon::TableKey, ObjCmd::ForeignKeys),
        ] {
            let (l, _, k) = explorer::describe(c);
            let tip = if k.is_empty() { l } else { format!("{l} ({k})") };
            b(ui, i, ok(c), &tip, Do::Obj(c));
        }
        ui.separator();
        b(ui, Icon::Format, q, "Format current query (F12)", t(Cmd::FormatCurrent));
        b(ui, Icon::Builder, ok(ObjCmd::QueryBuilder), "Query builder (Ctrl+K)", Do::Obj(ObjCmd::QueryBuilder));
        b(ui, Icon::Diagram, ok(ObjCmd::ErDiagram), "Schema designer (Ctrl+Alt+D)", Do::Obj(ObjCmd::ErDiagram));
        b(ui, Icon::DbSync, ok(ObjCmd::Compare), "Compare and synchronize (Ctrl+Q)", Do::Obj(ObjCmd::Compare));
        b(ui, Icon::Clock, true, "Scheduled backups (Ctrl+Alt+S)", Do::Schedules);
        b(ui, Icon::Chart, ok(ObjCmd::Dashboard), "Server dashboard", Do::Obj(ObjCmd::Dashboard));
        if let Some(d) = pick {
            if let Some(w) = self.spaces.get_mut(self.cur) {
                w.explorer.select_database(&d);
            }
            out.push(Do::Tab(Cmd::SetDatabase(d)));
        }
    }

    fn connection_tabs(&mut self, ui: &mut egui::Ui, out: &mut Vec<Do>) {
        let list: Vec<StripTab> = self
            .spaces
            .iter()
            .map(|w| match &w.server {
                Some(s) => StripTab {
                    icon: Some(Icon::Server),
                    label: s.name.clone(),
                    tip: format!("{}\n{}", s.session.profile().display_target(), s.session.info().label()),
                    closable: true,
                    color: s.color.map(theme::rgb),
                },
                None => StripTab { icon: Some(Icon::Text), label: "Tools".into(), tip: String::new(), closable: true, color: None },
            })
            .collect();
        let fill = ui.visuals().widgets.noninteractive.bg_stroke.color.gamma_multiply(if ui.visuals().dark_mode { 0.6 } else { 0.8 });
        let mut menu = None;
        let ev = strip(ui, egui::Id::unique("conn-strip"), &list, self.cur, true, fill, &mut |ui, i| {
            for (l, d) in [
                ("Disconnect", Do::Disconnect),
                ("Disconnect all", Do::DisconnectAll),
                ("New connection using current settings", Do::CloneConnection),
                ("Refresh object browser", Do::Obj(ObjCmd::Refresh)),
            ] {
                if menu_item(ui, true, None, l, "") {
                    menu = Some((i, d));
                }
            }
        });
        match ev {
            Some(StripEvent::Select(i)) => self.cur = i,
            Some(StripEvent::Close(i)) => self.request_close(Closing::Connection(i), ui.ctx()),
            Some(StripEvent::New) => out.push(Do::Connect),
            Some(StripEvent::Move(a, b)) => {
                let w = self.spaces.remove(a);
                self.spaces.insert(b, w);
                self.cur = b;
            }
            _ => {}
        }
        if let Some((i, d)) = menu {
            self.cur = i;
            out.push(d);
        }
    }

    fn query_tabs(&mut self, ui: &mut egui::Ui, out: &mut Vec<Do>) {
        let Some(w) = self.spaces.get_mut(self.cur) else { return };
        let list: Vec<StripTab> =
            w.tabs.iter().map(|t| StripTab { icon: Some(t.icon()), label: t.title(), tip: t.tip(), closable: true, color: None }).collect();
        let id = egui::Id::unique(("tab-strip", w.id()));
        let fill = theme::strip(ui.visuals().dark_mode);
        let mut close = None;
        let mut rename = None;
        let ev = strip(ui, id, &list, w.active, w.server.is_some(), fill, &mut |ui, i| {
            if menu_item(ui, list[i].icon == Some(Icon::NewQuery), None, "Rename tab…", "Alt+F2") {
                rename = Some(i);
            }
            ui.separator();
            for (l, k, c) in [
                ("Close tab", "Alt+L", Closing::Tab(i)),
                ("Close other tabs", "", Closing::OtherTabs(i)),
                ("Close all tabs", "", Closing::AllTabs),
            ] {
                if menu_item(ui, true, None, l, k) {
                    close = Some(c);
                }
            }
            ui.separator();
            if menu_item(ui, true, Some(Icon::Copy), "Copy name / file path", "") {
                ui.ctx().copy_text(list[i].tip.clone());
            }
        });
        match ev {
            Some(StripEvent::Select(i)) => w.active = i,
            Some(StripEvent::Double(i)) if list[i].icon == Some(Icon::NewQuery) => rename = Some(i),
            Some(StripEvent::Close(i)) => close = Some(Closing::Tab(i)),
            Some(StripEvent::New) => out.push(Do::NewQuery),
            Some(StripEvent::Move(a, b)) => {
                let t = w.tabs.remove(a);
                w.tabs.insert(b, t);
                w.active = b;
            }
            _ => {}
        }
        if let Some(i) = rename {
            w.active = i;
            out.push(Do::RenameTab);
        }
        if let Some(c) = close {
            self.request_close(c, ui.ctx());
        }
    }

    fn status_bar(&self, ui: &mut egui::Ui) {
        let w = self.spaces.get(self.cur);
        let st: TabStatus = w.and_then(|w| w.tabs.get(w.active)).map(|t| t.status()).unwrap_or_default();
        let secs = |d: std::time::Duration| format!("{:.3} sec", d.as_secs_f64());
        ui.horizontal(|ui| {
            if !self.connecting.is_empty() {
                ui.spinner();
                ui.label(format!("Connecting to {}…", self.connecting.iter().map(|c| c.0.as_str()).collect::<Vec<_>>().join(", ")));
            } else if let Some(s) = w.and_then(|w| w.server.as_ref()) {
                let info = s.session.info();
                if s.session.profile().read_only {
                    ui.label(RichText::new("READ-ONLY").strong().color(theme::WARNING));
                    ui.separator();
                }
                let text = if st.message.is_empty() { format!("{} — {}", s.name, info.label()) } else { st.message.clone() };
                let net = s.session.profile().engine.is_networked();
                let enc = match (net, info.tls, s.session.profile().ssh.enabled) {
                    (false, ..) => "Local file",
                    (_, _, true) => "Connected through an SSH tunnel",
                    (_, true, _) => "Encrypted connection (TLS)",
                    _ => "The connection is not encrypted",
                };
                ui.label(text).on_hover_text(format!("{}\n{enc}", s.session.profile().display_target()));
            } else {
                ui.label(RichText::new("Not connected").color(theme::muted(ui)));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let mut seg = |t: String, w: f32| {
                    ui.add_sized([w, 16.0], egui::Label::new(t).truncate());
                    ui.separator();
                };
                seg(format!("Connections: {}", self.servers.len()), 105.0);
                seg(st.line_col.map(|(l, c)| format!("Ln {l}, Col {c}")).unwrap_or_default(), 100.0);
                seg(st.rows.map(|n| format!("{n} row(s)")).unwrap_or_default(), 90.0);
                seg(st.total.map(|d| format!("Total: {}", secs(d))).unwrap_or_default(), 120.0);
                seg(st.exec.map(|d| format!("Exec: {}", secs(d))).unwrap_or_default(), 120.0);
            });
        });
    }

    fn start_page(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, out: &mut Vec<Do>) {
        ui.vertical_centered(|ui| {
            ui.add_space((ui.available_height() * 0.14).max(12.0));
            if let Some(logo) = crate::assets::logo_texture(ui.ctx()) {
                ui.add(egui::Image::new(&logo).fit_to_exact_size(egui::vec2(84.0, 84.0)));
            }
            ui.label(RichText::new("SQLvanta").size(28.0).strong().color(theme::ACCENT));
            ui.add_space(8.0);
            if ui.add(egui::Button::new("New connection…").min_size(egui::vec2(260.0, 30.0))).clicked() {
                out.push(Do::Connect);
            }
            ui.add_space(12.0);
            let profiles = self.profiles.profiles.clone();
            if !profiles.is_empty() {
                ui.label(RichText::new("Saved connections").color(theme::muted(ui)));
            }
            egui::ScrollArea::vertical().show(ui, |ui| {
                for p in profiles {
                    let text = RichText::new(&p.name);
                    let text = p.color.map(|c| text.clone().color(theme::rgb(c))).unwrap_or(text);
                    let b = ui.add(egui::Button::new(text).min_size(egui::vec2(260.0, 26.0))).on_hover_text(p.display_target());
                    if b.clicked() {
                        self.connect(ctx, p, None, None);
                    }
                }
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
            let label = if c.danger { RichText::new(&c.confirm_label).color(theme::DANGER) } else { RichText::new(&c.confirm_label) };
            let title = if c.danger { RichText::new(format!("⚠ {}", c.title)).color(theme::DANGER) } else { RichText::new(&c.title) };
            match ask(ctx, "confirm", title, &c.message, label) {
                Some(true) => {
                    if let Some(c) = self.confirm.take() {
                        actions.push(c.then);
                    }
                }
                Some(false) => self.confirm = None,
                None => {}
            }
        }
        if let Some(c) = self.closing {
            let what = match c {
                Closing::Tab(i) => {
                    let t = self.spaces.get(self.cur).and_then(|w| w.tabs.get(i)).map(|t| t.title()).unwrap_or_default();
                    format!("“{}” has unsaved changes.", t.trim_end_matches(" •"))
                }
                Closing::Quit | Closing::AllConnections => "Some tabs have unsaved changes or queries.".into(),
                _ => "Some of these tabs have unsaved changes or queries.".into(),
            };
            let discard = RichText::new("Discard and close").color(theme::DANGER);
            match ask(ctx, "close", RichText::new("Unsaved changes"), &format!("{what} Close anyway?"), discard) {
                Some(true) => {
                    self.closing = None;
                    self.do_close(c, ctx);
                }
                Some(false) => self.closing = None,
                None => {}
            }
        }
        if let Some((i, mut name)) = self.rename.take() {
            let mut done = None;
            egui::Modal::new(egui::Id::unique("rename-tab")).show(ctx, |ui| {
                ui.heading("Rename tab");
                let r = ui.text_edit_singleline(&mut name);
                if !r.has_focus() && !r.lost_focus() {
                    r.request_focus();
                }
                ui.horizontal(|ui| {
                    if ui.button("OK").clicked() || ui.input(|i| i.key_pressed(Key::Enter)) {
                        done = Some(true);
                    }
                    if ui.button("Cancel").clicked() || ui.input(|i| i.key_pressed(Key::Escape)) {
                        done = Some(false);
                    }
                });
            });
            match done {
                Some(true) if !name.trim().is_empty() => {
                    if let Some(w) = self.spaces.get_mut(self.cur) {
                        w.active = i.min(w.tabs.len().saturating_sub(1));
                    }
                    self.tab_command(&Cmd::Rename(name.trim().to_string()), ctx, actions);
                }
                Some(_) => {}
                None => self.rename = Some((i, name)),
            }
        }
        if let Some(mut e) = self.export.take() {
            if e.ui(ctx, &mut self.toasts) {
                self.export = Some(e);
            }
        }
        if self.show_shortcuts {
            egui::Window::new("Keyboard shortcuts").open(&mut self.show_shortcuts).collapsible(false).default_size([520.0, 520.0]).show(
                ctx,
                |ui| {
                    egui::ScrollArea::vertical().show(ui, |ui| {
                        egui::Grid::new("keys").striped(true).num_columns(2).spacing([24.0, 4.0]).show(ui, |ui| {
                            let mut rows: Vec<(String, String)> = Vec::new();
                            for (m, k, _, text) in shortcuts() {
                                if !text.is_empty() {
                                    match rows.iter_mut().find(|r| r.1 == text) {
                                        Some(r) => r.0 = format!("{}, {}", r.0, key_text(m, k)),
                                        None => rows.push((key_text(m, k), text.to_string())),
                                    }
                                }
                            }
                            for (k, d) in [
                                ("Ctrl+Space", "Autocomplete"),
                                ("Esc", "Stop the running query"),
                                ("F2", "Edit the cell (in a grid), rename (in the browser)"),
                                ("Del", "Delete rows (in a grid), drop (in the browser)"),
                                ("Shift+Del", "Empty the table or database (in the browser)"),
                                ("Shift+-", "Collapse all (in the browser)"),
                                ("Ctrl+C", "Copy the cell or the selected rows"),
                            ] {
                                rows.push((k.into(), d.into()));
                            }
                            rows.sort_by(|a, b| a.1.cmp(&b.1));
                            for (k, d) in rows {
                                ui.label(d);
                                ui.label(RichText::new(k).monospace().strong());
                                ui.end_row();
                            }
                        });
                    });
                },
            );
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

    /// True while a dialog should receive the keyboard instead.
    fn modal_open(&self) -> bool {
        self.confirm.is_some()
            || self.spaces.get(self.cur).is_some_and(|w| w.explorer.has_dialog())
            || self.closing.is_some()
            || self.rename.is_some()
            || self.export.is_some()
            || self.manager.open
            || self.pw_prompt.profile.is_some()
    }

    /// Screens for the screenshot tool (debug builds only).
    fn dev_target(&mut self, ctx: &egui::Context, actions: &mut Vec<Action>) {
        let Some(target) = self.dev_open.clone() else { return };
        let first = self.profiles.profiles.iter().find(|p| self.servers.contains_key(&p.id)).map(|p| p.id);
        let (true, Some(id)) = (self.connecting.is_empty(), first) else { return };
        self.dev_open = None;
        self.goto_server(id);
        let db = self.servers[&id].session.profile().database.clone();
        if let Some(w) = self.workspace(id) {
            w.explorer.reveal(explorer::Node::Folder(db, ObjectKind::Table));
        }
        let obj = |c| Do::Obj(c);
        match target.split_once(':').unwrap_or((target.as_str(), "")) {
            ("query" | "run", sql) => {
                self.query_command(&Cmd::Insert(sql.into()), ctx, actions);
                if target.starts_with("run:") {
                    self.tab_command(&Cmd::RunEdit, ctx, actions);
                }
            }
            ("lower", n) => {
                self.tab_command(&Cmd::LowerTab(n.parse().unwrap_or(1)), ctx, actions);
            }
            ("connections", _) => self.manager.open = true,
            ("shortcuts", _) => self.show_shortcuts = true,
            ("dashboard", _) => self.perform(obj(ObjCmd::Dashboard), ctx, actions),
            ("builder", _) => self.perform(obj(ObjCmd::QueryBuilder), ctx, actions),
            ("er", _) => self.perform(obj(ObjCmd::ErDiagram), ctx, actions),
            ("users", _) => self.perform(obj(ObjCmd::Users), ctx, actions),
            ("backup", _) => self.perform(obj(ObjCmd::Backup), ctx, actions),
            ("compare", _) => self.perform(obj(ObjCmd::Compare), ctx, actions),
            (t, view) => {
                if let Some((d, t)) = t.split_once('.') {
                    let (database, table) = (d.to_string(), t.to_string());
                    let node = explorer::Node::Object(database.clone(), ObjectKind::Table, table.clone());
                    if let Some(w) = self.workspace(id) {
                        w.explorer.reveal(node);
                    }
                    let cmd = match view {
                        "newdb" => Some(ObjCmd::CreateDatabase),
                        "event" => Some(ObjCmd::Create(ObjectKind::Event)),
                        "duplicate" => Some(ObjCmd::Duplicate),
                        "diag" => Some(ObjCmd::Diagnostics(Diagnostic::Analyze)),
                        "flush" => Some(ObjCmd::Flush),
                        "optimizer" => Some(ObjCmd::Optimizer),
                        _ => None,
                    };
                    if let Some(c) = cmd {
                        return self.perform(obj(c), ctx, actions);
                    }
                    match view {
                        "dbinfo" => {
                            if let Some(w) = self.workspace(id) {
                                w.explorer.reveal(explorer::Node::Database(database));
                            }
                            self.perform(Do::Tab(Cmd::ShowInfo), ctx, actions)
                        }
                        "tree" => {
                            if let Some(w) = self.workspace(id) {
                                w.explorer.reveal(explorer::Node::Index(database, table, "PRIMARY".into()));
                            }
                        }
                        "alter" => self.perform(obj(ObjCmd::Alter), ctx, actions),
                        "info" => self.perform(Do::Tab(Cmd::ShowInfo), ctx, actions),
                        _ => actions.push(Action::OpenTable { server: id, database, table, is_view: false, new_tab: false }),
                    }
                }
            }
        }
    }
}

fn picked_theme(ui: &egui::Ui, t: Theme) {
    ui.data_mut(|d| d.insert_temp(egui::Id::unique("picked-theme"), t));
}

fn selection_of(e: &Explorer) -> Selection {
    Selection {
        database: e.selected.database().filter(|d| !d.is_empty()).map(str::to_string),
        table: e.selected.table().map(|t| (t.1.to_string(), t.2)),
        object: match &e.selected {
            explorer::Node::Object(_, k, n) if !matches!(k, ObjectKind::Table | ObjectKind::View) => Some((*k, n.clone())),
            explorer::Node::TableTrigger(_, _, n) => Some((ObjectKind::Trigger, n.clone())),
            _ => None,
        },
    }
}

/// Modal question; `None` while undecided.
fn ask(ctx: &egui::Context, id: &str, title: RichText, message: &str, ok: RichText) -> Option<bool> {
    let mut decision = None;
    egui::Modal::new(egui::Id::unique(id)).show(ctx, |ui| {
        ui.set_max_width(480.0);
        ui.heading(title);
        ui.add_space(4.0);
        egui::ScrollArea::vertical().max_height(320.0).show(ui, |ui| ui.label(message));
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            if ui.button(ok).clicked() {
                decision = Some(true);
            }
            if ui.button("Cancel").clicked() || ui.input(|i| i.key_pressed(Key::Escape)) {
                decision = Some(false);
            }
        });
    });
    decision
}

impl eframe::App for SqlVantaApp {
    fn raw_input_hook(&mut self, _ctx: &egui::Context, raw: &mut egui::RawInput) {
        raw.events.append(&mut self.inject);
    }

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

        // Ask before quitting with unsaved work (not for the screenshot tool).
        if ctx.input(|i| i.viewport().close_requested())
            && !self.allow_quit
            && self.devshot.is_none()
            && self.spaces.iter().any(|w| w.dirty())
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.closing = Some(Closing::Quit);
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
        self.dev_target(&ctx, &mut actions);

        let title = match self.spaces.get(self.cur).and_then(|w| w.server.as_ref().map(|s| (w, s))) {
            Some((w, s)) => {
                let db = w.explorer.selected.database().unwrap_or_default();
                format!("SQLvanta - [{}/{db} - {}]", s.name, s.session.profile().display_target())
            }
            None => "SQLvanta".into(),
        };
        if title != self.title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.title = title;
        }
        let dropped: Vec<PathBuf> =
            ctx.input(|i| i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).filter(|p| p.is_file()).collect());
        if !dropped.is_empty() {
            self.open_files(dropped);
        }

        let mut todo: Vec<Do> = Vec::new();
        if !self.modal_open() {
            ctx.input_mut(|i| {
                for (m, k, d, _) in shortcuts() {
                    if i.consume_shortcut(&KeyboardShortcut::new(m, k)) {
                        todo.push(d);
                    }
                }
            });
        }

        let chrome = theme::chrome_frame(&ctx);
        egui::Panel::top("menu").frame(chrome).show(ui, |ui| {
            self.menu_bar(ui, &mut todo);
            ui.horizontal(|ui| self.toolbar(ui, &mut todo));
        });
        egui::Panel::bottom("status").frame(chrome).show(ui, |ui| self.status_bar(ui));
        if !self.spaces.is_empty() {
            egui::Panel::top("connections").frame(egui::Frame::new()).show(ui, |ui| self.connection_tabs(ui, &mut todo));
        }
        let dark = theme::is_dark(self.settings.theme, &ctx);
        if let Some(w) = self.spaces.get_mut(self.cur).filter(|_| self.panes.browser) {
            if let Some(s) = w.server.clone() {
                egui::Panel::left("explorer")
                    .frame(
                        egui::Frame::new().fill(theme::tinted(theme::tree_bg(dark), s.color)).inner_margin(egui::Margin::symmetric(6, 4)),
                    )
                    .resizable(true)
                    .default_size(270.0)
                    .min_size(150.0)
                    .show(ui, |ui| w.explorer.ui(ui, &s, &mut actions, &mut self.toasts));
            }
        }
        if let Some(w) = self.spaces.get_mut(self.cur) {
            if let Some(s) = w.server.clone() {
                w.explorer.dialogs_ui(&ctx, &s, &mut actions, &mut self.toasts);
            }
        }
        egui::CentralPanel::default().frame(egui::Frame::new().fill(ctx.global_style().visuals.panel_fill)).show(ui, |ui| {
            if self.spaces.is_empty() {
                self.start_page(ui, &ctx, &mut todo);
                return;
            }
            ui.spacing_mut().item_spacing.y = 0.0;
            self.query_tabs(ui, &mut todo);
            let Some(w) = self.spaces.get_mut(self.cur) else { return };
            let mut actx = AppCtx {
                settings: &self.settings,
                servers: &self.servers,
                history: &mut self.history,
                toasts: &mut self.toasts,
                actions: &mut actions,
                data_dir: &self.data_dir,
                dark,
                selection: selection_of(&w.explorer),
                panes: self.panes,
            };
            match w.tabs.get_mut(w.active) {
                Some(tab) => {
                    let is_query = tab.icon() == Icon::NewQuery;
                    let margin = if is_query { 0 } else { 6 };
                    egui::Frame::new().inner_margin(margin).show(ui, |ui| {
                        if !is_query {
                            ui.spacing_mut().item_spacing.y = 3.0;
                        }
                        ui.push_id(("tab", w.active), |ui| tab.ui(ui, &mut actx));
                    });
                }
                None => {
                    ui.vertical_centered(|ui| {
                        ui.add_space(ui.available_height() * 0.35);
                        if ui.button("New query editor  (Ctrl+T)").clicked() {
                            todo.push(Do::NewQuery);
                        }
                    });
                }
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
        let lock = todo.contains(&Do::Lock);
        for d in todo {
            self.perform(d, &ctx, &mut actions);
        }
        if lock && self.spaces.is_empty() {
            self.vault = None;
        }
        self.handle_actions(&ctx, actions);
        self.toasts.show(&ctx);
    }

    fn save(&mut self, _storage: &mut dyn eframe::Storage) {
        let _ = self.settings.save(&self.data_dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortcuts_are_unique_and_named() {
        let all = shortcuts();
        for (i, a) in all.iter().enumerate() {
            for b in &all[i + 1..] {
                assert!(a.0 != b.0 || a.1 != b.1, "{} used twice", key_text(a.0, a.1));
            }
        }
        assert_eq!(key_text(CTRL | SHIFT, Key::B), "Ctrl+Shift+B");
    }
}
