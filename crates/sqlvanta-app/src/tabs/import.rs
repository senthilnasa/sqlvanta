//! Import of CSV / JSON files into a table.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use egui::RichText;
use egui_extras::{Column, TableBuilder};
use sqlvanta_core::db::CancelToken;
use sqlvanta_core::io::import::{
    self, ColumnMap, ImportFormat, ImportMode, ImportOptions, ImportPreview, ImportProgress, ImportReport, SourceRef,
};
use sqlvanta_core::profile::EngineKind;
use uuid::Uuid;

use super::{Action, AppCtx, ServerHandle, TabView};
use crate::runtime::{self, Task};
use crate::theme;

const PREVIEW_ROWS: usize = 50;
const DELIMITERS: [(char, &str); 4] = [(',', "Comma  ,"), (';', "Semicolon  ;"), ('\t', "Tab"), ('|', "Pipe  |")];

struct Run {
    task: Task<Result<ImportReport, String>>,
    progress: Arc<Mutex<ImportProgress>>,
    cancel: CancelToken,
}

pub struct ImportTab {
    server: ServerHandle,
    database: String,
    table: String,

    file: String,
    opts: ImportOptions,
    null_token_on: bool,
    null_token: String,

    target_cols: Vec<String>,
    cols_task: Task<Result<Vec<String>, String>>,
    cols_loaded: bool,

    preview: Option<Result<ImportPreview, String>>,
    preview_task: Task<Result<ImportPreview, String>>,
    preview_key: Option<String>,
    /// Target column per source column (`None` = skip).
    mapping: Vec<Option<String>>,

    run: Option<Run>,
    report: Option<Result<ImportReport, String>>,
    confirm: bool,
    refresh: bool,
}

impl ImportTab {
    pub fn new(server: ServerHandle, database: String, table: String) -> Self {
        Self {
            server,
            database,
            table,
            file: String::new(),
            opts: ImportOptions::default(),
            null_token_on: true,
            null_token: "NULL".into(),
            target_cols: Vec::new(),
            cols_task: Task::idle(),
            cols_loaded: false,
            preview: None,
            preview_task: Task::idle(),
            preview_key: None,
            mapping: Vec::new(),
            run: None,
            report: None,
            confirm: false,
            refresh: false,
        }
    }

    fn effective_opts(&self) -> ImportOptions {
        let mut o = self.opts.clone();
        o.null_token = if self.null_token_on { Some(self.null_token.clone()) } else { None };
        o
    }

    fn set_file(&mut self, path: String) {
        if let Some(f) = ImportFormat::from_path(&path) {
            self.opts.format = f;
        }
        if path.to_ascii_lowercase().ends_with(".tsv") {
            self.opts.csv_delimiter = '\t';
        }
        self.file = path;
    }

    fn key(&self) -> String {
        let o = self.effective_opts();
        format!(
            "{}|{:?}|{:?}|{:?}|{}|{:?}|{}|{}",
            self.file, o.format, o.csv_delimiter, o.csv_quote, o.has_header, o.null_token, o.empty_as_null, o.skip_rows
        )
    }

    fn load_preview(&mut self, ctx: &egui::Context) {
        let opts = self.effective_opts();
        let path = self.file.trim().to_string();
        self.preview_key = Some(self.key());
        if path.is_empty() {
            self.preview = None;
            return;
        }
        self.preview_task = runtime::spawn(ctx, async move {
            let f = std::fs::File::open(&path).map_err(|e| format!("Cannot open {path}: {e}"))?;
            import::preview(f, &opts, PREVIEW_ROWS).map_err(|e| e.to_string())
        });
    }

