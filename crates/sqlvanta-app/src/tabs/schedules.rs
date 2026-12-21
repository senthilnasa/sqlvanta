//! Schedules tab.

use super::{AppCtx, TabView};
use uuid::Uuid;

pub struct SchedulesTab {}

impl SchedulesTab {
    pub fn new() -> Self {
        Self {}
    }
}

impl TabView for SchedulesTab {
    fn title(&self) -> String {
        "Schedules".into()
    }
    fn icon(&self) -> &'static str {
        "⏰"
    }
    fn server(&self) -> Option<Uuid> {
        None
    }
    fn ui(&mut self, ui: &mut egui::Ui, _ctx: &mut AppCtx) {
        ui.label("Schedules");
    }
}
