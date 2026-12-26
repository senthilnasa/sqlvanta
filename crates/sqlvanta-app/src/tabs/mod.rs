//! Workspace tabs. Every tab type implements [`TabView`]; the shell owns a
//! list of boxed tabs and gives each one an [`AppCtx`] to talk back to the
//! application (open other tabs, refresh the explorer, show toasts, ask for
//! confirmation).

pub mod assist;
pub mod backup;
pub mod builder;
pub mod compare;
pub mod copy;
pub mod dashboard;
pub mod datagen;
pub mod designer;
pub mod er;
pub mod import;
pub mod info;
pub mod processes;
pub mod query;
pub mod report;
pub mod schedules;
pub mod search;
pub mod snippets;
pub mod table;
pub mod users;

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use sqlvanta_core::config::Settings;
use sqlvanta_core::engine::{Dialect, Session};
use sqlvanta_core::sql::txn::{TxnCommand, TxnState};
use sqlvanta_core::store::{History, HistoryEntry};
use uuid::Uuid;

use crate::icons::Icon;
use crate::toast::Toasts;

/// A connected server as seen by tabs.
#[derive(Clone)]
pub struct ServerHandle {
    pub id: Uuid,
    pub name: String,
    pub session: Arc<Session>,
    pub color: Option<[u8; 3]>,
}

/// Requests from tabs and dialogs to the shell.
pub enum Action {
    OpenTab(Box<dyn TabView>),
    /// Open a new query tab, optionally pre-filled.
    OpenQuery {
        server: Uuid,
        database: Option<String>,
        sql: String,
    },
    /// Show the data of a table in the Table Data pane, or in its own tab.
    OpenTable {
        server: Uuid,
        database: String,
        table: String,
        is_view: bool,
        new_tab: bool,
    },
    /// Insert text at the cursor of the current query editor (or a new one).
    InsertSql {
        server: Uuid,
        sql: String,
    },
    /// Show the export dialog.
    Export(Box<crate::export::ExportJob>),
    /// Reload the explorer for a server (and a database, if given).
    Refresh {
        server: Uuid,
        database: Option<String>,
    },
    /// Run statements on a pooled connection, then refresh and toast.
    RunSql {
        server: Uuid,
        database: Option<String>,
        statements: Vec<String>,
        success: String,
        refresh: bool,
    },
    /// Ask before doing `then`.
    Confirm {
        title: String,
        message: String,
        confirm_label: String,
        danger: bool,
        then: Box<Action>,
    },
    Disconnect(Uuid),
    /// Open the assistant's page of the preferences.
    AssistantSettings,
    /// Ask the assistant about a table, in a query tab of its database.
    ExplainTable {
        server: Uuid,
        database: String,
        table: String,
    },
    /// Select a node in a server's object browser.
    Reveal {
        server: Uuid,
        node: crate::explorer::Node,
    },
    /// Show the Info tab for the selected object.
    ShowInfo {
        server: Uuid,
    },
    /// Run an object browser command on the current selection.
    Command {
        server: Uuid,
        cmd: crate::explorer::ObjCmd,
    },
    /// Set the colour of a connection (tab and object browser).
    SetColor {
        server: Uuid,
        color: Option<[u8; 3]>,
    },
    /// Run a command of the object browser's table menu from another screen.
    TableCommand {
        server: Uuid,
        database: String,
        table: String,
        is_view: bool,
        cmd: crate::explorer::ObjCmd,
    },
}

/// Commands from the menus, toolbar and shortcuts to the current tab.
#[derive(Clone, Debug, PartialEq)]
pub enum Cmd {
    RunCurrent,
    RunSelected,
    RunAll,
    /// Run the current statement and make its result editable.
    RunEdit,
    Stop,
    Explain,
    FormatCurrent,
    FormatSelected,
    FormatAll,
    Save,
    SaveAs,
    OpenHere,
    InsertFile,
    Upper,
    Lower,
    Comment,
    Uncomment,
    Find,
    FindNext,
    FindPrevious,
    ToggleBookmark,
    NextBookmark,
    PreviousBookmark,
    ClearBookmarks,
    Replace,
    Goto,
    Insert(String),
    FocusEditor,
    FocusResults,
    /// Cycle grid, form and text view.
    NextView,
    /// Show the result as a chart, or go back to the grid.
    ShowChart,
    /// Lower tab by number, from 1; 9 = last.
    LowerTab(usize),
    ShowTable {
        database: String,
        table: String,
        is_view: bool,
    },
    ShowInfo,
    ShowHistory,
    RefreshData,
    ExportResult,
    ReloadCompletion,
    Rename(String),
    SetDatabase(String),
    Txn(TxnCommand),
    /// Copy the current statement or selection without line breaks.
    CopyOneLine,
    /// Pick a statement template to insert.
    Template,
    AddFavorite,
    /// Show or hide the assistant panel.
    ToggleAssistant,
    /// Open the assistant on "Explain table".
    ExplainTable(String),
}

/// What the status bar shows about the current tab.
#[derive(Default, Clone)]
pub struct TabStatus {
    pub message: String,
    pub exec: Option<std::time::Duration>,
    pub total: Option<std::time::Duration>,
    pub rows: Option<u64>,
    pub line_col: Option<(usize, usize)>,
}