    fn poll(&mut self) {
        if let Some(r) = self.cols_task.take() {
            self.target_cols = r.unwrap_or_default();
            self.automap();
        }
        if let Some(r) = self.preview_task.take() {
            if let Ok(p) = &r {
                // Keep the user's choices when only the rows changed.
                let by_position = !self.opts.has_header && self.opts.format == ImportFormat::Csv;
                if self.mapping.len() != p.columns.len() {
                    self.mapping = auto_mapping(&p.columns, &self.target_cols, by_position);
                }
            }
            self.preview = Some(r);
        }
        if let Some(run) = &mut self.run {
            if let Some(r) = run.task.take() {
                self.report = Some(r);
                self.run = None;
                self.refresh = true;
            }
        }
    }

    fn automap(&mut self) {
        if let Some(Ok(p)) = &self.preview {
            let by_position = !self.opts.has_header && self.opts.format == ImportFormat::Csv;
            self.mapping = auto_mapping(&p.columns, &self.target_cols, by_position);
        }
    }

    fn start(&mut self, ctx: &egui::Context) {
        let Some(Ok(p)) = &self.preview else { return };
        let use_names = self.opts.has_header || self.opts.format == ImportFormat::Json;
        let map = build_mapping(&p.columns, &self.mapping, use_names);
        let mut opts = self.effective_opts();
        opts.mapping = Some(map);
        let path = PathBuf::from(self.file.trim());
        let (db, table) = (self.database.clone(), self.table.clone());
        let sess = self.server.session.clone();
        let progress = Arc::new(Mutex::new(ImportProgress { rows_read: 0, rows_affected: 0, rows_failed: 0 }));
        let cancel = CancelToken::new();
        let (p2, c2, rctx) = (progress.clone(), cancel.clone(), ctx.clone());
        self.report = None;
        let task = runtime::spawn(ctx, async move {
            let file = std::fs::File::open(&path).map_err(|e| format!("Cannot open {}: {e}", path.display()))?;
            let mut conn = sess.dedicated(0).await.map_err(|e| e.to_string())?;
            let c = conn.as_mysql().map_err(|e| e.to_string())?;
            let mut cb = move |p: ImportProgress| {
                if let Ok(mut g) = p2.lock() {
                    *g = p;
                }
                rctx.request_repaint();
            };
            import::import(c, &db, &table, file, &opts, &mut cb, &c2).await.map_err(|e| e.to_string())
        });
        self.run = Some(Run { task, progress, cancel });
    }

