//! Backup tab.

use super::{AppCtx, ServerHandle, TabView};
use uuid::Uuid;

pub struct BackupTab {
    server: ServerHandle, database: Option<String>, tables: Vec<String>
}

impl BackupTab {
    pub fn new(server: ServerHandle, database: Option<String>) -> Self {
        Self { server, database, tables: Vec::new() }
    }
}

impl BackupTab {
    pub fn select_tables(&mut self, t: Vec<String>) {
        self.tables = t;
    }
}

impl TabView for BackupTab {
    fn title(&self) -> String {
        "Backup".into()
    }
    fn icon(&self) -> &'static str {
        "💾"
    }
    fn server(&self) -> Option<Uuid> {
        Some(self.server.id)
    }
    fn ui(&mut self, ui: &mut egui::Ui, _ctx: &mut AppCtx) {
        ui.label("Backup");
    }
}
