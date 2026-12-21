//! Workspace tabs. Every tab type implements [`TabView`]; the shell owns a
//! list of boxed tabs and gives each one an [`AppCtx`] to talk back to the
//! application (open other tabs, refresh the explorer, show toasts, ask for
//! confirmation).

pub mod backup;
pub mod builder;
pub mod compare;
pub mod dashboard;
pub mod datagen;
pub mod designer;
pub mod er;
pub mod import;
pub mod processes;
pub mod query;
pub mod schedules;
pub mod snippets;
pub mod table;
pub mod users;

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use sqlvanta_core::config::Settings;
use sqlvanta_core::engine::Session;
use sqlvanta_core::store::History;
use uuid::Uuid;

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
    /// Open the data / structure view of a table.
    OpenTable {
        server: Uuid,
        database: String,
        table: String,
        is_view: bool,
    },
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
    /// Short icon (emoji from the bundled icon font).
    fn icon(&self) -> &'static str {
        "📄"
    }
    /// Server this tab belongs to, so tabs can be closed on disconnect.
    fn server(&self) -> Option<Uuid> {
        None
    }
    fn ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx);
    /// Unsaved edits that would be lost on close.
    fn dirty(&self) -> bool {
        false
    }
    /// Stable key so the same object is not opened twice.
    fn key(&self) -> Option<String> {
        None
    }
}