    fn options_ui(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label("File");
            ui.add(egui::TextEdit::singleline(&mut self.file).desired_width(ui.available_width() - 100.0));
            if ui.button("Browse…").clicked() {
                if let Some(p) =
                    rfd::FileDialog::new().add_filter("CSV / JSON", &["csv", "tsv", "txt", "json", "jsonl", "ndjson"]).pick_file()
                {
                    self.set_file(p.display().to_string());
                }
            }
        });
        let o = &mut self.opts;
        egui::Grid::new("imp_opts").num_columns(4).spacing([14.0, 6.0]).show(ui, |ui| {
            ui.label("Format");
            egui::ComboBox::from_id_salt("imp_fmt").selected_text(if o.format == ImportFormat::Csv { "CSV" } else { "JSON" }).show_ui(
                ui,
                |ui| {
                    ui.selectable_value(&mut o.format, ImportFormat::Csv, "CSV");
                    ui.selectable_value(&mut o.format, ImportFormat::Json, "JSON");
                },
            );
            ui.label("Mode");
            egui::ComboBox::from_id_salt("imp_mode").selected_text(o.mode.label()).show_ui(ui, |ui| {
                for m in ImportMode::ALL {
                    ui.selectable_value(&mut o.mode, m, m.label());
                }
            });
            ui.end_row();

            if o.format == ImportFormat::Csv {
                ui.label("Delimiter");
                let cur = DELIMITERS.iter().find(|d| d.0 == o.csv_delimiter).map(|d| d.1).unwrap_or("Custom");
                egui::ComboBox::from_id_salt("imp_delim").selected_text(cur).show_ui(ui, |ui| {
                    for (c, l) in DELIMITERS {
                        ui.selectable_value(&mut o.csv_delimiter, c, l);
                    }
                });
                ui.label("Quote");
                egui::ComboBox::from_id_salt("imp_quote").selected_text(o.csv_quote.to_string()).show_ui(ui, |ui| {
                    ui.selectable_value(&mut o.csv_quote, '"', "\"");
                    ui.selectable_value(&mut o.csv_quote, '\'', "'");
                });
                ui.end_row();
                ui.label("Header row");
                ui.checkbox(&mut o.has_header, "first row has column names");
                ui.label("Skip rows");
                ui.add(egui::DragValue::new(&mut o.skip_rows).range(0..=1_000_000));
                ui.end_row();
            }
            ui.label("NULL token");
            ui.horizontal(|ui| {
                ui.checkbox(&mut self.null_token_on, "");
                ui.add_enabled(self.null_token_on, egui::TextEdit::singleline(&mut self.null_token).desired_width(70.0));
            });
            ui.label("Empty as NULL");
            ui.checkbox(&mut o.empty_as_null, "");
            ui.end_row();
            ui.label("Batch size");
            ui.add(egui::DragValue::new(&mut o.batch_size).range(1..=10_000));
            ui.label("Max errors kept");
            ui.add(egui::DragValue::new(&mut o.max_errors).range(1..=10_000));
            ui.end_row();
        });
        ui.horizontal_wrapped(|ui| {
            ui.checkbox(&mut o.transaction, "Single transaction (all or nothing)");
            ui.add_enabled(!o.transaction, egui::Checkbox::new(&mut o.stop_on_error, "Stop on first error"));
            ui.checkbox(&mut o.disable_fk_checks, "Disable foreign key checks");
        });
    }

    fn mapping_ui(&mut self, ui: &mut egui::Ui) {
        let Some(Ok(p)) = &self.preview else { return };
        ui.label(RichText::new("Column mapping").strong());
        egui::ScrollArea::vertical().id_salt("imp_map").max_height(180.0).show(ui, |ui| {
            egui::Grid::new("imp_map_grid").striped(true).num_columns(3).spacing([14.0, 4.0]).show(ui, |ui| {
                for (i, src) in p.columns.iter().enumerate() {
                    ui.label(src);
                    ui.label("➡");
                    let Some(slot) = self.mapping.get_mut(i) else { continue };
                    let text = slot.clone().unwrap_or_else(|| "(skip)".into());
                    egui::ComboBox::from_id_salt(("imp_col", i)).selected_text(text).show_ui(ui, |ui| {
                        ui.selectable_value(slot, None, "(skip)");
                        for t in &self.target_cols {
                            ui.selectable_value(slot, Some(t.clone()), t);
                        }
                    });
                    ui.end_row();
                }
            });
        });
        if ui.small_button("Reset mapping").clicked() {
            self.automap();
        }
    }

    fn preview_ui(&mut self, ui: &mut egui::Ui) {
        match &self.preview {
            Some(Err(e)) => {
                ui.colored_label(theme::DANGER, e);
            }
            Some(Ok(p)) => {
                ui.label(RichText::new(format!("Preview (first {} rows)", p.rows.len())).strong());
                if p.columns.is_empty() {
                    return;
                }
                let h = 22.0;
                TableBuilder::new(ui)
                    .id_salt("imp_preview")
                    .striped(true)
                    .max_scroll_height(200.0)
                    .columns(Column::auto().at_least(60.0).clip(true), p.columns.len())
                    .header(h, |mut row| {
                        for c in &p.columns {
                            row.col(|ui| {
                                ui.strong(c);
                            });
                        }
                    })
                    .body(|body| {
                        body.rows(h, p.rows.len(), |mut row| {
                            let r = &p.rows[row.index()];
                            for i in 0..p.columns.len() {
                                row.col(|ui| match r.get(i) {
                                    Some(Some(v)) => {
                                        ui.label(v);
                                    }
                                    _ => {
                                        ui.label(RichText::new("NULL").italics().color(theme::muted(ui)));
                                    }
                                });
                            }
                        });
                    });
            }
            None => {}
        }
    }

    fn report_ui(&mut self, ui: &mut egui::Ui) {
        if let Some(run) = &self.run {
            let p = run.progress.lock().map(|g| *g).unwrap_or(ImportProgress { rows_read: 0, rows_affected: 0, rows_failed: 0 });
            ui.add(egui::ProgressBar::new(0.0).animate(true));
            ui.label(format!("{} rows read · {} affected · {} failed", p.rows_read, p.rows_affected, p.rows_failed));
        }
        match &self.report {
            Some(Ok(r)) => {
                let colour = if r.ok() { theme::SUCCESS } else { theme::WARNING };
                let state = if r.cancelled {
                    " (cancelled)"
                } else if r.rolled_back {
                    " (rolled back)"
                } else if r.aborted {
                    " (stopped at the first error)"
                } else {
                    ""
                };
                ui.colored_label(
                    colour,
                    format!("{} rows read, {} affected, {} failed{state}", r.rows_read, r.rows_affected, r.rows_failed),
                );
                if !r.ignored_columns.is_empty() {
                    ui.label(RichText::new(format!("Ignored columns: {}", r.ignored_columns.join(", "))).color(theme::muted(ui)));
                }
                if !r.errors.is_empty() {
                    egui::ScrollArea::vertical().id_salt("imp_errors").max_height(200.0).show(ui, |ui| {
                        egui::Grid::new("imp_err_grid").striped(true).num_columns(2).show(ui, |ui| {
                            ui.label(RichText::new("Row").strong());
                            ui.label(RichText::new("Error").strong());
                            ui.end_row();
                            for e in &r.errors {
                                ui.label(e.row.to_string());
                                ui.colored_label(theme::DANGER, &e.message);
                                ui.end_row();
                            }
                        });
                    });
                }
            }
            Some(Err(e)) => {
                ui.colored_label(theme::DANGER, e);
            }
            None => {}
        }
    }
}

