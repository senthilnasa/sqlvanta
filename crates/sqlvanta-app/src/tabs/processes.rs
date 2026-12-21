//! Process monitor: live process list with filtering, sorting and kill.

use std::time::{Duration, Instant};

use egui::RichText;
use sqlvanta_core::db::ResultSet;
use uuid::Uuid;

use super::{Action, AppCtx, ServerHandle, TabView};
use crate::runtime::{self, Task};
use crate::theme;
use crate::widgets::grid::{self, GridOptions, GridState};

const INTERVALS: [u64; 4] = [1, 2, 5, 10];

struct PendingKill {
    id: u64,
    query_only: bool,
}

pub struct ProcessTab {
    server: ServerHandle,
    uid: Uuid,
    data: Option<ResultSet>,
    view: ResultSet,
    grid: GridState,
    load: Task<Result<ResultSet, String>>,
    kill_task: Task<Result<String, String>>,
    error: Option<String>,
    auto: bool,
    interval: u64,
    last_load: Option<Instant>,
    filter: String,
    hide_sleeping: bool,
    selected_id: Option<String>,
    confirm: Option<PendingKill>,
    /// Inputs the current `view` was built from.
    view_key: (String, bool, u64),
    data_gen: u64,
}

impl ProcessTab {
    pub fn new(server: ServerHandle) -> Self {
        Self {
            server,
            uid: Uuid::new_v4(),
            data: None,
            view: ResultSet::default(),
            grid: GridState::default(),
            load: Task::idle(),
            kill_task: Task::idle(),
            error: None,
            auto: true,
            interval: 2,
            last_load: None,
            filter: String::new(),
            hide_sleeping: false,
            selected_id: None,
            confirm: None,
            view_key: (String::new(), false, u64::MAX),
            data_gen: 0,
        }
    }

    fn reload(&mut self, ctx: &egui::Context) {
        if self.load.is_running() {
            return;
        }
        self.last_load = Some(Instant::now());
        let session = self.server.session.clone();
        self.load = runtime::spawn(ctx, async move {
            let mut c = session.conn().await.map_err(|e| e.to_string())?;
            c.processlist().await.map_err(|e| e.to_string())
        });
    }

    fn rebuild_view(&mut self) {
        let Some(data) = &self.data else { return };
        let mut v = ResultSet {
            columns: data.columns.clone(),
            ..Default::default()
        };
        let filter = self.filter.to_lowercase();
        let cmd_col = col_index(data, "command");
        for row in &data.rows {
            if self.hide_sleeping {
                if let Some(c) = cmd_col {
                    if row[c].display().eq_ignore_ascii_case("sleep") {
                        continue;
                    }
                }
            }
            if !row_matches(row.iter().map(|c| c.display()), &filter) {
                continue;
            }
            v.rows.push(row.clone());
        }
        v.total_rows = v.rows.len() as u64;
        self.view = v;
        let sort = self.grid.client_sort;
        self.grid = GridState::default();
        self.grid.client_sort = sort;
        // Restore selection by process id.
        if let (Some(id), Some(idc)) = (&self.selected_id, col_index(&self.view, "id")) {
            if let Some(r) = self.view.rows.iter().position(|row| &row[idc].display() == id) {
                self.grid.selected = Some((r, 0));
                self.grid.selected_rows = [r].into();
            }
        }
        self.view_key = (self.filter.clone(), self.hide_sleeping, self.data_gen);
    }

    fn selected_row(&self) -> Option<&Vec<sqlvanta_core::db::Cell>> {
        let (r, _) = self.grid.selected?;
        self.view.rows.get(r)
    }

    fn start_kill(&mut self, ctx: &egui::Context, k: PendingKill) {
        let session = self.server.session.clone();
        self.kill_task = runtime::spawn(ctx, async move {
            let mut c = session.conn().await.map_err(|e| e.to_string())?;
            c.kill(k.id, k.query_only).await.map_err(|e| e.to_string())?;
            Ok(if k.query_only {
                format!("Query of process {} killed", k.id)
            } else {
                format!("Connection {} killed", k.id)
            })
        });
    }
}

