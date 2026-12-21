//! Processes tab.

use super::{AppCtx, ServerHandle, TabView};
use uuid::Uuid;

pub struct ProcessTab {
    server: ServerHandle
}

impl ProcessTab {
    pub fn new(server: ServerHandle) -> Self {
        Self { server }
    }
}

impl TabView for ProcessTab {
    fn title(&self) -> String {
        "Processes".into()
    }
    fn icon(&self) -> &'static str {
        "⚙"
    }
    fn server(&self) -> Option<Uuid> {
        Some(self.server.id)
    }
    fn ui(&mut self, ui: &mut egui::Ui, _ctx: &mut AppCtx) {
        ui.label("Processes");
    }
}
