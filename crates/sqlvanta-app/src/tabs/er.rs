//! ER diagram tab.

use super::{AppCtx, ServerHandle, TabView};
use uuid::Uuid;

pub struct ErTab {
    server: ServerHandle, database: String
}

impl ErTab {
    pub fn new(server: ServerHandle, database: String) -> Self {
        Self { server, database }
    }
}

impl TabView for ErTab {
    fn title(&self) -> String {
        "ER diagram".into()
    }
    fn icon(&self) -> &'static str {
        "🔗"
    }
    fn server(&self) -> Option<Uuid> {
        Some(self.server.id)
    }
    fn ui(&mut self, ui: &mut egui::Ui, _ctx: &mut AppCtx) {
        ui.label("ER diagram");
    }
}