fn col_index(rs: &ResultSet, name: &str) -> Option<usize> {
    rs.columns.iter().position(|c| c.name.eq_ignore_ascii_case(name))
}

/// Case-insensitive substring match over any cell. `needle` must be lowercase.
fn row_matches(cells: impl Iterator<Item = String>, needle: &str) -> bool {
    needle.is_empty() || cells.into_iter().any(|c| c.to_lowercase().contains(needle))
}

impl TabView for ProcessTab {
    fn title(&self) -> String {
        format!("Processes · {}", self.server.name)
    }
    fn icon(&self) -> &'static str {
        "⚙"
    }
    fn server(&self) -> Option<Uuid> {
        Some(self.server.id)
    }
    fn key(&self) -> Option<String> {
        Some(format!("processes:{}", self.server.id))
    }

    fn ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        let egui_ctx = ui.ctx().clone();
        let caps = self.server.session.capabilities();
        if !caps.processlist {
            ui.add_space(20.0);
            ui.label(format!(
                "The process list is not available for {}.",
                self.server.session.kind().label()
            ));
            return;
        }

        // Results.
        if let Some(r) = self.load.take() {
            match r {
                Ok(rs) => {
                    self.data = Some(rs);
                    self.data_gen += 1;
                    self.error = None;
                }
                Err(e) => self.error = Some(e),
            }
        }
        if let Some(r) = self.kill_task.take() {
            match r {
                Ok(m) => {
                    ctx.toasts.success(m);
                    self.last_load = None;
                }
                Err(e) => ctx.toasts.error(e),
            }
            self.reload(&egui_ctx);
        }
        let due = match self.last_load {
            None => true,
            Some(t) => self.auto && t.elapsed() >= Duration::from_secs(self.interval),
        };
        if due && !self.load.is_running() && !(self.error.is_some() && !self.auto) {
            self.reload(&egui_ctx);
        }
        if self.auto {
            egui_ctx.request_repaint_after(Duration::from_millis(500));
        }
        if self.view_key != (self.filter.clone(), self.hide_sleeping, self.data_gen) {
            self.rebuild_view();
        }

        // Toolbar.
        ui.horizontal(|ui| {
            if ui.button("⟳ Refresh").clicked() {
                self.last_load = None;
                self.reload(&egui_ctx);
            }
            ui.checkbox(&mut self.auto, "Auto-refresh");
            ui.add_enabled_ui(self.auto, |ui| {
                egui::ComboBox::from_id_salt(self.uid.to_string() + "iv")
                    .selected_text(format!("{} s", self.interval))
                    .width(60.0)
                    .show_ui(ui, |ui| {
                        for s in INTERVALS {
                            ui.selectable_value(&mut self.interval, s, format!("{s} s"));
                        }
                    });
            });
            ui.separator();
            ui.add(egui::TextEdit::singleline(&mut self.filter).hint_text("Filter…").desired_width(180.0));
            ui.checkbox(&mut self.hide_sleeping, "Hide sleeping");
            if self.load.is_running() {
                ui.spinner();
            }
            let n = self.view.rows.len();
            let total = self.data.as_ref().map(|d| d.rows.len()).unwrap_or(0);
            ui.label(RichText::new(format!("{n} of {total} processes")).color(theme::muted(ui)));
        });
        ui.horizontal(|ui| {
            let sel = self.selected_row().cloned();
            let id = sel
                .as_ref()
                .and_then(|row| col_index(&self.view, "id").map(|c| row[c].display()))
                .and_then(|s| s.parse::<u64>().ok());
            let busy = self.kill_task.is_running();
            let read_only = self.server.session.profile().read_only;
            let can_kill = caps.kill_query && id.is_some() && !busy && !read_only;
            if ui.add_enabled(can_kill, egui::Button::new("⏹ Kill query")).clicked() {
                self.confirm = id.map(|id| PendingKill { id, query_only: true });
            }
            if ui.add_enabled(can_kill, egui::Button::new("✖ Kill connection")).clicked() {
                self.confirm = id.map(|id| PendingKill { id, query_only: false });
            }
            if read_only {
                ui.label(RichText::new("Read-only connection").color(theme::WARNING));
            } else if id.is_none() {
                ui.label(RichText::new("Select a process").color(theme::muted(ui)));
            }
            if busy {
                ui.spinner();
            }
        });
        if let Some(e) = &self.error {
            ui.colored_label(theme::DANGER, e);
        }
        ui.separator();

        // Bottom panel with the selected statement.
        let info = self.selected_row().and_then(|row| {
            let c = col_index(&self.view, "info")?;
            row[c].as_text()
        });
        let db = self.selected_row().and_then(|row| {
            let c = col_index(&self.view, "db")?;
            row[c].as_text()
        });
        egui::Panel::bottom(self.uid.to_string() + "info")
            .resizable(true)
            .default_size(130.0)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Statement").strong());
                    let has = info.as_deref().map(|s| !s.trim().is_empty()).unwrap_or(false);
                    if ui.add_enabled(has, egui::Button::new("🖹 Open in query tab")).clicked() {
                        ctx.push(Action::OpenQuery {
                            server: self.server.id,
                            database: db.clone().filter(|d| !d.is_empty()),
                            sql: info.clone().unwrap_or_default(),
                        });
                    }
                    if ui.add_enabled(has, egui::Button::new("📋 Copy")).clicked() {
                        ui.ctx().copy_text(info.clone().unwrap_or_default());
                    }
                });
                egui::ScrollArea::both().auto_shrink([false, false]).show(ui, |ui| match info.as_deref() {
                    Some(s) if !s.trim().is_empty() => {
                        let job = crate::widgets::highlight::layout(
                            s,
                            egui::FontId::monospace(ctx.settings.font_size),
                            &theme::syntax(ctx.dark),
                        );
                        ui.add(egui::Label::new(job).selectable(true));
                    }
                    _ => {
                        ui.label(RichText::new("No statement running").color(theme::muted(ui)));
                    }
                });
            });

        // Grid.
        if self.data.is_none() {
            if self.error.is_none() {
                ui.spinner();
            }
        } else {
            let before = self.grid.selected;
            grid::result_grid(
                ui,
                egui::Id::unique(self.uid).with("grid"),
                &self.view,
                &mut self.grid,
                None,
                &GridOptions {
                    editable: false,
                    font_size: ctx.settings.font_size,
                    server_sort: None,
                },
            );
            if self.grid.selected != before {
                self.selected_id = self
                    .selected_row()
                    .and_then(|row| col_index(&self.view, "id").map(|c| row[c].display()));
            }
        }

        // Kill confirmation (handled locally so the kill runs on this tab's task).
        if let Some(k) = self.confirm.take() {
            let mut keep = true;
            let mut run = false;
            egui::Modal::new(egui::Id::unique(self.uid).with("kill")).show(&egui_ctx, |ui| {
                ui.set_width(380.0);
                ui.heading(if k.query_only { "Kill query" } else { "Kill connection" });
                ui.add_space(6.0);
                ui.label(if k.query_only {
                    format!("Stop the statement currently running in process {}? The connection stays open.", k.id)
                } else {
                    format!("Terminate connection {}? Its session, open transactions and temporary tables are lost.", k.id)
                });
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if ui
                        .add(egui::Button::new(RichText::new(if k.query_only { "Kill query" } else { "Kill connection" }).color(egui::Color32::WHITE)).fill(theme::DANGER))
                        .clicked()
                    {
                        run = true;
                        keep = false;
                    }
                    if ui.button("Cancel").clicked() {
                        keep = false;
                    }
                });
            });
            if run {
                self.start_kill(&egui_ctx, k);
            } else if keep {
                self.confirm = Some(k);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_matches_any_cell_case_insensitively() {
        let row = vec!["12".to_string(), "Root".to_string(), "SELECT 1".to_string()];
        assert!(row_matches(row.clone().into_iter(), "root"));
        assert!(row_matches(row.clone().into_iter(), "select"));
        assert!(row_matches(row.clone().into_iter(), ""));
        assert!(!row_matches(row.into_iter(), "update"));
    }
}
