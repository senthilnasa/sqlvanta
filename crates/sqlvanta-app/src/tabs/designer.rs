//! Designer tab.

use super::{AppCtx, ServerHandle, TabView};
use uuid::Uuid;

pub struct DesignerTab {
    server: ServerHandle, database: String, table: Option<String>
}

impl DesignerTab {
    pub fn open(server: ServerHandle, database: String, table: Option<String>) -> Self {
        Self { server, database, table }
    }
}

impl TabView for DesignerTab {
    fn title(&self) -> String {
        "Designer".into()
    }
    fn icon(&self) -> &'static str {
        "🛠"
    }
    fn server(&self) -> Option<Uuid> {
        Some(self.server.id)
    }
    fn ui(&mut self, ui: &mut egui::Ui, _ctx: &mut AppCtx) {
        ui.label("Designer");
    }
}