/// Pick a target column for every source column: by name (case-insensitive),
/// otherwise by position when `by_position` (headerless CSV).
pub fn auto_mapping(source: &[String], target: &[String], by_position: bool) -> Vec<Option<String>> {
    source
        .iter()
        .enumerate()
        .map(|(i, s)| {
            if by_position {
                return target.get(i).cloned();
            }
            target.iter().find(|t| t.eq_ignore_ascii_case(s.trim())).cloned()
        })
        .collect()
}

/// Turn the UI choices into the core column map (skipped columns omitted).
pub fn build_mapping(source: &[String], choices: &[Option<String>], use_names: bool) -> Vec<ColumnMap> {
    source
        .iter()
        .enumerate()
        .filter_map(|(i, s)| {
            let target = choices.get(i)?.clone()?;
            let source = if use_names { SourceRef::Name(s.clone()) } else { SourceRef::Index(i) };
            Some(ColumnMap { source, target })
        })
        .collect()
}

impl TabView for ImportTab {
    fn title(&self) -> String {
        format!("Import · {}", self.table)
    }
    fn icon(&self) -> crate::icons::Icon {
        crate::icons::Icon::DbImport
    }
    fn busy(&mut self) -> bool {
        self.run.as_mut().is_some_and(|r| r.task.working())
    }
    fn server(&self) -> Option<Uuid> {
        Some(self.server.id)
    }

