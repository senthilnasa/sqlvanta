//! Snippets tab.

use super::{AppCtx, TabView};
use uuid::Uuid;

pub struct SnippetsTab {
    server: Option<Uuid>
}

impl SnippetsTab {
    pub fn new(server: Option<Uuid>) -> Self {
        Self { server }
    }
}

impl TabView for SnippetsTab {
    fn title(&self) -> String {
        "Snippets".into()
    }
    fn icon(&self) -> &'static str {
        "✂"
    }
    fn server(&self) -> Option<Uuid> {
        self.server
    }
    fn ui(&mut self, ui: &mut egui::Ui, _ctx: &mut AppCtx) {
        ui.label("Snippets");
    }
}
