//! Query builder tab.

use super::{AppCtx, ServerHandle, TabView};
use uuid::Uuid;

pub struct QueryBuilderTab {
    server: ServerHandle, database: String
}

impl QueryBuilderTab {
    pub fn new(server: ServerHandle, database: String) -> Self {
        Self { server, database }
    }
}

impl TabView for QueryBuilderTab {
    fn title(&self) -> String {
        "Query builder".into()
    }
    fn icon(&self) -> &'static str {
        "🧩"
    }
    fn server(&self) -> Option<Uuid> {
        Some(self.server.id)
    }
    fn ui(&mut self, ui: &mut egui::Ui, _ctx: &mut AppCtx) {
        ui.label("Query builder");
    }
}
