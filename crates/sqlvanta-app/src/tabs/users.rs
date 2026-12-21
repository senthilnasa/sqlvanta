//! Users tab.

use super::{AppCtx, ServerHandle, TabView};
use uuid::Uuid;

pub struct UsersTab {
    server: ServerHandle
}

impl UsersTab {
    pub fn new(server: ServerHandle) -> Self {
        Self { server }
    }
}

impl TabView for UsersTab {
    fn title(&self) -> String {
        "Users".into()
    }
    fn icon(&self) -> &'static str {
        "👥"
    }
    fn server(&self) -> Option<Uuid> {
        Some(self.server.id)
    }
    fn ui(&mut self, ui: &mut egui::Ui, _ctx: &mut AppCtx) {
        ui.label("Users");
    }
}
