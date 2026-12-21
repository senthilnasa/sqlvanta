//! Dashboard tab.

use super::{AppCtx, ServerHandle, TabView};
use uuid::Uuid;

pub struct DashboardTab {
    server: ServerHandle
}

impl DashboardTab {
    pub fn new(server: ServerHandle) -> Self {
        Self { server }
    }
}

impl TabView for DashboardTab {
    fn title(&self) -> String {
        "Dashboard".into()
    }
    fn icon(&self) -> &'static str {
        "📈"
    }
    fn server(&self) -> Option<Uuid> {
        Some(self.server.id)
    }
    fn ui(&mut self, ui: &mut egui::Ui, _ctx: &mut AppCtx) {
        ui.label("Dashboard");
    }
}
