//! Compare tab.

use super::{AppCtx, ServerHandle, TabView};
use uuid::Uuid;

pub struct CompareTab {
    server: ServerHandle, database: Option<String>
}

impl CompareTab {
    pub fn new(server: ServerHandle, database: Option<String>) -> Self {
        Self { server, database }
    }
}

impl TabView for CompareTab {
    fn title(&self) -> String {
        "Compare".into()
    }
    fn icon(&self) -> &'static str {
        "⇄"
    }
    fn server(&self) -> Option<Uuid> {
        Some(self.server.id)
    }
    fn ui(&mut self, ui: &mut egui::Ui, _ctx: &mut AppCtx) {
        ui.label("Compare");
    }
}
