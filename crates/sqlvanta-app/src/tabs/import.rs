//! Import tab.

use super::{AppCtx, ServerHandle, TabView};
use uuid::Uuid;

pub struct ImportTab {
    server: ServerHandle, database: String, table: String
}

impl ImportTab {
    pub fn new(server: ServerHandle, database: String, table: String) -> Self {
        Self { server, database, table }
    }
}

impl TabView for ImportTab {
    fn title(&self) -> String {
        "Import".into()
    }
    fn icon(&self) -> &'static str {
        "⬇"
    }
    fn server(&self) -> Option<Uuid> {
        Some(self.server.id)
    }
    fn ui(&mut self, ui: &mut egui::Ui, _ctx: &mut AppCtx) {
        ui.label("Import");
    }
}
