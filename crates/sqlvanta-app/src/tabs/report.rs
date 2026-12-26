//! The query part of the "SQL scheduler and reporting" tool: the queries,
//! what goes into the mail, and "Execute & test". The job around it (name,
//! schedule, mail, log) is edited in [`super::schedules`].

use crate::i18n::tr;
use std::path::Path;
use std::sync::Arc;

use egui::RichText;
use sqlvanta_core::db::{CancelToken, ExecOptions, StatementOutcome};
use sqlvanta_core::engine::Session;
use sqlvanta_core::jobs::{self, QueryTask};

use super::AppCtx;
use crate::runtime::{self, Task};
use crate::theme;

const SHOWN_ROWS: usize = 50;

#[derive(Default)]
pub struct TestState {
    task: Task<Result<Vec<StatementOutcome>, String>>,
    result: Option<Result<Vec<StatementOutcome>, String>>,
    cancel: CancelToken,
}

impl TestState {
    fn start(&mut self, egui: &egui::Context, t: &QueryTask, open: Option<Arc<Session>>, data_dir: &Path, stop_on_error: bool) {
        let t = t.clone();
        let dir = data_dir.to_path_buf();
        self.cancel = CancelToken::new();
        let cancel = self.cancel.clone();
        self.result = None;
        self.task = runtime::spawn(egui, async move {
            let e = |e: sqlvanta_core::Error| e.to_string();
            let sql = match t.file.trim() {
                "" => t.sql.clone(),
                f => std::fs::read_to_string(f).map_err(|x| tr!("Cannot read {f}: {x}", f = f, x = x))?,
            };
            let session = match open {
                Some(s) => s,
                None => {
                    let r = jobs::resolve(&dir, &t.source).map_err(e)?;
                    let password = r.password.as_deref().map(String::as_str);
                    let ssh = r.ssh.as_deref().map(String::as_str);
                    Arc::new(Session::connect_with_ssh(r.profile, password, ssh).await.map_err(e)?)
                }
            };
            let mut conn = session.dedicated(0).await.map_err(e)?;
            if !t.source.database.trim().is_empty() {
                conn.use_database(&t.source.database).await.map_err(e)?;
            }
            let options = ExecOptions { row_limit: SHOWN_ROWS, stop_on_error, read_only: session.profile().read_only };
            Ok(conn.execute_script(&sql, &options, &cancel, |_, _| {}).await)
        });
    }
}

pub fn query_ui(ui: &mut egui::Ui, t: &mut QueryTask, state: &mut TestState, stop_on_error: bool, ctx: &AppCtx) {
    let mut from_file = !t.file.is_empty();
    ui.horizontal(|ui| {
        ui.label(RichText::new(tr("Queries")).strong());
        if ui.radio(!from_file, tr("Type them here")).clicked() {
            t.file.clear();
            from_file = false;
        }
        if ui.radio(from_file, tr("Read from a file")).clicked() && !from_file {
            if let Some(p) = rfd::FileDialog::new().add_filter("SQL", &["sql", "txt"]).pick_file() {
                t.file = p.display().to_string();
                from_file = true;
            }
        }
    });
    if from_file {
        ui.add(egui::TextEdit::singleline(&mut t.file).desired_width(520.0));
    } else {
        ui.add(
            egui::TextEdit::multiline(&mut t.sql)
                .code_editor()
                .desired_rows(8)
                .desired_width(f32::INFINITY)
                .hint_text("SELECT …; separate several queries with ;"),
        );
    }
    ui.horizontal_wrapped(|ui| {
        ui.checkbox(&mut t.html, tr("Results in the mail as HTML"));
        ui.checkbox(&mut t.csv, tr("Attach results as CSV"));
        ui.checkbox(&mut t.include_query, tr("Include the query text"));
        ui.checkbox(&mut t.include_messages, tr("Include server messages"));
        ui.end_row();
        ui.label(tr("Rows per result"));
        ui.add(egui::DragValue::new(&mut t.row_limit).range(0..=1_000_000)).on_hover_text(tr("0 = all rows"));
    });
    ui.label(RichText::new(tr("For maintenance queries, set \"Send mail\" below to \"Only on error\".")).small().color(theme::muted(ui)));

    if let Some(r) = state.task.take() {
        state.result = Some(r);
    }
    ui.horizontal(|ui| {
        if state.task.is_running() {
            ui.spinner();
            if ui.button(tr("Stop")).clicked() {
                state.cancel.cancel();
            }
        } else {
            let ready = !t.source.connection.is_empty() && !(t.sql.trim().is_empty() && t.file.trim().is_empty());
            if ui.add_enabled(ready, egui::Button::new(tr("▶ Execute & test"))).clicked() {
                let open = ctx.servers.values().find(|s| s.name.eq_ignore_ascii_case(&t.source.connection)).map(|s| s.session.clone());
                state.start(ui.ctx(), t, open, ctx.data_dir, stop_on_error);
            }
            if state.result.is_some() && ui.button(tr("Clear")).clicked() {
                state.result = None;
            }
        }
    });
    match &state.result {
        Some(Ok(outcomes)) => results(ui, outcomes),
        Some(Err(e)) => {
            ui.colored_label(theme::danger(), e);
        }
        None => {}
    }
}

fn results(ui: &mut egui::Ui, outcomes: &[StatementOutcome]) {
    egui::ScrollArea::both().id_salt("report_test").max_height(220.0).auto_shrink([false, true]).show(ui, |ui| {
        for (i, o) in outcomes.iter().enumerate() {
            match &o.error {
                Some(e) => ui.colored_label(theme::danger(), tr!("Line {line}: {e}", line = o.line, e = e)),
                None => ui.colored_label(theme::success(), tr!("Line {line}: {summary}", line = o.line, summary = o.summary())),
            };
            for (n, rs) in o.result_sets.iter().enumerate() {
                egui::Grid::new(("report_rs", i, n)).striped(true).num_columns(rs.columns.len()).show(ui, |ui| {
                    for c in &rs.columns {
                        ui.label(RichText::new(&c.name).strong());
                    }
                    ui.end_row();
                    for row in &rs.rows {
                        for cell in row {
                            ui.label(cell.display().chars().take(80).collect::<String>());
                        }
                        ui.end_row();
                    }
                });
            }
        }
    });
}
