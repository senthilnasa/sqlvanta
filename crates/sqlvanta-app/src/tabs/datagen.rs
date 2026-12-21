//! Generate data tab.

use super::{AppCtx, ServerHandle, TabView};
use uuid::Uuid;

pub struct DataGenTab {
    server: ServerHandle, database: String, table: String
}

impl DataGenTab {
    pub fn new(server: ServerHandle, database: String, table: String) -> Self {
        Self { server, database, table }
    }
}

impl TabView for DataGenTab {
    fn title(&self) -> String {
        "Generate data".into()
    }
    fn icon(&self) -> &'static str {
        "🎲"
    }
    fn server(&self) -> Option<Uuid> {
        Some(self.server.id)
    }
    fn ui(&mut self, ui: &mut egui::Ui, _ctx: &mut AppCtx) {
        ui.label("Generate data");
    }
}