/// Object selected in the object browser.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Selection {
    pub database: Option<String>,
    /// Table or view name, and whether it is a view.
    pub table: Option<(String, bool)>,
    /// A selected routine, trigger or event.
    pub object: Option<(sqlvanta_core::db::meta::ObjectKind, String)>,
    pub column: Option<String>,
}

/// A table or view dragged out of the object browser (egui `dnd` payload),
/// dropped on the schema designer or the query builder.
#[derive(Clone, Debug)]
pub struct DraggedTable {
    pub server: Uuid,
    pub database: String,
    pub table: String,
    #[allow(dead_code)]
    pub is_view: bool,
}

/// Which parts of the window are visible (Ctrl+Shift+1/2/3).
#[derive(Clone, Copy, Debug)]
pub struct Panes {
    pub browser: bool,
    pub results: bool,
    pub editor: bool,
}

impl Default for Panes {
    fn default() -> Self {
        Self { browser: true, results: true, editor: true }
    }
}

/// What a tab can use while drawing.
pub struct AppCtx<'a> {
    pub settings: &'a Settings,
    pub servers: &'a HashMap<Uuid, ServerHandle>,
    pub history: &'a mut History,
    pub toasts: &'a mut Toasts,
    pub actions: &'a mut Vec<Action>,
    pub data_dir: &'a Path,
    pub dark: bool,
    pub selection: Selection,
    pub panes: Panes,
    /// The unlocked vault, for keys a tab needs when it sends a request.
    pub vault: Option<&'a sqlvanta_core::vault::Vault>,
}

impl AppCtx<'_> {
    pub fn server(&self, id: Uuid) -> Option<&ServerHandle> {
        self.servers.get(&id)
    }
    pub fn push(&mut self, a: Action) {
        self.actions.push(a);
    }
}

pub trait TabView {
    fn title(&self) -> String;

    /// Whether a statement is running, so that it can be stopped.
    fn running(&self) -> bool {
        self.status().message.starts_with("Running")
    }
    fn icon(&self) -> Icon {
        Icon::Text
    }
    /// Tooltip of the tab, such as the full path of its file.
    fn tip(&self) -> String {
        self.title()
    }
    /// Handle a command; false = not supported by this tab.
    fn command(&mut self, _cmd: &Cmd, _ctx: &mut AppCtx, _egui: &egui::Context) -> bool {
        false
    }
    fn status(&self) -> TabStatus {
        TabStatus::default()
    }
    /// Current database of a query tab.
    fn database(&self) -> Option<String> {
        None
    }
    /// Transaction state of the tab's own session, if it has one.
    fn transaction(&self) -> Option<(Dialect, TxnState)> {
        None
    }
    /// Names of database objects changed, so cached ones are stale.
    fn schema_changed(&mut self) {}
    /// Server this tab belongs to, so tabs can be closed on disconnect.
    fn server(&self) -> Option<Uuid> {
        None
    }
    fn ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx);
    /// Unsaved edits that would be lost on close.
    fn dirty(&self) -> bool {
        false
    }
    /// Query text to keep in the session; `None` = the tab is not restored.
    fn snapshot(&self) -> Option<sqlvanta_core::store::SavedTab> {
        None
    }
    /// A task of this tab that may take long is still running.
    fn busy(&mut self) -> bool {
        false
    }
    /// Ping an idle dedicated connection so the server does not close it.
    fn keep_alive(&mut self, _egui: &egui::Context) {}
    /// Unsaved data edits, asked about even when the prompt for text is off.
    fn unsaved_data(&self) -> bool {
        self.dirty()
    }
    /// The page a new tab starts on, and whether it adds a row there. Given to
    /// `show_start` of the tab that is already open for the same object.
    fn start(&self) -> (usize, bool) {
        (0, false)
    }
    fn show_start(&mut self, _start: (usize, bool)) {}
    /// Stable key so the same object is not opened twice.
    fn key(&self) -> Option<String> {
        None
    }
}

/// Statements the application ran itself, waiting to be written to the history.
static SQL_LOG: std::sync::Mutex<Vec<HistoryEntry>> = std::sync::Mutex::new(Vec::new());

/// Record a statement run by the application (grid saves, DDL, admin). Safe to
/// call from background tasks.
pub fn log_sql(connection: &str, database: &str, sql: &str, ok: bool, duration: std::time::Duration) {
    let entry = HistoryEntry {
        at: chrono::Utc::now(),
        connection: connection.to_string(),
        database: database.to_string(),
        sql: sql.trim().trim_end_matches(';').to_string(),
        duration_ms: duration.as_millis() as u64,
        ok,
        rows: 0,
    };
    SQL_LOG.lock().unwrap().push(entry);
}

/// Record an event, such as a reconnect, as a comment.
pub fn log_note(connection: &str, database: &str, text: &str) {
    log_sql(connection, database, &format!("/* {} */", text.replace("*/", "* /")), true, Default::default());
}

/// Move the recorded statements into the history.
pub fn drain_log(history: &mut History) {
    for entry in std::mem::take(&mut *SQL_LOG.lock().unwrap()) {
        let _ = history.push(entry);
    }
}
