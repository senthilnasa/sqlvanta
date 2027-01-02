//! Application shell: one workspace per connection (object browser and
//! tabs), menu bar, toolbar, shortcuts, status bar and dialogs.

use crate::i18n::tr;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use egui::{Key, KeyboardShortcut, Modifiers, RichText};
use sqlvanta_core::config::{Settings, Theme};
use sqlvanta_core::db::meta::ObjectKind;
use sqlvanta_core::engine::Session;
use sqlvanta_core::profile::{profiles_from_env, ConnectionProfile, EngineKind};
use sqlvanta_core::sql::txn::{End, StartMode, TxnCommand};
use sqlvanta_core::store::{History, ProfileStore, Recent, SavedConnection, SavedTab, SessionFile};
use sqlvanta_core::vault::Vault;
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::connections::{ConnectionManager, ManagerAction, PasswordPrompt};
use crate::explorer::{self, Explorer, ObjCmd, Paste};
use crate::help::{self, ErrorDialog, UpdateCheck};
use crate::icons::{self, menu_item, Icon};
use crate::login::{Login, LoginResult};
use crate::prefs::Preferences;
use crate::runtime::{self, Task};
use crate::session::{self, Keeper};
use crate::tabs::{
    query::transaction_menu, query::QueryTab, table::TableTab, Action, AppCtx, Cmd, Panes, Selection, ServerHandle, TabStatus, TabView,
};
use crate::theme;
use crate::toast::Toasts;
use crate::transfer::Transfer;
use crate::widgets::strip::{strip, strip_with, StripEvent, StripTab};
use sqlvanta_core::db::ops::Diagnostic;

#[path = "app_nosql.rs"]
mod app_nosql;

type ConnectTask = Task<Result<(ConnectionProfile, Session), String>>;
/// A task running at least this long is worth a signal when it ends.
const LONG_TASK: Duration = Duration::from_secs(5);

/// Identity of a tab while it is open.
fn tab_id(t: &dyn TabView) -> usize {
    t as *const dyn TabView as *const u8 as usize
}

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
    /// The browser of a MongoDB or Redis connection, used instead of `explorer`.
    nosql: Option<crate::nosql::Browser>,
    tabs: Vec<Box<dyn TabView>>,
    active: usize,
    counter: usize,
}

impl Workspace {
    fn new(server: Option<ServerHandle>) -> Self {
        let nosql = server.as_ref().and_then(crate::nosql::Browser::new);
        Self { server, explorer: Explorer::default(), nosql, tabs: Vec::new(), active: 0, counter: 0 }
    }

    fn id(&self) -> Option<Uuid> {
        self.server.as_ref().map(|s| s.id)
    }