    fn ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        if self.server.session.kind() != EngineKind::MySql {
            ui.add_space(20.0);
            ui.label(
                RichText::new(format!(
                    "Import is available for MySQL and MariaDB tables; {} is not supported yet.",
                    self.server.session.kind().label()
                ))
                .color(theme::muted(ui)),
            );
            return;
        }
        let egui_ctx = ui.ctx().clone();
        if !self.cols_loaded {
            self.cols_loaded = true;
            let (sess, db, table) = (self.server.session.clone(), self.database.clone(), self.table.clone());
            self.cols_task = runtime::spawn(&egui_ctx, async move {
                let mut c = sess.conn().await.map_err(|e| e.to_string())?;
                let cols = c.columns(&db, &table).await.map_err(|e| e.to_string())?;
                Ok(cols.into_iter().map(|c| c.name).collect())
            });
        }
        self.poll();
        if self.refresh {
            self.refresh = false;
            ctx.push(Action::Refresh { server: self.server.id, database: Some(self.database.clone()) });
        }
        if self.run.is_some() {
            egui_ctx.request_repaint_after(std::time::Duration::from_millis(200));
        }

        ui.heading(format!("Import into {}.{}", self.database, self.table));
        let read_only = self.server.session.profile().read_only;
        if read_only {
            ui.colored_label(theme::WARNING, "This connection is read-only; importing is disabled.");
        }
        let busy = self.run.is_some();
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            ui.add_enabled_ui(!busy, |ui| self.options_ui(ui));
            if !self.file.trim().is_empty() && self.preview_key.as_deref() != Some(self.key().as_str()) && !self.preview_task.is_running() {
                self.load_preview(&egui_ctx);
            }
            ui.separator();
            self.preview_ui(ui);
            ui.add_space(6.0);
            ui.add_enabled_ui(!busy, |ui| self.mapping_ui(ui));
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if busy {
                    if ui.button("Cancel").clicked() {
                        if let Some(r) = &self.run {
                            r.cancel.cancel();
                        }
                    }
                } else {
                    let mapped = self.mapping.iter().any(|m| m.is_some());
                    let ready = matches!(&self.preview, Some(Ok(_))) && mapped && !read_only;
                    if ui.add_enabled(ready, egui::Button::new("⬇ Start import")).clicked() {
                        if self.opts.mode == ImportMode::Replace {
                            self.confirm = true;
                        } else {
                            self.start(&egui_ctx);
                        }
                    }
                }
            });
            ui.add_space(6.0);
            self.report_ui(ui);
        });

        if self.confirm {
            let mut decision = None;
            egui::Modal::new(egui::Id::unique("imp_confirm")).show(&egui_ctx, |ui| {
                ui.heading("Replace existing rows?");
                ui.label(format!(
                    "Rows in {}.{} with the same key as an imported row will be deleted and re-inserted.",
                    self.database, self.table
                ));
                ui.horizontal(|ui| {
                    if ui.button(RichText::new("Import").color(theme::DANGER)).clicked() {
                        decision = Some(true);
                    }
                    if ui.button("Cancel").clicked() {
                        decision = Some(false);
                    }
                });
            });
            match decision {
                Some(true) => {
                    self.confirm = false;
                    self.start(&egui_ctx);
                }
                Some(false) => self.confirm = false,
                None => {}
            }
        }
    }

    fn dirty(&self) -> bool {
        self.run.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn maps_by_name_case_insensitively() {
        let m = auto_mapping(&s(&["ID", "Name", "extra"]), &s(&["id", "name", "age"]), false);
        assert_eq!(m, vec![Some("id".into()), Some("name".into()), None]);
    }

    #[test]
    fn maps_by_position_without_header() {
        let m = auto_mapping(&s(&["column1", "column2", "column3"]), &s(&["a", "b"]), true);
        assert_eq!(m, vec![Some("a".into()), Some("b".into()), None]);
    }

    #[test]
    fn builds_core_mapping_skipping_columns() {
        let src = s(&["x", "y", "z"]);
        let choices = vec![Some("a".to_string()), None, Some("c".to_string())];
        let by_name = build_mapping(&src, &choices, true);
        assert_eq!(by_name.len(), 2);
        assert_eq!(by_name[1], ColumnMap { source: SourceRef::Name("z".into()), target: "c".into() });
        let by_index = build_mapping(&src, &choices, false);
        assert_eq!(by_index[1].source, SourceRef::Index(2));
    }
}