    fn add(&mut self, tab: Box<dyn TabView>) {
        if let Some(k) = tab.key() {
            if let Some(i) = self.tabs.iter().position(|t| t.key().as_deref() == Some(k.as_str())) {
                self.active = i;
                self.tabs[i].show_start(tab.start());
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
        if let Some(b) = &self.nosql {
            let tab = b.new_tab(&s, database, sql, self.counter);
            self.add(tab);
            return;
        }
        let db = database
            .or_else(|| self.explorer.selected.database().map(str::to_string))
            .or_else(|| Some(s.session.start_database()).filter(|d| !d.is_empty()));
        self.add(Box::new(QueryTab::new(s, db, sql, self.counter).ready()));
    }

    /// Whether closing the workspace would lose something worth asking about.
    fn dirty(&self, prompt: bool) -> bool {
        self.tabs.iter().any(|t| unsaved(t.as_ref(), prompt))
    }

    /// Put the tabs of a saved session back.
    fn restore(&mut self, saved: SavedConnection) {
        let Some(server) = self.server.clone() else { return };
        for t in saved.tabs {
            self.counter += 1;
            let tab = match &self.nosql {
                Some(b) => b.restore_tab(&server, t, self.counter),
                None => Box::new(QueryTab::restore(server.clone(), t, self.counter)) as Box<dyn TabView>,
            };
            self.tabs.push(tab);
        }
        self.active = saved.active.min(self.tabs.len().saturating_sub(1));
    }

    /// The query tabs as they are written to the session file.
    fn saved_tabs(&self) -> (Vec<SavedTab>, usize) {
        let mut active = 0;
        let mut tabs = Vec::new();
        for (i, t) in self.tabs.iter().enumerate() {
            if let Some(saved) = t.snapshot() {
                if i <= self.active {
                    active = tabs.len();
                }
                tabs.push(saved);
            }
        }
        (tabs, active)
    }
}

/// With the prompt switched off only unsaved data is asked about.
fn unsaved(t: &dyn TabView, prompt: bool) -> bool {
    if prompt {
        t.dirty()
    } else {
        t.unsaved_data()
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
    Lock,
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
    AiApps,
    Lock,
    Quit,
    Schedules,
    Report,
    Snippets,
    Shortcuts,
    Help,
    CheckUpdates,
    OpenLog,
    ExportConnections,
    ImportConnections,
    OpenRecent(PathBuf),
    OpenSession,
    SaveSession,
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
    /// A command of the MongoDB or Redis menus.
    Nosql(crate::nosql::Menu),
}

const CTRL: Modifiers = Modifiers::COMMAND;
const SHIFT: Modifiers = Modifiers::SHIFT;
const ALT: Modifiers = Modifiers::ALT;
const NONE: Modifiers = Modifiers::NONE;

/// Every global shortcut: keys, action and its line in the shortcut list.
/// The first entry for an action is the one shown in the menus.
fn shortcuts(execute_f5: bool) -> Vec<(Modifiers, Key, Do, &'static str)> {
    let cs = CTRL | SHIFT;
    let ca = CTRL | ALT;
    let sa = SHIFT | ALT;
    let t = Do::Tab;
    let o = Do::Obj;
    let mut v = vec![
        (CTRL, Key::M, Do::Connect, tr("New connection")),
        (CTRL, Key::N, Do::CloneConnection, tr("New connection with the current settings")),
        (CTRL, Key::W, Do::Disconnect, tr("Disconnect")),
        (CTRL, Key::F4, Do::Disconnect, tr("Disconnect")),
        (CTRL, Key::Tab, Do::NextConnection(1), tr("Next connection")),
        (cs, Key::Tab, Do::NextConnection(-1), tr("Previous connection")),
        (CTRL, Key::T, Do::NewQuery, tr("New query editor")),
        (ALT, Key::L, Do::CloseTab, tr("Close the current tab")),
        (ALT, Key::F2, Do::RenameTab, tr("Rename the current tab")),
        (CTRL, Key::PageDown, Do::NextTab(1), tr("Next tab")),
        (CTRL, Key::PageUp, Do::NextTab(-1), tr("Previous tab")),
        (CTRL, Key::O, Do::OpenFile, tr("Open a file in a new tab")),
        (cs, Key::O, t(Cmd::OpenHere), tr("Open a file in the current tab")),
        (CTRL, Key::S, t(Cmd::Save), tr("Save the file or the edited rows")),
        (ALT, Key::S, t(Cmd::Save), tr("Save the file or the edited rows")),
        (cs, Key::S, t(Cmd::SaveAs), tr("Save as")),
        (NONE, Key::F9, t(Cmd::RunCurrent), tr("Execute the current query")),
        (CTRL, Key::Enter, t(Cmd::RunCurrent), tr("Execute the current query")),
        (CTRL, Key::F9, t(Cmd::RunSelected), tr("Execute the selected query")),
        (SHIFT, Key::F9, t(Cmd::RunAll), tr("Execute all queries")),
        (cs, Key::Enter, t(Cmd::RunAll), tr("Execute all queries")),
        (NONE, Key::F8, t(Cmd::RunEdit), tr("Execute the query and edit its result")),
        (NONE, Key::F12, t(Cmd::FormatCurrent), tr("Format the current query")),
        (CTRL, Key::F12, t(Cmd::FormatSelected), tr("Format the selected query")),
        (SHIFT, Key::F12, t(Cmd::FormatAll), tr("Format all queries")),
        (cs, Key::U, t(Cmd::Upper), tr("Selection to upper case")),
        (cs, Key::L, t(Cmd::Lower), tr("Selection to lower case")),
        (cs, Key::C, t(Cmd::Comment), tr("Comment lines")),
        (cs, Key::R, t(Cmd::Uncomment), tr("Remove comment")),
        (CTRL, Key::F, t(Cmd::Find), tr("Find")),
        (NONE, Key::F3, t(Cmd::FindNext), tr("Find next")),
        (SHIFT, Key::F3, t(Cmd::FindPrevious), tr("Find previous")),
        (CTRL, Key::F2, t(Cmd::ToggleBookmark), tr("Set or remove a bookmark")),
        (CTRL, Key::F3, t(Cmd::NextBookmark), tr("Next bookmark")),
        (cs, Key::F3, t(Cmd::PreviousBookmark), tr("Previous bookmark")),
        (cs, Key::F2, t(Cmd::ClearBookmarks), tr("Remove all bookmarks")),
        (CTRL, Key::H, t(Cmd::Replace), tr("Replace")),
        (CTRL, Key::G, t(Cmd::Goto), tr("Go to line")),
        (cs, Key::T, t(Cmd::Template), tr("Insert a SQL template")),
        (cs, Key::A, t(Cmd::ToggleAssistant), tr("Show or hide the AI assistant")),
        (cs, Key::F, t(Cmd::AddFavorite), tr("Add the statement to the favorites")),
        (ALT, Key::C, t(Cmd::CopyOneLine), tr("Copy the statement as one line")),
        (CTRL, Key::E, t(Cmd::FocusEditor), tr("Go to the SQL editor")),
        (CTRL, Key::R, t(Cmd::FocusResults), tr("Go to the result")),
        (CTRL, Key::L, t(Cmd::NextView), tr("Switch grid, form, text and chart view")),
        (cs, Key::G, t(Cmd::ShowChart), tr("Chart the result or table data")),
        (cs, Key::E, t(Cmd::ExportResult), tr("Export the result or table data")),
        (ALT, Key::F5, t(Cmd::RefreshData), tr("Refresh the result or table data")),
        (cs, Key::I, t(Cmd::ShowInfo), tr("Show the Info tab")),
        (cs, Key::H, t(Cmd::ShowHistory), tr("Show the History tab")),
        (NONE, Key::F5, o(ObjCmd::Refresh), tr("Refresh the object browser")),
        (CTRL, Key::B, Do::Browser, tr("Go to the object browser")),
        (cs, Key::B, Do::Filter, tr("Go to the object browser filter")),
        (NONE, Key::F11, o(ObjCmd::OpenTable), tr("Open the selected table")),
        (CTRL, Key::F11, o(ObjCmd::OpenTableNewTab), tr("Open the selected table in a new tab")),
        (sa, Key::I, o(ObjCmd::Paste(Paste::Insert)), tr("Paste an INSERT statement")),
        (sa, Key::U, o(ObjCmd::Paste(Paste::Update)), tr("Paste an UPDATE statement")),
        (sa, Key::D, o(ObjCmd::Paste(Paste::Delete)), tr("Paste a DELETE statement")),
        (sa, Key::S, o(ObjCmd::Paste(Paste::Select)), tr("Paste a SELECT statement")),
        (CTRL, Key::D, o(ObjCmd::CreateDatabase), tr("Create a database")),
        (NONE, Key::F4, o(ObjCmd::Create(ObjectKind::Table)), tr("Create a table")),
        (NONE, Key::F6, o(ObjCmd::Alter), tr("Alter the selected object")),
        (NONE, Key::F7, o(ObjCmd::ManageIndexes), tr("Manage indexes")),
        (NONE, Key::F10, o(ObjCmd::ForeignKeys), tr("Relationships / foreign keys")),
        (ca, Key::E, o(ObjCmd::Backup), tr("Backup as SQL dump")),
        (ca, Key::C, o(ObjCmd::ExportData), tr("Export table data")),
        (ca, Key::T, o(ObjCmd::Diagnostics(Diagnostic::Analyze)), tr("Table diagnostics")),
        (ca, Key::F, o(ObjCmd::Flush), tr("Flush")),
        (ca, Key::R, o(ObjCmd::ReorderColumns), tr("Reorder columns")),
        (ca | SHIFT, Key::S, o(ObjCmd::SchemaDoc), tr("Create the schema of a database in HTML")),
        (cs, Key::Q, o(ObjCmd::Restore), tr("Execute an SQL script")),
        (cs, Key::M, o(ObjCmd::Import), tr("Import data from a file")),
        (cs, Key::X, o(ObjCmd::Import), tr("Import XML data")),
        (ca, Key::O, o(ObjCmd::ImportExternal), tr("Import external data")),
        (CTRL, Key::Q, o(ObjCmd::Compare), tr("Schema synchronization")),
        (ca, Key::W, o(ObjCmd::DataSync), tr("Data synchronization")),
        (ca, Key::D, o(ObjCmd::ErDiagram), tr("Schema designer")),
        (CTRL, Key::K, o(ObjCmd::QueryBuilder), tr("Query builder")),
        (CTRL, Key::U, o(ObjCmd::AddUser), tr("Add a new user")),
        (ca, Key::U, o(ObjCmd::EditUser), tr("Edit a user")),
        (cs, Key::W, o(ObjCmd::Privileges), tr("Manage privileges")),
        (cs, Key::D, o(ObjCmd::DataSearch), tr("Data search")),
        (ca, Key::S, o(ObjCmd::ScheduledBackup), tr("Scheduled backup")),
        (ca, Key::N, Do::Report, tr("SQL scheduler and reporting")),
        (cs, Key::Num1, Do::Pane(1), tr("Show or hide the object browser")),
        (cs, Key::Num2, Do::Pane(2), tr("Show or hide the results")),
        (cs, Key::Num3, Do::Pane(3), tr("Show or hide the SQL editor")),
        (CTRL, Key::Plus, Do::Font(1.0), tr("Larger text")),
        (CTRL, Key::Equals, Do::Font(1.0), tr("Larger text")),
        (CTRL, Key::Minus, Do::Font(-1.0), tr("Smaller text")),
        (NONE, Key::F1, Do::Help, tr("Help for this screen")),
        (SHIFT, Key::F1, Do::Shortcuts, tr("This list")),
    ];
    const NUM: [Key; 9] = [Key::Num1, Key::Num2, Key::Num3, Key::Num4, Key::Num5, Key::Num6, Key::Num7, Key::Num8, Key::Num9];
    for (i, k) in NUM.into_iter().enumerate() {
        v.push((CTRL, k, Do::Connection(i + 1), if i == 0 { tr("Connection 1 to 8, 9 = last") } else { "" }));
        v.push((ALT, k, t(Cmd::LowerTab(i + 1)), if i == 0 { tr("Result tab 1 to 8, 9 = last") } else { "" }));
    }
    // The preference swaps the execute and refresh keys.
    if execute_f5 {
        for s in v.iter_mut().filter(|s| !s.0.alt) {
            s.1 = match s.1 {
                Key::F5 => Key::F9,
                Key::F9 => Key::F5,
                k => k,
            };
        }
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
    prefs: Preferences,
    transfer: Transfer,
    update: UpdateCheck,
    error: Option<ErrorDialog>,
    session: Keeper,
    /// Files given before a connection existed to show them.
    queued_files: Vec<PathBuf>,
    /// Since when each tab has had a task running.
    busy_since: HashMap<usize, Instant>,
    /// Tabs whose long task ended while they were not looked at.
    finished: HashSet<usize>,
    /// Since when a connect or a statement of the shell has been running.
    waiting_since: Option<Instant>,
    vault: Option<Vault>,
    login: Login,
    profiles: ProfileStore,
    env_passwords: HashMap<Uuid, Zeroizing<String>>,
    history: History,
    servers: HashMap<Uuid, ServerHandle>,
    /// Name, task and connection id.
    connecting: Vec<(String, ConnectTask, Uuid)>,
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
    app_icon: crate::app_icon::AppIcon,
    show_shortcuts: bool,
    show_about: bool,
    allow_quit: bool,
    title: String,
    /// Input events to feed to the focused text field on the next frame.
    inject: Vec<egui::Event>,
    devshot: Option<crate::devshot::DevShot>,
    script: Option<crate::devscript::Script>,
    dev_connect: bool,
    dev_open: Option<String>,
}

impl SqlVantaApp {
    pub fn new(cc: &eframe::CreationContext<'_>, data_dir: PathBuf, files: Vec<PathBuf>) -> Self {
        let mut settings = Settings::load(&data_dir).unwrap_or_default();
        settings.sanitize();
        sqlvanta_core::engine::oracle::set_client_dir(&settings.oracle_client_dir);
        crate::widgets::prefs::init(&data_dir);
        theme::install_fonts(&cc.egui_ctx, &settings.fonts);
        crate::i18n::set(&settings.language);
        theme::customize(&settings);
        theme::apply(&cc.egui_ctx, settings.theme, settings.font_size);
        // Never another folder instead: what cannot be read is left alone.
        let mut profiles = ProfileStore::load(&data_dir).unwrap_or_else(|e| ProfileStore::unreadable(&data_dir, e));
        let mut unread: Vec<String> = profiles.problem().map(str::to_string).into_iter().collect();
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
        let history = History::load(&data_dir, settings.history_limit).unwrap_or_else(|e| {
            let path = data_dir.join("history.jsonl");
            unread.push(tr!(
                "Cannot read the SQL history in {path} ({e}). It is not saved until that is fixed.",
                path = path.display(),
                e = e
            ));
            History::in_memory(settings.history_limit)
        });
        unread.iter().for_each(|problem| tracing::error!("{problem}"));
        let error = (!unread.is_empty())
            .then(|| ErrorDialog { title: tr("Some of your data could not be read").into(), error: unread.join("\n\n") });
        crate::conn_ssh::ask_about_host_keys(&cc.egui_ctx);
        Self {
            data_dir,
            settings,
            prefs: Preferences::default(),
            transfer: Transfer::default(),
            update: UpdateCheck::default(),
            error,
            session: Keeper::default(),
            queued_files: files,
            busy_since: HashMap::new(),
            finished: HashSet::new(),
            waiting_since: None,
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
            app_icon: Default::default(),
            show_shortcuts: false,
            show_about: false,
            allow_quit: false,
            title: String::new(),
            inject: Vec::new(),
            devshot: crate::devshot::DevShot::from_env(),
            script: crate::devscript::Script::from_env(),
            dev_connect: crate::devshot::dev_var("SQLVANTA_DEV_CONNECT").is_some(),
            dev_open: crate::devshot::dev_var("SQLVANTA_DEV_OPEN"),
        }
    }

    fn vault_secret(&self, key: &str) -> Option<Zeroizing<String>> {
        self.vault.as_ref().and_then(|v| v.get(key).ok().flatten()).map(|s| Zeroizing::new(s.to_string()))
    }

    /// The password known for a connection, or for the saved one it is a copy
    /// of, from the environment or the vault.
    fn stored_password(&self, id: Uuid) -> Option<Zeroizing<String>> {
        let origin = self.session.origin(id);
        let env = self.env_passwords.get(&id).or_else(|| self.env_passwords.get(&origin)).cloned();
        env.or_else(|| self.vault_secret(&origin.to_string()))
    }

    fn stored_ssh_secret(&self, p: &ConnectionProfile) -> Option<Zeroizing<String>> {
        self.vault_secret(&format!("{}{}", self.session.origin(p.id), p.tunnel_suffix()))
    }

    /// The settings of `p` for one more connection, named "name (2)" and so
    /// on. It is not added to the saved connections.
    fn copy_of(&mut self, p: ConnectionProfile) -> ConnectionProfile {
        let taken: HashSet<&str> =
            self.servers.values().map(|s| s.name.as_str()).chain(self.connecting.iter().map(|c| c.0.as_str())).collect();
        let name = numbered_name(&p.name, &taken);
        let copy = ConnectionProfile { id: Uuid::new_v4(), name, ephemeral: true, ..p };
        self.session.clone_of.insert(copy.id, self.session.origin(p.id));
        copy
    }

    fn connect(
        &mut self,
        ctx: &egui::Context,
        profile: ConnectionProfile,
        password: Option<Zeroizing<String>>,
        ssh: Option<Zeroizing<String>>,
    ) {
        // Also catches a double click on Connect.
        if self.connecting.iter().any(|c| c.2 == profile.id) {
            self.toasts.info(tr!("Connecting to {name}…", name = profile.name));
            return;
        }
        let password = password.or_else(|| self.stored_password(profile.id));
        let ssh = ssh.or_else(|| self.stored_ssh_secret(&profile));
        // The same server once more: a connection of its own, in its own tab.
        let profile = if self.servers.contains_key(&profile.id) { self.copy_of(profile) } else { profile };
        let mut profile = profile;
        let origin = self.session.origin(profile.id);
        profile.load_jump_secrets(origin, |k| self.vault.as_ref().and_then(|v| v.get(k).ok().flatten()));
        if password.is_none() && !profile.save_password && profile.needs_password() {
            self.pw_prompt.profile = Some(profile);
            return;
        }
        let (id, name) = (profile.id, profile.name.clone());
        self.connecting.push((
            name,
            runtime::spawn(ctx, async move {
                let s =
                    Session::connect_with_ssh(profile.clone(), password.as_deref().map(|s| s.as_str()), ssh.as_deref().map(|s| s.as_str()))
                        .await
                        .map_err(|e| e.to_string())?;
                Ok((profile, s))
            }),
            id,
        ));
    }

    /// Give the current connection another object browser colour and keep it
    /// with its profile.
    fn set_color(&mut self, server: Uuid, color: Option<[u8; 3]>) {
        let Some(w) = self.workspace(server) else { return };
        let Some(s) = w.server.as_mut() else { return };
        s.color = color;
        let s = s.clone();
        self.servers.insert(s.id, s);
        let origin = self.session.origin(server);
        let Some(mut p) = self.profiles.profiles.iter().find(|p| p.id == origin).cloned() else { return };
        p.color = color;
        let keep = !p.ephemeral;
        self.profiles.upsert(p);
        if let Some(Err(e)) = keep.then(|| self.profiles.save()) {
            self.toasts.error(tr!("Cannot save the connection: {e}", e = e));
        }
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
            vault: self.vault.as_ref(),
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

    /// Open the assistant on a table, in a query tab of its database so that
    /// no other tab's database is changed.
    fn explain_table(&mut self, database: &str, table: String, ctx: &egui::Context, actions: &mut Vec<Action>) {
        let Some(w) = self.spaces.get_mut(self.cur) else { return };
        let of_it = |t: &dyn TabView| t.icon() == Icon::NewQuery && t.database().as_deref() == Some(database);
        match w.tabs.iter().rposition(|t| of_it(t.as_ref())) {
            Some(i) => w.active = i,
            None => w.new_query(Some(database.to_string()), String::new()),
        }
        self.tab_command(&Cmd::ExplainTable(table), ctx, actions);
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
                    let (size, paged) = (self.settings.page_size, self.settings.auto_paging);
                    if let Some(w) = self.workspace(server) {
                        let kind = if is_view { ObjectKind::View } else { ObjectKind::Table };
                        w.explorer.reveal(explorer::Node::Object(database.clone(), kind, table.clone()));
                        if new_tab {
                            let s = w.server.clone().expect("workspace of a server");
                            w.add(Box::new(TableTab::new(s, database, table, is_view, size).paged(paged)));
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
                Action::ExplainTable { server, database, table } => {
                    self.goto_server(server);
                    self.explain_table(&database, table, ctx, &mut more);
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
                Action::TableCommand { server, database, table, is_view, cmd } => {
                    self.goto_server(server);
                    if let Some(w) = self.workspace(server) {
                        let kind = if is_view { ObjectKind::View } else { ObjectKind::Table };
                        w.explorer.reveal(explorer::Node::Object(database, kind, table));
                    }
                    more.push(Action::Command { server, cmd });
                }
                Action::Command { server, cmd } => {
                    if let Some(w) = self.workspace(server) {
                        if let Some(s) = w.server.clone() {
                            w.explorer.exec(cmd, ctx, &s, &mut more);
                        }
                    }
                }
                Action::Refresh { server, database } => {
                    if let Some(w) = self.workspace(server) {
                        if let Some(b) = &mut w.nosql {
                            b.refresh();
                        }
                        w.explorer.refresh(database.as_deref());
                        w.tabs.iter_mut().for_each(|t| t.schema_changed());
                    }
                }
                Action::RunSql { server, database, statements, success, refresh } => {
                    let Some(s) = self.servers.get(&server) else { continue };
                    if s.session.profile().read_only {
                        self.toasts.error(tr("This connection is read-only."));
                        continue;
                    }
                    let session = s.session.clone();
                    let db = database.clone();
                    let name = s.name.clone();
                    self.sql_tasks.push(runtime::spawn(ctx, async move {
                        let r = async {
                            let mut c = session.conn().await.map_err(|e| e.to_string())?;
                            if let Some(d) = &db {
                                let _ = c.use_database(d).await;
                            }
                            for st in &statements {
                                let out = c.execute_script(st, &Default::default(), &Default::default(), |_, _| {}).await;
                                for o in &out {
                                    crate::tabs::log_sql(&name, db.as_deref().unwrap_or_default(), &o.sql, o.ok(), o.duration);
                                }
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
                Action::AssistantSettings => {
                    self.prefs.tab = crate::prefs::ASSISTANT_TAB;
                    self.prefs.open = true;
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
        let Workspace { server, tabs, nosql, .. } = w;
        drop((tabs, nosql));
        if let Some(s) = server {
            self.servers.remove(&s.id);
            if let Ok(session) = Arc::try_unwrap(s.session) {
                runtime::detach(async move { session.disconnect().await });
            }
            self.toasts.info(tr!("Disconnected from {name}", name = s.name));
        }
    }

    /// Whether closing `c` would end an open transaction.
    fn closing_transaction(&self, c: Closing) -> bool {
        #[allow(clippy::borrowed_box)]
        let open = |t: &Box<dyn TabView>| t.transaction().is_some_and(|x| x.1.open);
        let w = self.spaces.get(self.cur);
        match c {
            Closing::Tab(i) => w.and_then(|w| w.tabs.get(i)).is_some_and(open),
            Closing::OtherTabs(k) => w.is_some_and(|w| w.tabs.iter().enumerate().any(|(i, t)| i != k && open(t))),
            Closing::AllTabs => w.is_some_and(|w| w.tabs.iter().any(open)),
            Closing::Connection(i) => self.spaces.get(i).is_some_and(|w| w.tabs.iter().any(open)),
            Closing::AllConnections | Closing::Lock | Closing::Quit => self.spaces.iter().any(|w| w.tabs.iter().any(open)),
        }
    }

    /// Close something, asking first when edits would be lost.
    fn request_close(&mut self, c: Closing, ctx: &egui::Context) {
        let w = self.spaces.get(self.cur);
        let prompt = self.settings.prompt_unsaved;
        let tab = |i: usize| w.and_then(|w| w.tabs.get(i)).is_some_and(|t| unsaved(t.as_ref(), prompt));
        let dirty = match c {
            Closing::Tab(i) => tab(i),
            Closing::OtherTabs(k) => w.is_some_and(|w| (0..w.tabs.len()).any(|i| i != k && tab(i))),
            Closing::AllTabs => w.is_some_and(|w| w.dirty(prompt)),
            Closing::Connection(i) => self.spaces.get(i).is_some_and(|w| w.dirty(prompt)),
            Closing::AllConnections | Closing::Lock | Closing::Quit => self.spaces.iter().any(|w| w.dirty(prompt)),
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
            Closing::Lock => self.lock(),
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
                        let db = session.start_database();
                        let h = ServerHandle { id, name: profile.name.clone(), session: Arc::new(session), color: profile.color };
                        self.servers.insert(id, h.clone());
                        let mut w = Workspace::new(Some(h));
                        if !db.is_empty() {
                            w.explorer.reveal(explorer::Node::Folder(db.clone(), ObjectKind::Table));
                        }
                        if let Some(saved) = self.session.take_pending(id, &name) {
                            w.restore(saved);
                        }
                        if w.tabs.is_empty() {
                            w.new_query(None, String::new());
                        }
                        self.spaces.push(w);
                        self.cur = self.spaces.len() - 1;
                        self.toasts.success(tr!("Connected to {name} ({info})", name = name, info = info));
                    }
                    Err(error) => self.error = Some(ErrorDialog { title: tr!("Cannot connect to {name}", name = name), error }),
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
                        w.tabs.iter_mut().for_each(|t| t.schema_changed());
                    }
                }
            } else {
                i += 1;
            }
        }
    }

    fn lock(&mut self) {
        self.save_session();
        while !self.spaces.is_empty() {
            self.disconnect(0);
        }
        self.vault = None;
        self.manager.lock();
        sqlvanta_core::cloud::forget();
        // Restore again after the next unlock.
        self.session.started = false;
    }

    /// Open a second connection with the settings of the current one.
    fn clone_connection(&mut self, ctx: &egui::Context) {
        let Some(s) = self.current_server() else {
            self.manager.open = true;
            return;
        };
        let old = s.session.profile().clone();
        let pw = self.stored_password(old.id).or_else(|| self.manager.team_password(self.session.origin(old.id)));
        let ssh = self.stored_ssh_secret(&old);
        let mut p = self.copy_of(old);
        // Asks for the password when it is not known.
        p.save_password &= pw.is_some();
        self.connect(ctx, p, pw, ssh);
    }

    /// What is open now, as written to a session file.
    fn session_file(&self) -> SessionFile {
        let open: Vec<SavedConnection> = self
            .spaces
            .iter()
            .filter_map(|w| {
                let s = w.server.as_ref()?;
                let (tabs, active) = w.saved_tabs();
                Some(SavedConnection { profile: self.session.origin(s.id), name: s.name.clone(), tabs, active })
            })
            .collect();
        self.session.file(open, self.cur)
    }

    fn save_session(&mut self) {
        if self.settings.restore_session && self.session.started && self.vault.is_some() {
            let file = self.session_file();
            self.session.write(&SessionFile::path(&self.data_dir), file);
        }
    }

    fn has_secret(&self, p: &ConnectionProfile) -> bool {
        !p.needs_password()
            || self.env_passwords.contains_key(&p.id)
            || p.save_password
            || self.vault.as_ref().is_some_and(|v| v.get(&p.id.to_string()).ok().flatten().is_some())
    }

    /// Reopen the connections of a session. Those without a saved password
    /// wait, with their tabs, until connected by hand.
    fn restore_session(&mut self, path: &std::path::Path, ctx: &egui::Context) -> bool {
        let file = match SessionFile::load(path) {
            Ok(f) => f,
            Err(e) => {
                self.toasts.error(tr!("Cannot read the session {path}: {e}", path = path.display(), e = e));
                return false;
            }
        };
        let mut started = false;
        let mut used = HashSet::new();
        for saved in file.connections {
            let Some(p) = session::profile_for(&saved, &self.profiles.profiles).cloned() else {
                self.session.pending.push(saved);
                continue;
            };
            let can = self.has_secret(&p);
            let p = if used.insert(p.id) && !self.servers.contains_key(&p.id) {
                p
            } else {
                // A second connection of the same profile.
                let copy = ConnectionProfile { id: Uuid::new_v4(), name: saved.name.clone(), ephemeral: true, ..p.clone() };
                self.session.clone_of.insert(copy.id, p.id);
                if let Some(pw) = self.env_passwords.get(&p.id) {
                    self.env_passwords.insert(copy.id, pw.clone());
                }
                copy
            };
            self.session.pending.push(saved);
            if can {
                let origin = self.session.origin(p.id);
                let secret = |k: String| self.vault.as_ref().and_then(|v| v.get(&k).ok().flatten()).map(|s| Zeroizing::new(s.to_string()));
                let password = secret(origin.to_string()).or_else(|| self.env_passwords.get(&p.id).cloned());
                let ssh = secret(format!("{origin}{}", p.tunnel_suffix()));
                started = true;
                self.connect(ctx, p, password, ssh);
            }
        }
        started
    }

    /// Once after unlocking: restore the last session and, if asked for, look
    /// for a newer release.
    fn start_up(&mut self, ctx: &egui::Context) {
        if self.session.started {
            return;
        }
        // The screenshot tool connects by itself.
        let tool = self.devshot.is_some() && crate::devshot::dev_var("SQLVANTA_DEV_RESTORE").is_none();
        self.session.pending.clear();
        if self.settings.restore_session && !tool && self.restore_session(&SessionFile::path(&self.data_dir), ctx) {
            self.manager.open = false;
        }
        self.session.started = true;
        self.update.automatic = !tool || crate::devshot::dev_var("SQLVANTA_DEV_VERSION").is_some();
    }

    /// Watch the tasks: signal long ones that ended, and keep idle
    /// connections alive.
    fn watch_tasks(&mut self, ctx: &egui::Context) {
        let looking = ctx.input(|i| i.viewport().focused != Some(false));
        let notify = self.settings.notify_finished;
        let mut ended = false;
        let mut open = HashSet::new();
        for (wi, w) in self.spaces.iter_mut().enumerate() {
            let pinging = w.server.as_ref().is_some_and(|s| s.session.profile().keepalive_secs > 0);
            if pinging {
                ctx.request_repaint_after(Duration::from_secs(1));
            }
            for (i, t) in w.tabs.iter_mut().enumerate() {
                if pinging {
                    t.keep_alive(ctx);
                }
                let id = tab_id(t.as_ref());
                open.insert(id);
                if t.busy() {
                    self.busy_since.entry(id).or_insert_with(Instant::now);
                    self.finished.remove(&id);
                } else if self.busy_since.remove(&id).is_some_and(|since| since.elapsed() >= LONG_TASK) && notify {
                    self.finished.insert(id);
                    ended = true;
                }
                if looking && wi == self.cur && i == w.active {
                    self.finished.remove(&id);
                }
            }
        }
        self.busy_since.retain(|id, _| open.contains(id));
        self.finished.retain(|id| open.contains(id));
        if !self.connecting.is_empty() || !self.sql_tasks.is_empty() {
            self.waiting_since.get_or_insert_with(Instant::now);
        } else if self.waiting_since.take().is_some_and(|since| since.elapsed() >= LONG_TASK) && notify {
            ended = true;
        }
        if ended && !looking {
            ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(egui::UserAttentionType::Informational));
        }
    }

    /// Open a saved session file, schema design or SQL file.
    fn open_path(&mut self, path: PathBuf, ctx: &egui::Context) {
        let name = path.file_name().map(|n| n.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
        if name.ends_with(".sqlvanta-session.json") {
            self.restore_session(&path, ctx);
        } else if name.ends_with(".json") && self.nosql_kind().is_none() {
            let Some(w) = self.spaces.get_mut(self.cur) else {
                self.queued_files.push(path);
                return;
            };
            let Some(s) = w.server.clone() else { return };
            let db = w.explorer.selected.database().map(str::to_string);
            let db = db.unwrap_or_else(|| s.session.start_database());
            w.add(Box::new(crate::tabs::er::ErTab::new(s, db).with_layout(path)));
        } else {
            self.open_files(vec![path]);
        }
    }

    fn open_files(&mut self, paths: Vec<PathBuf>) {
        if self.current_server().is_none() {
            self.toasts.info(tr("The file opens once you are connected to a server."));
            self.queued_files.extend(paths);
            return;
        }
        if self.nosql_kind().is_some() {
            return self.open_scripts(paths);
        }
        for p in paths {
            let Some(bytes) = crate::tabs::query::read_sql_file(&p, &mut self.toasts) else { continue };
            let Some(s) = self.current_server() else { return };
            Recent::add(&self.data_dir, false, &p);
            let w = &mut self.spaces[self.cur];
            w.counter += 1;
            let db = w.explorer.selected.database().map(str::to_string);
            let n = w.counter;
            w.add(Box::new(QueryTab::new(s, db, String::new(), n).with_file(p, &bytes)));
        }
    }

    fn perform(&mut self, d: Do, ctx: &egui::Context, actions: &mut Vec<Action>) {
        if self.perform_nosql(&d, ctx, actions) {
            return;
        }
        match d {
            Do::Nosql(_) => {}
            Do::Tab(c) => match c {
                Cmd::OpenHere | Cmd::Insert(_) | Cmd::ShowInfo | Cmd::ShowHistory | Cmd::FocusEditor | Cmd::Template => {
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
                let dialog = rfd::FileDialog::new().add_filter("SQL", &["sql", "txt"]);
                if let Some(p) = crate::devshot::open_files_dialog(dialog) {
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
            Do::Settings => self.prefs.open = true,
            Do::AiApps => self.prefs.show_ai_apps(),
            Do::Lock => self.request_close(Closing::Lock, ctx),
            Do::Help => {
                let tab = self.spaces.get(self.cur).and_then(|w| w.tabs.get(w.active)).map(|t| t.icon());
                ctx.open_url(egui::OpenUrl::new_tab(help::docs_url(self.manager.open, tab)));
            }
            Do::CheckUpdates => self.update.start(ctx, true),
            Do::OpenLog => {
                if let Err(e) = help::open_folder(&self.data_dir) {
                    self.toasts.error(e);
                }
            }
            Do::ExportConnections => self.transfer = Transfer::export(&self.profiles),
            Do::ImportConnections => self.transfer = Transfer::import(&mut self.toasts),
            Do::OpenRecent(p) => self.open_path(p, ctx),
            Do::OpenSession => {
                if let Some(p) = rfd::FileDialog::new().add_filter(tr("Session"), &["json"]).pick_file() {
                    self.restore_session(&p, ctx);
                }
            }
            Do::SaveSession => {
                let dialog = rfd::FileDialog::new().add_filter(tr("Session"), &["json"]).set_file_name("work.sqlvanta-session.json");
                if let Some(p) = dialog.save_file() {
                    match self.session_file().without_talk().save(&p) {
                        Ok(()) => self.toasts.success(tr!("Session saved to {path}", path = p.display())),
                        Err(e) => self.toasts.error(tr!("Cannot save the session: {e}", e = e)),
                    }
                }
            }
            Do::Quit => self.request_close(Closing::Quit, ctx),
            Do::Schedules => self.add_tab(Box::new(crate::tabs::schedules::SchedulesTab::new())),
            Do::Report => {
                let server = self.current_server().map(|s| s.name.clone()).unwrap_or_default();
                let db = self.spaces.get(self.cur).and_then(|w| w.explorer.selected.database().map(str::to_string));
                self.add_tab(Box::new(crate::tabs::schedules::SchedulesTab::report(server, db.unwrap_or_default())));
            }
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
            d @ (Do::Undo | Do::Redo | Do::SelectAll) => {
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
        if self.nosql_kind().is_some() {
            return self.nosql_menu_bar(ui, out);
        }
        let keys = shortcuts(self.settings.execute_f5);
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
        let (mut favorite, mut transaction) = (None, None);
        let txn = self.spaces.get(self.cur).and_then(|w| w.tabs.get(w.active)).and_then(|t| t.transaction());
        let mut obj = |ui: &mut egui::Ui, c: ObjCmd| {
            if let (Some(ex), Some(s)) = (ex, &server) {
                explorer::item(ui, ex, s, &mut picked, c);
            } else {
                let (l, i, k) = explorer::describe(c);
                menu_item(ui, false, i, &l, k);
            }
        };
        egui::MenuBar::new().ui(ui, |ui| {
            ui.menu_button(tr("File"), |ui| {
                add(ui, true, Some(Icon::Plug), tr("New connection…"), Do::Connect);
                add(ui, on, None, tr("New connection using current settings"), Do::CloneConnection);
                ui.separator();
                add(ui, on, Some(Icon::NewQuery), tr("New query editor"), Do::NewQuery);
                obj(ui, ObjCmd::QueryBuilder);
                obj(ui, ObjCmd::ErDiagram);
                obj(ui, ObjCmd::DataSearch);
                ui.separator();
                add(ui, on, Some(Icon::Folder), tr("Open in new tab…"), Do::OpenFile);
                add(ui, is_query, None, tr("Open in current tab…"), Do::Tab(Cmd::OpenHere));
                add(ui, on, Some(Icon::Save), tr("Save"), Do::Tab(Cmd::Save));
                add(ui, is_query, None, tr("Save as…"), Do::Tab(Cmd::SaveAs));
                ui.menu_button(crate::icons::indented(tr("Recent SQL files")), |ui| {
                    for p in recent_menu(ui, Recent::load(&self.data_dir).sql) {
                        add(ui, true, None, &p.display().to_string(), Do::OpenRecent(p.clone()));
                    }
                });
                ui.menu_button(crate::icons::indented(tr("Recent schema design files")), |ui| {
                    for p in recent_menu(ui, Recent::load(&self.data_dir).designs) {
                        add(ui, on, None, &p.display().to_string(), Do::OpenRecent(p.clone()));
                    }
                });
                add(ui, true, None, tr("Open session…"), Do::OpenSession);
                add(ui, on, None, tr("Save session as…"), Do::SaveSession);
                ui.separator();
                add(ui, is_query, None, tr("Rename tab…"), Do::RenameTab);
                add(ui, on, None, tr("Close tab"), Do::CloseTab);
                add(ui, on, None, tr("Close all tabs"), Do::CloseAllTabs);
                ui.separator();
                add(ui, on, None, tr("Disconnect"), Do::Disconnect);
                add(ui, on, None, tr("Disconnect all"), Do::DisconnectAll);
                add(ui, true, None, tr("Lock (disconnect and ask for the master password)"), Do::Lock);
                ui.separator();
                add(ui, true, None, tr("Exit"), Do::Quit);
            });
            ui.menu_button(tr("Edit"), |ui| {
                let t = Do::Tab;
                add(ui, is_query, Some(Icon::Run), tr("Execute query"), t(Cmd::RunCurrent));
                add(ui, is_query, None, tr("Execute selected query"), t(Cmd::RunSelected));
                add(ui, is_query, Some(Icon::RunAll), tr("Execute all queries"), t(Cmd::RunAll));
                add(ui, is_query, Some(Icon::RunEdit), tr("Execute and edit result"), t(Cmd::RunEdit));
                add(ui, is_query, Some(Icon::Stop), tr("Stop"), t(Cmd::Stop));
                add(ui, is_query, Some(Icon::Chart), tr("Explain query"), t(Cmd::Explain));
                ui.separator();
                for (l, d) in [
                    (tr("Undo"), Do::Undo),
                    (tr("Redo"), Do::Redo),
                    (tr("Cut"), Do::Cut),
                    (tr("Copy"), Do::Copy),
                    (tr("Paste"), Do::PasteText),
                ] {
                    add(ui, is_query, None, l, d);
                }
                add(ui, is_query, None, tr("Select all"), Do::SelectAll);
                add(ui, is_query, None, tr("Copy as one line"), t(Cmd::CopyOneLine));
                ui.separator();
                add(ui, is_query, Some(Icon::Search), tr("Find…"), t(Cmd::Find));
                add(ui, is_query, None, tr("Find next"), t(Cmd::FindNext));
                add(ui, is_query, None, tr("Find previous"), t(Cmd::FindPrevious));
                add(ui, is_query, None, tr("Replace…"), t(Cmd::Replace));
                add(ui, is_query, None, tr("Go to line…"), t(Cmd::Goto));
                ui.menu_button(crate::icons::indented(tr("Bookmarks")), |ui| {
                    add(ui, is_query, None, tr("Set or remove bookmark"), t(Cmd::ToggleBookmark));
                    add(ui, is_query, None, tr("Next bookmark"), t(Cmd::NextBookmark));
                    add(ui, is_query, None, tr("Previous bookmark"), t(Cmd::PreviousBookmark));
                    add(ui, is_query, None, tr("Remove all bookmarks"), t(Cmd::ClearBookmarks));
                });
                ui.separator();
                ui.menu_button(crate::icons::indented(tr("SQL formatter")), |ui| {
                    add(ui, is_query, Some(Icon::Format), tr("Format current query"), t(Cmd::FormatCurrent));
                    add(ui, is_query, None, tr("Format selected query"), t(Cmd::FormatSelected));
                    add(ui, is_query, None, tr("Format all queries"), t(Cmd::FormatAll));
                });
                ui.menu_button(crate::icons::indented(tr("Advanced")), |ui| {
                    add(ui, is_query, None, tr("Make selection upper case"), t(Cmd::Upper));
                    add(ui, is_query, None, tr("Make selection lower case"), t(Cmd::Lower));
                    add(ui, is_query, None, tr("Comment lines"), t(Cmd::Comment));
                    add(ui, is_query, None, tr("Remove comment"), t(Cmd::Uncomment));
                    ui.separator();
                    add(ui, is_query, None, tr("Insert from file…"), t(Cmd::InsertFile));
                    add(ui, is_query, None, tr("Insert template…"), t(Cmd::Template));
                    add(ui, is_query, None, tr("Reload autocomplete names"), t(Cmd::ReloadCompletion));
                });
                ui.separator();
                add(ui, on, Some(Icon::Export), tr("Export result / table data…"), t(Cmd::ExportResult));
                add(ui, on, None, tr("Refresh result / table data"), t(Cmd::RefreshData));
                add(ui, on, None, tr("Switch grid / form / text / chart view"), t(Cmd::NextView));
                add(ui, on, Some(Icon::Chart), tr("Chart of the result"), t(Cmd::ShowChart));
                ui.separator();
                add(ui, on, None, tr("Refresh object browser"), Do::Obj(ObjCmd::Refresh));
                add(ui, on, None, tr("Collapse all in object browser"), Do::CollapseAll);
            });
            ui.menu_button(tr("Favorites"), |ui| {
                add(ui, is_query, None, tr("Add to favorites…"), Do::Tab(Cmd::AddFavorite));
                add(ui, true, Some(Icon::Text), tr("Organize favorites and templates…"), Do::Snippets);
                ui.separator();
                let engine = server.as_ref().map(|s| s.session.kind());
                if let Some(sql) = crate::tabs::snippets::favorites_menu(ui, &self.data_dir, engine) {
                    favorite = Some(sql);
                }
            });
            ui.menu_button(tr("Database"), |ui| {
                for c in [ObjCmd::CreateDatabase, ObjCmd::AlterDatabase] {
                    obj(ui, c);
                }
                ui.menu_button(crate::icons::indented(tr("Create")), |ui| {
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
                ui.menu_button(crate::icons::indented(tr("More database operations")), |ui| {
                    for c in [ObjCmd::DropDatabase, ObjCmd::TruncateDatabase, ObjCmd::EmptyDatabase, ObjCmd::RenameDatabase] {
                        obj(ui, c);
                    }
                });
                ui.separator();
                for c in [ObjCmd::CopyDatabase, ObjCmd::Backup, ObjCmd::ExportData, ObjCmd::ScheduledBackup, ObjCmd::Restore] {
                    obj(ui, c);
                }
                ui.separator();
                for c in [ObjCmd::SchemaDoc, ObjCmd::ErDiagram, ObjCmd::ChangeColour] {
                    obj(ui, c);
                }
            });
            ui.menu_button(tr("Table"), |ui| {
                ui.menu_button(crate::icons::indented(tr("Paste SQL statement")), |ui| {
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
                ui.menu_button(crate::icons::indented(tr("More table operations")), |ui| {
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
                ui.menu_button(crate::icons::indented(tr("Table diagnostics")), |ui| {
                    for c in crate::maintenance::commands(server.as_ref()) {
                        obj(ui, c);
                    }
                });
                ui.separator();
                for c in [ObjCmd::CopyTable, ObjCmd::BackupTable, ObjCmd::ExportData, ObjCmd::Import, ObjCmd::DataGen] {
                    obj(ui, c);
                }
                ui.separator();
                obj(ui, ObjCmd::Create(ObjectKind::Trigger));
            });
            ui.menu_button(tr("Others"), |ui| {
                // Follows the selection: its own entries, then the rest.
                let selected = ex.map(|e| e.selected.clone());
                let kinds = [ObjectKind::View, ObjectKind::Procedure, ObjectKind::Function, ObjectKind::Trigger, ObjectKind::Event];
                for k in kinds {
                    let mine = matches!(&selected, Some(explorer::Node::Object(_, o, _) | explorer::Node::Folder(_, o)) if *o == k)
                        || k == ObjectKind::Trigger && matches!(selected, Some(explorer::Node::TableTrigger(..)));
                    let word = match k {
                        ObjectKind::Procedure => tr("Stored procedure"),
                        ObjectKind::View => tr("View"),
                        ObjectKind::Function => tr("Function"),
                        ObjectKind::Trigger => tr("Trigger"),
                        _ => tr("Event"),
                    };
                    ui.menu_button(crate::icons::indented(word), |ui| {
                        obj(ui, ObjCmd::Create(k));
                        if mine {
                            for c in [ObjCmd::Alter, ObjCmd::Rename, ObjCmd::Drop, ObjCmd::ShowCreate, ObjCmd::CopyName] {
                                obj(ui, c);
                            }
                        }
                    });
                }
                let part = match selected {
                    Some(explorer::Node::Column(..)) => Some(tr("Column")),
                    Some(explorer::Node::Index(..)) => Some(tr("Index")),
                    Some(explorer::Node::ForeignKey(..)) => Some(tr("Foreign key")),
                    _ => None,
                };
                if let Some(word) = part {
                    ui.menu_button(crate::icons::indented(word), |ui| {
                        for c in [ObjCmd::Add, ObjCmd::Alter, ObjCmd::Drop, ObjCmd::CopyName] {
                            obj(ui, c);
                        }
                    });
                }
            });
            ui.menu_button(tr("Tools"), |ui| {
                obj(ui, ObjCmd::Users);
                obj(ui, ObjCmd::Flush);
                obj(ui, ObjCmd::Diagnostics(Diagnostic::Analyze));
                obj(ui, ObjCmd::Restore);
                ui.menu_button(crate::icons::indented(tr("Users")), |ui| {
                    for c in [ObjCmd::AddUser, ObjCmd::EditUser, ObjCmd::Privileges] {
                        obj(ui, c);
                    }
                });
                obj(ui, ObjCmd::DataSearch);
                ui.separator();
                add(ui, on, Some(Icon::Info), tr("Info"), Do::Tab(Cmd::ShowInfo));
                add(ui, on, Some(Icon::Clock), tr("History"), Do::Tab(Cmd::ShowHistory));
                ui.separator();
                obj(ui, ObjCmd::Processes);
                obj(ui, ObjCmd::Dashboard);
                ui.separator();
                ui.menu_button(crate::icons::indented(tr("Theme")), |ui| {
                    for (t, l) in [(Theme::Light, tr("Light")), (Theme::Dark, tr("Dark")), (Theme::System, tr("Same as the system"))] {
                        if ui.radio(self.settings.theme == t, l).clicked() {
                            picked_theme(ui, t);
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
            ui.menu_button(tr("Powertools"), |ui| {
                obj(ui, ObjCmd::Compare);
                obj(ui, ObjCmd::DataSync);
                obj(ui, ObjCmd::VisualCompare);
                add(ui, true, Some(Icon::Clock), tr("Scheduled jobs and backups…"), Do::Schedules);
                add(ui, true, None, tr("SQL scheduler and reporting…"), Do::Report);
                obj(ui, ObjCmd::Import);
                obj(ui, ObjCmd::ImportExternal);
                ui.separator();
                obj(ui, ObjCmd::QueryBuilder);
                obj(ui, ObjCmd::ErDiagram);
                obj(ui, ObjCmd::DataSearch);
                obj(ui, ObjCmd::DataGen);
            });
            ui.menu_button(tr("Transaction"), |ui| {
                if let Some(c) = transaction_menu(ui, txn.as_ref()) {
                    transaction = Some(c);
                }
            });
            ui.menu_button(tr("Window"), |ui| {
                add(ui, true, None, if self.panes.browser { tr("Hide object browser") } else { tr("Show object browser") }, Do::Pane(1));
                add(ui, true, None, if self.panes.results { tr("Hide results") } else { tr("Show results") }, Do::Pane(2));
                add(ui, true, None, if self.panes.editor { tr("Hide SQL editor") } else { tr("Show SQL editor") }, Do::Pane(3));
                add(ui, is_query, Some(Icon::Message), tr("AI assistant"), Do::Tab(Cmd::ToggleAssistant));
                ui.separator();
                add(ui, on, None, tr("Next tab"), Do::NextTab(1));
                add(ui, on, None, tr("Previous tab"), Do::NextTab(-1));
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
        if let Some(c) = picked {
            out.push(Do::Obj(c));
        }
        out.extend(favorite.map(|sql| Do::Tab(Cmd::Insert(sql))));
        out.extend(transaction.map(Do::Tab));
        if let Some(t) = ui.data_mut(|d| d.remove_temp::<Theme>(egui::Id::unique("picked-theme"))) {
            out.push(Do::Theme(t));
        }
    }

    fn toolbar(&mut self, ui: &mut egui::Ui, out: &mut Vec<Do>) {
        if self.nosql_kind().is_some() {
            return self.nosql_toolbar(ui, out);
        }
        let s = self.current_server();
        let on = s.is_some();
        let w = self.spaces.get(self.cur);
        let query = w.and_then(|w| w.tabs.get(w.active)).filter(|t| t.icon() == Icon::NewQuery);
        let q = query.is_some();
        let running = query.is_some_and(|t| t.running());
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
        let (run, refresh) = if self.settings.execute_f5 { ("F5", "F9") } else { ("F9", "F5") };
        let t = Do::Tab;
        b(ui, Icon::Plug, true, tr("New connection (Ctrl+M)"), Do::Connect);
        b(ui, Icon::NewQuery, on, tr("New query editor (Ctrl+T)"), Do::NewQuery);
        ui.separator();
        b(ui, Icon::Run, q && !running, &tr!("Execute query ({run})", run = run), t(Cmd::RunCurrent));
        b(ui, Icon::RunAll, q && !running, &tr!("Execute all queries (Shift+{run})", run = run), t(Cmd::RunAll));
        b(ui, Icon::RunEdit, q && !running, tr("Execute query and edit the result (F8)"), t(Cmd::RunEdit));
        b(ui, Icon::Stop, running, tr("Stop the running query (Esc)"), t(Cmd::Stop));
        ui.separator();
        let txn = query.and_then(|t| t.transaction());
        let open = txn.as_ref().is_some_and(|x| x.1.open);
        let pending = open || txn.as_ref().is_some_and(|x| !x.1.autocommit);
        let start = Do::Tab(Cmd::Txn(TxnCommand::Start(StartMode::Plain)));
        b(ui, Icon::TxnStart, q && !open && !running, tr("Start transaction"), start);
        b(ui, Icon::Commit, pending && !running, tr("Commit"), Do::Tab(Cmd::Txn(TxnCommand::Commit(End::Plain))));
        b(ui, Icon::Rollback, pending && !running, tr("Rollback"), Do::Tab(Cmd::Txn(TxnCommand::Rollback(End::Plain))));
        ui.separator();
        b(ui, Icon::Refresh, on, &tr!("Refresh object browser ({refresh})", refresh = refresh), Do::Obj(ObjCmd::Refresh));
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
        b(ui, Icon::Format, q, tr("Format current query (F12)"), t(Cmd::FormatCurrent));
        b(ui, Icon::Message, q, tr("AI assistant (Ctrl+Shift+A)"), t(Cmd::ToggleAssistant));
        b(ui, Icon::Builder, ok(ObjCmd::QueryBuilder), tr("Query builder (Ctrl+K)"), Do::Obj(ObjCmd::QueryBuilder));
        b(ui, Icon::Diagram, ok(ObjCmd::ErDiagram), tr("Schema designer (Ctrl+Alt+D)"), Do::Obj(ObjCmd::ErDiagram));
        b(ui, Icon::DbSync, ok(ObjCmd::Compare), tr("Schema synchronization (Ctrl+Q)"), Do::Obj(ObjCmd::Compare));
        b(ui, Icon::Clock, true, tr("Scheduled jobs"), Do::Schedules);
        b(ui, Icon::Chart, ok(ObjCmd::Dashboard), tr("Server dashboard"), Do::Obj(ObjCmd::Dashboard));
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
                    label: marked(&self.finished, &w.tabs, s.name.clone()),
                    tip: connection_tip(s),
                    closable: true,
                    color: s.color.map(theme::rgb),
                },
                None => StripTab { icon: Some(Icon::Text), label: tr("Tools").into(), tip: String::new(), closable: true, color: None },
            })
            .collect();
        let fill = ui.visuals().widgets.noninteractive.bg_stroke.color.gamma_multiply(if ui.visuals().dark_mode { 0.6 } else { 0.8 });
        let mut menu = None;
        let ev = strip(ui, egui::Id::unique("conn-strip"), &list, self.cur, true, fill, &mut |ui, i| {
            for (l, d) in [
                (tr("Disconnect"), Do::Disconnect),
                (tr("Disconnect all"), Do::DisconnectAll),
                (tr("New connection using current settings"), Do::CloneConnection),
                (tr("Refresh object browser"), Do::Obj(ObjCmd::Refresh)),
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
        let list: Vec<StripTab> = w
            .tabs
            .iter()
            .map(|t| {
                let label = marked(&self.finished, std::slice::from_ref(t), t.title());
                StripTab { icon: Some(t.icon()), label, tip: t.tip(), closable: true, color: None }
            })
            .collect();
        let id = egui::Id::unique(("tab-strip", w.id()));
        let fill = theme::strip(ui.visuals().dark_mode);
        let mut close = None;
        let mut rename = None;
        let plus: Vec<(ObjCmd, &str, Icon)> = match &w.server {
            Some(s) if s.session.kind().is_sql() => [
                (ObjCmd::QueryBuilder, tr("Query builder"), Icon::Builder),
                (ObjCmd::ErDiagram, tr("Schema designer"), Icon::Diagram),
                (ObjCmd::DataSearch, tr("Data search"), Icon::Search),
            ]
            .into_iter()
            .filter(|c| w.explorer.enabled(c.0, s))
            .map(|c| (c.0, c.1, c.2))
            .collect(),
            _ => Vec::new(),
        };
        let mut add = None;
        let mut plus_menu = |ui: &mut egui::Ui| {
            if menu_item(ui, true, Some(Icon::NewQuery), tr("New query editor"), "Ctrl+T") {
                add = Some(Do::NewQuery);
            }
            for (c, label, icon) in &plus {
                if menu_item(ui, true, Some(*icon), label, "") {
                    add = Some(Do::Obj(*c));
                }
            }
        };
        let mut context = |ui: &mut egui::Ui, i: usize| {
            if menu_item(ui, list[i].icon == Some(Icon::NewQuery), None, tr("Rename tab…"), "Alt+F2") {
                rename = Some(i);
            }
            ui.separator();
            for (l, k, c) in [
                (tr("Close tab"), "Alt+L", Closing::Tab(i)),
                (tr("Close other tabs"), "", Closing::OtherTabs(i)),
                (tr("Close all tabs"), "", Closing::AllTabs),
            ] {
                if menu_item(ui, true, None, l, k) {
                    close = Some(c);
                }
            }
            ui.separator();
            if menu_item(ui, true, Some(Icon::Copy), tr("Copy name / file path"), "") {
                ui.ctx().copy_text(list[i].tip.clone());
            }
        };
        let ev = strip_with(ui, id, &list, w.active, w.server.is_some(), fill, &mut context, Some(&mut plus_menu));
        out.extend(add);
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
        let secs = |d: std::time::Duration| tr!("{as_secs_f64} sec", as_secs_f64 = format!("{:.3}", d.as_secs_f64()));
        egui::Sides::new().shrink_left().truncate().show(
            ui,
            |ui| {
                if !self.connecting.is_empty() {
                    ui.spinner();
                    ui.label(tr!(
                        "Connecting to {name}…",
                        name = self.connecting.iter().map(|c| c.0.as_str()).collect::<Vec<_>>().join(", ")
                    ));
                } else if let Some(s) = w.and_then(|w| w.server.as_ref()) {
                    let info = s.session.info();
                    if s.session.profile().read_only {
                        ui.label(RichText::new(tr("READ-ONLY")).strong().color(theme::warning()));
                        ui.separator();
                    }
                    if let Some((_, t)) = w.and_then(|w| w.tabs.get(w.active)).and_then(|t| t.transaction()) {
                        let mut state = Vec::new();
                        if t.open {
                            state.push(tr("TRANSACTION OPEN"));
                        }
                        if !t.autocommit {
                            state.push(tr("AUTOCOMMIT OFF"));
                        }
                        if !state.is_empty() {
                            let isolation = t.isolation.map_or(tr("Server default"), |i| i.label());
                            let points = if t.savepoints.is_empty() { tr("none").to_string() } else { t.savepoints.join(", ") };
                            ui.label(RichText::new(state.join(" · ")).strong().color(theme::warning())).on_hover_text(tr!(
                                "Isolation level: {isolation}\nSavepoints: {points}",
                                isolation = isolation,
                                points = points
                            ));
                            ui.separator();
                        }
                    }
                    let text = if st.message.is_empty() { format!("{} — {}", s.name, info.label()) } else { st.message.clone() };
                    let net = s.session.profile().engine.is_networked();
                    let enc = match (net, info.tls, s.session.profile().tunnelled()) {
                        (false, ..) => tr("Local file"),
                        (_, _, true) if s.session.profile().http_tunnel.enabled => tr("Connected through an HTTP tunnel"),
                        (_, _, true) => tr("Connected through an SSH tunnel"),
                        (_, true, _) => tr("Encrypted connection (TLS)"),
                        _ => tr("The connection is not encrypted"),
                    };
                    // In words, not by colour alone, and before the name so that
                    // a narrow window does not cut it off.
                    if s.session.profile().exposed(info.tls) {
                        ui.label(RichText::new(tr("⚠ Not encrypted")).strong().color(theme::warning()))
                            .on_hover_text(tr("Queries and data cross the network unprotected. See Encryption on the SSL page."));
                    }
                    ui.add(egui::Label::new(text).truncate()).on_hover_text(format!("{}\n{enc}", s.session.profile().display_target()));
                } else {
                    ui.label(RichText::new(tr("Not connected")).color(theme::muted(ui)));
                }
            },
            |ui| {
                // In a narrow window empty fields give their room to the server name.
                let narrow = ui.ctx().content_rect().width() < 1100.0;
                let mut seg = |t: String, w: f32| {
                    if narrow && t.is_empty() {
                        return;
                    }
                    // Wider where a translation needs it.
                    let font = egui::TextStyle::Body.resolve(ui.style());
                    let text = ui.painter().layout_no_wrap(t.clone(), font, egui::Color32::WHITE);
                    ui.add_sized([w.max(text.size().x.ceil()), 16.0], egui::Label::new(t).truncate());
                    ui.separator();
                };
                seg(tr!("Connections: {count}", count = self.servers.len()), 105.0);
                seg(st.line_col.map(|(l, c)| tr!("Ln {l}, Col {c}", l = l, c = c)).unwrap_or_default(), 100.0);
                seg(st.rows.map(|n| trn!("{n} row(s)", "{n} row(s)", n, n = n)).unwrap_or_default(), 90.0);
                seg(st.total.map(|d| tr!("Total: {secs}", secs = secs(d))).unwrap_or_default(), 120.0);
                seg(st.exec.map(|d| tr!("Exec: {secs}", secs = secs(d))).unwrap_or_default(), 120.0);
            },
        );
    }

    fn start_page(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, out: &mut Vec<Do>) {
        ui.vertical_centered(|ui| {
            ui.add_space((ui.available_height() * 0.14).max(12.0));
            if let Some(logo) = crate::assets::logo_texture(ui.ctx(), ui.visuals().dark_mode) {
                ui.add(egui::Image::new(&logo).fit_to_exact_size(egui::vec2(84.0, 84.0)));
            }
            ui.label(RichText::new("SQLvanta").size(28.0).strong().color(theme::ACCENT));
            ui.add_space(8.0);
            if ui.add(egui::Button::new(tr("New connection…")).min_size(egui::vec2(260.0, 30.0))).clicked() {
                out.push(Do::Connect);
            }
            ui.add_space(12.0);
            let profiles = self.profiles.profiles.clone();
            if !profiles.is_empty() {
                ui.label(RichText::new(tr("Saved connections")).color(theme::muted(ui)));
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

    fn preferences_ui(&mut self, ctx: &egui::Context) {
        let fonts = self.settings.fonts.clone();
        if !self.prefs.ui(ctx, &mut self.settings, &self.data_dir, self.vault.as_mut()) {
            return;
        }
        if self.settings.fonts != fonts {
            theme::install_fonts(ctx, &self.settings.fonts);
        }
        sqlvanta_core::engine::oracle::set_client_dir(&self.settings.oracle_client_dir);
        theme::customize(&self.settings);
        self.applied_theme = None;
        if let Err(e) = self.settings.save(&self.data_dir) {
            self.toasts.error(tr!("Cannot save settings: {e}", e = e));
        }
    }

    fn dialogs(&mut self, ctx: &egui::Context, actions: &mut Vec<Action>) {
        if let Some(c) = &self.confirm {
            let label = if c.danger { RichText::new(&c.confirm_label).color(theme::danger()) } else { RichText::new(&c.confirm_label) };
            let title = if c.danger { RichText::new(format!("⚠ {}", c.title)).color(theme::danger()) } else { RichText::new(&c.title) };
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
                    tr!("“{trim_end_matches}” has unsaved changes.", trim_end_matches = t.trim_end_matches(" •"))
                }
                Closing::Quit | Closing::Lock | Closing::AllConnections => tr("Some tabs have unsaved changes or queries.").into(),
                _ => tr("Some of these tabs have unsaved changes or queries.").into(),
            };
            let what =
                if self.closing_transaction(c) { tr!("{what} A transaction is open and will be rolled back.", what = what) } else { what };
            let discard = RichText::new(tr("Discard and close")).color(theme::danger());
            match ask(ctx, "close", RichText::new(tr("Unsaved changes")), &tr!("{what} Close anyway?", what = what), discard) {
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
                ui.heading(tr("Rename tab"));
                let r = ui.text_edit_singleline(&mut name);
                if !r.has_focus() && !r.lost_focus() {
                    r.request_focus();
                }
                ui.horizontal(|ui| {
                    if ui.button("OK").clicked() || ui.input(|i| i.key_pressed(Key::Enter)) {
                        done = Some(true);
                    }
                    if ui.button(tr("Cancel")).clicked() || ui.input(|i| i.key_pressed(Key::Escape)) {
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
        self.transfer.ui(ctx, &mut self.profiles, self.vault.as_mut(), &mut self.toasts);
        if self.update.show(ctx, &mut self.settings, &mut self.toasts) {
            if let Err(e) = self.settings.save(&self.data_dir) {
                self.toasts.error(tr!("Cannot save settings: {e}", e = e));
            }
        }
        if let Some(e) = self.error.take() {
            let mut open_log = false;
            if e.show(ctx, &self.data_dir, &mut open_log) {
                self.error = Some(e);
            }
            if open_log {
                if let Err(e) = help::open_folder(&self.data_dir) {
                    self.toasts.error(e);
                }
            }
        }
        if self.show_shortcuts {
            let mut open = true;
            egui::Window::new(tr("Keyboard shortcuts"))
                .id(egui::Id::unique("shortcuts"))
                .open(&mut open)
                .collapsible(false)
                .default_size([520.0, 520.0])
                .default_pos(ctx.content_rect().center() - egui::vec2(260.0, 280.0))
                .show(ctx, |ui| {
                    egui::ScrollArea::vertical().show(ui, |ui| {
                        egui::Grid::new("keys").striped(true).num_columns(2).spacing([24.0, 4.0]).show(ui, |ui| {
                            let mut rows: Vec<(String, String)> = Vec::new();
                            for (m, k, d, text) in shortcuts(theme::execute_f5()) {
                                if !text.is_empty() && self.allows(&d) {
                                    match rows.iter_mut().find(|r| r.1 == text) {
                                        Some(r) => r.0 = format!("{}, {}", r.0, key_text(m, k)),
                                        // MongoDB's editor takes mongosh-like statements.
                                        None if self.nosql_kind().is_some() => {
                                            let text = text.replace("SQL editor", "editor").replace("queries", "statements");
                                            rows.push((key_text(m, k), text.replace("query", "statement")));
                                        }
                                        None => rows.push((key_text(m, k), text.to_string())),
                                    }
                                }
                            }
                            for (k, d) in [
                                ("Ctrl+Space", tr("Autocomplete")),
                                ("Esc", tr("Stop the running query")),
                                ("F2", tr("Edit the cell (in a grid), rename (in the browser)")),
                                ("Del", tr("Delete rows (in a grid), drop (in the browser)")),
                                ("Shift+Del", tr("Empty the table or database (in the browser)")),
                                ("Shift+-", tr("Collapse all (in the browser)")),
                                ("Ctrl+C", tr("Copy the cell or the selected rows")),
                                ("Ctrl+A", tr("Select all rows (in a grid)")),
                                ("Shift+Up, Shift+Down", tr("Select several rows (in a grid)")),
                                ("Ctrl+Home, Ctrl+End", tr("First or last row (in a grid)")),
                            ] {
                                // The keys of grids and of the SQL object browser.
                                if self.nosql_kind().is_none() || matches!(k, "Esc" | "Ctrl+C" | "Ctrl+A") {
                                    rows.push((crate::icons::keys(k), d.into()));
                                }
                            }
                            rows.sort_by(|a, b| a.1.cmp(&b.1));
                            for (k, d) in rows {
                                ui.label(d);
                                ui.label(RichText::new(k).monospace().strong());
                                ui.end_row();
                            }
                        });
                    });
                });
            self.show_shortcuts = open && !ctx.input(|i| i.key_pressed(Key::Escape));
        }
        if self.show_about {
            egui::Window::new(tr("About")).id(egui::Id::unique("about")).open(&mut self.show_about).collapsible(false).resizable(false).show(ctx, |ui| {
                ui.heading(tr("SQLvanta"));
                ui.label(tr!("Version {env}", env = env!("CARGO_PKG_VERSION")));
                ui.label(tr("A fast, native database client for MySQL, MariaDB, PostgreSQL, SQL Server, SQLite, Oracle, MongoDB and Redis / Valkey, written in Rust."));
                ui.label(tr("Developed by Senthil Nasa. MIT licensed."));
                ui.hyperlink("https://sqlvanta.senthilnasa.me");
            });
        }
    }

    /// True while a dialog should receive the keyboard instead.
    fn modal_open(&self) -> bool {
        self.confirm.is_some()
            || self.spaces.get(self.cur).is_some_and(|w| w.explorer.has_dialog() || w.nosql.as_ref().is_some_and(|b| b.has_dialog()))
            || self.closing.is_some()
            || self.rename.is_some()
            || self.export.is_some()
            || self.error.is_some()
            || self.transfer.is_open()
            || self.manager.open
            || self.pw_prompt.profile.is_some()
            || crate::conn_ssh::asks_about_host_key()
    }

    /// Screens for the screenshot tool (debug builds only).
    fn dev_target(&mut self, ctx: &egui::Context, actions: &mut Vec<Action>) {
        let Some(target) = self.dev_open.clone() else { return };
        let first = self.profiles.profiles.iter().find(|p| self.servers.contains_key(&p.id)).map(|p| p.id);
        let (true, Some(id)) = (self.connecting.is_empty(), first) else { return };
        self.dev_open = None;
        self.goto_server(id);
        let db = self.servers[&id].session.start_database();
        if let Some(w) = self.workspace(id) {
            w.explorer.reveal(explorer::Node::Folder(db.clone(), ObjectKind::Table));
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
            ("connections", "") => self.manager.open = true,
            ("connections", tab) => self.manager.show_tab(tab),
            ("prefs", tab) => {
                self.prefs.open = true;
                self.prefs.tab = tab.parse().unwrap_or(0);
            }
            ("export", _) => self.transfer = Transfer::export(&self.profiles),
            ("error", text) => self.error = Some(ErrorDialog { title: tr("Cannot connect").into(), error: text.into() }),
            ("tabs", n) => {
                for _ in 0..n.parse().unwrap_or(14) {
                    self.perform(Do::NewQuery, ctx, actions);
                }
            }
            ("shortcuts", _) => self.show_shortcuts = true,
            ("dashboard", _) => self.perform(obj(ObjCmd::Dashboard), ctx, actions),
            ("builder", tables) => {
                self.perform(obj(ObjCmd::QueryBuilder), ctx, actions);
                if !tables.is_empty() {
                    ctx.data_mut(|d| d.insert_temp(egui::Id::unique("dev-builder"), tables.to_string()));
                }
            }
            ("er", _) => self.perform(obj(ObjCmd::ErDiagram), ctx, actions),
            ("users", "") => self.perform(obj(ObjCmd::Users), ctx, actions),
            ("users", "add") => self.perform(obj(ObjCmd::AddUser), ctx, actions),
            ("search", text) => {
                self.perform(obj(ObjCmd::DataSearch), ctx, actions);
                if !text.is_empty() {
                    ctx.data_mut(|d| d.insert_temp(egui::Id::unique("dev-search"), text.to_string()));
                }
            }
            ("backup", _) => self.perform(obj(ObjCmd::Backup), ctx, actions),
            ("script", _) => self.perform(obj(ObjCmd::Restore), ctx, actions),
            ("copy", _) => self.perform(obj(ObjCmd::CopyDatabase), ctx, actions),
            ("jobs", _) => self.perform(Do::Schedules, ctx, actions),
            ("report", _) => self.perform(Do::Report, ctx, actions),
            ("compare", _) => self.perform(obj(ObjCmd::Compare), ctx, actions),
            // `sync:source>target`, `datasync:source>target`, `visual:source>target`, `import:file`.
            (mode @ ("sync" | "datasync" | "visual"), dbs) => {
                use crate::tabs::compare::{CompareTab, Mode};
                let mode = match mode {
                    "sync" => Mode::Schema,
                    "datasync" => Mode::Data,
                    _ => Mode::Visual,
                };
                let (a, b) = dbs.split_once('>').unwrap_or((dbs, ""));
                let mut t = CompareTab::with_mode(self.servers[&id].clone(), Some(a.into()), mode);
                t.preset(a, b);
                actions.push(Action::OpenTab(Box::new(t)));
            }
            ("external", _) => self.perform(obj(ObjCmd::ImportExternal), ctx, actions),
            ("import", file) => {
                let mut t = crate::tabs::import::ImportTab::new(self.servers[&id].clone(), db.clone(), String::new());
                if !file.is_empty() {
                    t.preset_file(file);
                }
                actions.push(Action::OpenTab(Box::new(t)));
            }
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

/// The files of a "recent" submenu, with a note when there are none.
fn recent_menu(ui: &mut egui::Ui, files: Vec<PathBuf>) -> Vec<PathBuf> {
    if files.is_empty() {
        ui.label(RichText::new(tr("No recent files")).color(theme::muted(ui)));
    }
    files
}

/// `label` with a tick when a long task of one of the tabs has ended.
fn marked(finished: &HashSet<usize>, tabs: &[Box<dyn TabView>], label: String) -> String {
    if tabs.iter().any(|t| finished.contains(&tab_id(t.as_ref()))) {
        format!("✔ {label}")
    } else {
        label
    }
}

fn connection_tip(s: &ServerHandle) -> String {
    let p = s.session.profile();
    let mut tip = format!("{}\n{}", p.display_target(), s.session.info().label());
    if p.engine.is_networked() {
        if !p.username.is_empty() {
            tip.push_str(&tr!("\nUser: {username}", username = p.username));
        }
        let via = match (p.tunnelled(), s.session.info().tls) {
            (true, _) if p.http_tunnel.enabled => tr("HTTP tunnel"),
            (true, _) => tr("SSH tunnel"),
            (_, true) => tr("TLS encryption"),
            _ => tr("Not encrypted"),
        };
        tip.push_str(&format!("\n{via}"));
    }
    if !p.database.is_empty() {
        tip.push_str(&tr!("\nDatabase: {database}", database = p.database));
    }
    if p.read_only {
        tip.push_str(tr("\nRead-only"));
    }
    tip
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
        column: match &e.selected {
            explorer::Node::Column(_, _, c) => Some(c.clone()),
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
            if ui.button(tr("Cancel")).clicked() || ui.input(|i| i.key_pressed(Key::Escape)) {
                decision = Some(false);
            }
        });
    });
    decision
}

impl eframe::App for SqlVantaApp {
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        if let Some(s) = &mut self.script {
            s.input(ctx, raw);
        }
        raw.events.append(&mut self.inject);
    }

    fn output_hook(&mut self, _ctx: &egui::Context, output: &mut egui::FullOutput) {
        if let Some(s) = &mut self.script {
            s.output(output);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        crate::widgets::keep_tab(&ctx);
        self.app_icon.update(&ctx);
        if let Some(d) = self.devshot.as_mut().filter(|_| self.script.is_none()) {
            d.frame(&ctx);
        }
        if let Some(size) = self.script.as_mut().and_then(|s| s.font.take()) {
            self.settings.font_size = size;
        }
        crate::i18n::set(&self.settings.language);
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
            && self.spaces.iter().any(|w| w.dirty(self.settings.prompt_unsaved))
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.closing = Some(Closing::Quit);
        }

        // Auto-lock after inactivity.
        if ctx.input(|i| !i.events.is_empty() || i.pointer.is_moving()) {
            self.last_activity = Instant::now();
        }
        if self.settings.auto_lock_minutes > 0
            && self.last_activity.elapsed().as_secs() > self.settings.auto_lock_minutes * 60
            // Locking disconnects, which would roll the transaction back.
            && !self.closing_transaction(Closing::Quit)
        {
            self.lock();
            self.toasts.info(tr("SQLvanta was locked after inactivity."));
            return;
        }

        self.start_up(&ctx);
        self.poll();
        if let Some(e) = self.vault.as_mut().and_then(crate::chatgpt::keep_renewed) {
            self.toasts.error(tr!("The ChatGPT sign-in could not be saved: {e}", e = e));
        }
        crate::tabs::drain_log(&mut self.history);
        self.watch_tasks(&ctx);
        if self.session.due() {
            self.save_session();
        }
        if self.session.started {
            ctx.request_repaint_after(Duration::from_secs(5));
        }
        if !self.queued_files.is_empty() && self.current_server().is_some() {
            for p in std::mem::take(&mut self.queued_files) {
                self.open_path(p, &ctx);
            }
        }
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
                tr!(
                    "SQLvanta - [{name}/{db} - {display_target}]",
                    name = s.name,
                    db = db,
                    display_target = s.session.profile().display_target()
                )
            }
            None => tr("SQLvanta").into(),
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
                for (m, k, d, _) in shortcuts(self.settings.execute_f5) {
                    if self.allows(&d) && i.consume_shortcut(&KeyboardShortcut::new(m, k)) {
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
                w.explorer.paste_names = self.settings.dblclick_pastes_name;
                w.explorer.plain_names = !self.settings.backquotes && s.session.profile().engine == EngineKind::MySql;
                egui::Panel::left("explorer")
                    .frame(egui::Frame::new().fill(theme::browser_bg(dark, s.color)).inner_margin(egui::Margin::symmetric(6, 4)))
                    .resizable(true)
                    .default_size(270.0)
                    .min_size(150.0)
                    .show(ui, |ui| match &mut w.nosql {
                        Some(b) => b.ui(ui, &mut actions, &mut self.toasts),
                        None => w.explorer.ui(ui, &s, &mut actions),
                    });
            }
        }
        if let Some(w) = self.spaces.get_mut(self.cur) {
            if let Some(s) = w.server.clone() {
                match &mut w.nosql {
                    Some(b) => b.dialogs_ui(&ctx, &mut actions, &mut self.toasts),
                    None => w.explorer.dialogs_ui(&ctx, &s, &mut actions, &mut self.toasts),
                }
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
                vault: self.vault.as_ref(),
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
                        if ui.button(crate::icons::keys(tr("New query editor  (Ctrl+T)"))).clicked() {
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
        self.preferences_ui(&ctx);
        self.dialogs(&ctx, &mut actions);
        crate::conn_ssh::host_key_dialog(&ctx);
        for d in todo {
            self.perform(d, &ctx, &mut actions);
        }
        self.handle_actions(&ctx, actions);
        if let Some(error) = self.toasts.show(&ctx) {
            self.error = Some(ErrorDialog { title: tr("Error").into(), error });
        }
    }

    fn save(&mut self, _storage: &mut dyn eframe::Storage) {
        let _ = self.settings.save(&self.data_dir);
        self.save_session();
    }
}

/// `name` with the first free number behind it: "shop (2)", then "shop (3)".
fn numbered_name(name: &str, taken: &HashSet<&str>) -> String {
    let number = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let base = match name.strip_suffix(')').and_then(|s| s.rsplit_once(" (")) {
        Some((base, n)) if number(n) => base,
        _ => name,
    };
    (2..).map(|n| format!("{base} ({n})")).find(|n| !taken.contains(n.as_str())).expect("some number is free")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn further_connections_to_a_server_are_numbered() {
        let name = |name: &str, taken: &[&str]| numbered_name(name, &taken.iter().copied().collect());
        assert_eq!(name("shop", &["shop"]), "shop (2)");
        assert_eq!(name("shop", &["shop", "shop (2)"]), "shop (3)");
        assert_eq!(name("shop (2)", &["shop", "shop (2)"]), "shop (3)");
        // The first was closed.
        assert_eq!(name("shop (3)", &["shop (3)"]), "shop (2)");
        assert_eq!(name("shop (live)", &["shop (live)"]), "shop (live) (2)");
    }

    #[test]
    fn shortcuts_are_unique_and_named() {
        for f5 in [false, true] {
            let all = shortcuts(f5);
            for (i, a) in all.iter().enumerate() {
                for b in &all[i + 1..] {
                    assert!(a.0 != b.0 || a.1 != b.1, "{} used twice", key_text(a.0, a.1));
                }
            }
        }
        let key = |f5: bool, d: Do| shortcuts(f5).into_iter().find(|s| s.2 == d && s.0 == NONE).map(|s| s.1);
        assert_eq!(key(true, Do::Tab(Cmd::RunCurrent)), Some(Key::F5));
        assert_eq!(key(true, Do::Obj(ObjCmd::Refresh)), Some(Key::F9));
        assert_eq!(key(false, Do::Tab(Cmd::RunCurrent)), Some(Key::F9));
        assert_eq!(key_text(CTRL | SHIFT, Key::B), "Ctrl+Shift+B");
    }
}
