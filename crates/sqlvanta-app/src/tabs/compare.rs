//! Schema and data comparison between two MySQL / MariaDB databases.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use egui::RichText;
use sqlvanta_core::backup;
use sqlvanta_core::compare::data::{DataApplyOptions, DataApplyReport};
use sqlvanta_core::compare::schema::{ApplyReport, SyncOptions};
use sqlvanta_core::compare::{
    compare_schemas, compare_table, DataCompareOptions, DataDiff, DiffItem, DiffStatus, SchemaCompareOptions, SchemaDiff,
};
use sqlvanta_core::db::CancelToken;
use uuid::Uuid;

use super::backup::is_system_schema;
use super::{Action, AppCtx, ServerHandle, TabView};
use crate::runtime::{self, Task};
use crate::theme;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Sub {
    Schema,
    Data,
}

#[derive(Clone)]
struct Endpoint {
    server: Uuid,
    db: String,
}

type DataResults = Vec<(String, Result<DataDiff, String>)>;
type DbListTask = Task<Result<Vec<String>, String>>;
type DataProgress = Arc<Mutex<(usize, usize, String)>>;
type DataApplyOut = Vec<(String, Result<DataApplyReport, String>)>;

struct DataRun {
    task: Task<DataResults>,
    progress: DataProgress,
    cancel: CancelToken,
}

pub struct CompareTab {
    server: ServerHandle,
    database: Option<String>,
    sub: Sub,
    source: Endpoint,
    target: Endpoint,

    dbs: HashMap<Uuid, Vec<String>>,
    db_loading: Vec<(Uuid, DbListTask)>,
    error: Option<String>,

    // Schema
    schema_opts: SchemaCompareOptions,
    schema_task: Task<Result<SchemaDiff, String>>,
    diff: Option<SchemaDiff>,
    checked: Vec<bool>,
    include_drops: bool,
    script: String,
    script_key: Option<(Vec<bool>, bool)>,
    confirm_apply: bool,
    apply_task: Task<Result<ApplyReport, String>>,
    apply_report: Option<Result<ApplyReport, String>>,
    refresh_pending: bool,

    // Data
    tables: Vec<(String, bool)>,
    tables_task: Task<Result<Vec<String>, String>>,
    key_cols: String,
    data_run: Option<DataRun>,
    data_results: DataResults,
    selected_result: Option<usize>,
    data_apply_opts: DataApplyOptions,
    confirm_data_apply: bool,
    data_apply_task: Task<DataApplyOut>,
    data_apply_out: DataApplyOut,
}

impl CompareTab {
    pub fn new(server: ServerHandle, database: Option<String>) -> Self {
        let ep = Endpoint { server: server.id, db: database.clone().unwrap_or_default() };
        Self {
            server,
            database,
            sub: Sub::Schema,
            source: ep.clone(),
            target: Endpoint { server: ep.server, db: String::new() },
            dbs: HashMap::new(),
            db_loading: Vec::new(),
            error: None,
            schema_opts: SchemaCompareOptions::default(),
            schema_task: Task::idle(),
            diff: None,
            checked: Vec::new(),
            include_drops: false,
            script: String::new(),
            script_key: None,
            confirm_apply: false,
            apply_task: Task::idle(),
            apply_report: None,
            refresh_pending: false,
            tables: Vec::new(),
            tables_task: Task::idle(),
            key_cols: String::new(),
            data_run: None,
            data_results: Vec::new(),
            selected_result: None,
            data_apply_opts: DataApplyOptions::default(),
            confirm_data_apply: false,
            data_apply_task: Task::idle(),
            data_apply_out: Vec::new(),
        }
    }

    fn handle<'a>(&self, ctx: &'a AppCtx, id: Uuid) -> Option<&'a ServerHandle> {
        ctx.servers.get(&id)
    }

    fn ensure_dbs(&mut self, egui_ctx: &egui::Context, ctx: &AppCtx) {
        for id in [self.source.server, self.target.server] {
            if self.dbs.contains_key(&id) || self.db_loading.iter().any(|(i, _)| *i == id) {
                continue;
            }
            let Some(h) = self.handle(ctx, id) else { continue };
            let sess = h.session.clone();
            self.db_loading.push((
                id,
                runtime::spawn(egui_ctx, async move {
                    let mut c = sess.conn().await.map_err(|e| e.to_string())?;
                    let l = c.list_databases().await.map_err(|e| e.to_string())?;
                    Ok(l.into_iter().map(|d| d.name).filter(|n| !is_system_schema(n)).collect())
                }),
            ));
        }
    }

    fn poll(&mut self) {
        let mut done = Vec::new();
        for (id, t) in &mut self.db_loading {
            if let Some(r) = t.take() {
                done.push((*id, r));
            }
        }
        self.db_loading.retain(|(_, t)| t.is_running());
        for (id, r) in done {
            match r {
                Ok(l) => {
                    self.dbs.insert(id, l);
                }
                Err(e) => {
                    self.dbs.insert(id, Vec::new());
                    self.error = Some(e);
                }
            }
        }
        if let Some(r) = self.schema_task.take() {
            match r {
                Ok(d) => {
                    self.checked = default_selection(&d, self.include_drops);
                    self.diff = Some(d);
                    self.script_key = None;
                    self.apply_report = None;
                    self.error = None;
                }
                Err(e) => self.error = Some(e),
            }
        }
        if let Some(r) = self.apply_task.take() {
            self.apply_report = Some(r);
            self.refresh_pending = true;
        }
        if let Some(r) = self.tables_task.take() {
            match r {
                Ok(t) => self.tables = t.into_iter().map(|n| (n, true)).collect(),
                Err(e) => self.error = Some(e),
            }
        }
        if let Some(run) = &mut self.data_run {
            if let Some(r) = run.task.take() {
                self.data_results = r;
                self.selected_result = if self.data_results.is_empty() { None } else { Some(0) };
                self.data_run = None;
            }
        }
        if let Some(r) = self.data_apply_task.take() {
            self.data_apply_out = r;
        }
    }

    fn sessions(&self, ctx: &AppCtx) -> Option<(Arc<sqlvanta_core::engine::Session>, Arc<sqlvanta_core::engine::Session>)> {
        Some((self.handle(ctx, self.source.server)?.session.clone(), self.handle(ctx, self.target.server)?.session.clone()))
    }

    fn target_read_only(&self, ctx: &AppCtx) -> bool {
        self.handle(ctx, self.target.server).map(|h| h.session.profile().read_only).unwrap_or(true)
    }

    fn endpoints_ui(&mut self, ui: &mut egui::Ui, ctx: &AppCtx) {
        let mut servers: Vec<(Uuid, String)> = ctx
            .servers
            .values()
            .filter(|s| s.session.as_mysql().is_some() && s.session.capabilities().schema_compare)
            .map(|s| (s.id, s.name.clone()))
            .collect();
        servers.sort_by(|a, b| a.1.cmp(&b.1));
        let dbs = &self.dbs;
        let pick = |ui: &mut egui::Ui, salt: &str, label: &str, ep: &mut Endpoint| {
            ui.label(label);
            let name = servers.iter().find(|s| s.0 == ep.server).map(|s| s.1.clone()).unwrap_or_else(|| "(not connected)".into());
            egui::ComboBox::from_id_salt((salt, "srv")).selected_text(name).show_ui(ui, |ui| {
                for (id, n) in &servers {
                    if ui.selectable_value(&mut ep.server, *id, n).changed() {
                        ep.db.clear();
                    }
                }
            });
            let text = if ep.db.is_empty() { "Choose database…".to_string() } else { ep.db.clone() };
            egui::ComboBox::from_id_salt((salt, "db")).selected_text(text).show_ui(ui, |ui| {
                for d in dbs.get(&ep.server).map(|v| v.as_slice()).unwrap_or(&[]) {
                    ui.selectable_value(&mut ep.db, d.clone(), d);
                }
            });
        };
        ui.horizontal(|ui| {
            pick(ui, "cmp_src", "Source", &mut self.source);
            if ui.button("⬌").on_hover_text("Swap source and target").clicked() {
                std::mem::swap(&mut self.source, &mut self.target);
            }
            pick(ui, "cmp_dst", "Target", &mut self.target);
        });
        if servers.is_empty() {
            ui.colored_label(theme::WARNING, "Comparison needs a connected MySQL or MariaDB server.");
        }
    }

    fn can_run(&self) -> bool {
        !self.source.db.is_empty()
            && !self.target.db.is_empty()
            && !(self.source.server == self.target.server && self.source.db == self.target.db)
    }

    // ---------------------------------------------------------------- schema

    fn run_schema(&mut self, egui_ctx: &egui::Context, ctx: &AppCtx) {
        let Some((s, t)) = self.sessions(ctx) else {
            self.error = Some("Both servers must be connected".into());
            return;
        };
        let (sdb, tdb, opts) = (self.source.db.clone(), self.target.db.clone(), self.schema_opts);
        self.error = None;
        self.schema_task = runtime::spawn(egui_ctx, async move {
            let sm = backup::mysql_session(&s).map_err(|e| e.to_string())?;
            let tm = backup::mysql_session(&t).map_err(|e| e.to_string())?;
            compare_schemas(sm, &sdb, tm, &tdb, &opts).await.map_err(|e| e.to_string())
        });
    }

    fn schema_ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        let egui_ctx = ui.ctx().clone();
        let running = self.schema_task.is_running();
        ui.horizontal_wrapped(|ui| {
            let o = &mut self.schema_opts;
            ui.checkbox(&mut o.tables, "Tables");
            ui.checkbox(&mut o.views, "Views");
            ui.checkbox(&mut o.routines, "Routines");
            ui.checkbox(&mut o.triggers, "Triggers");
            ui.checkbox(&mut o.events, "Events");
        });
        ui.horizontal(|ui| {
            if ui.add_enabled(self.can_run() && !running, egui::Button::new("⬌ Compare schema")).clicked() {
                self.run_schema(&egui_ctx, ctx);
            }
            if running {
                ui.spinner();
            }
        });
        if let Some(e) = &self.error {
            ui.colored_label(theme::DANGER, e);
        }
        let Some(diff) = self.diff.clone() else { return };

        ui.separator();
        let c = diff.counts();
        ui.label(format!(
            "{} only in source · {} different · {} only in target · {} identical",
            c.only_in_source, c.different, c.only_in_target, c.same
        ));
        for w in &diff.warnings {
            ui.label(RichText::new(w).color(theme::WARNING));
        }
        if diff.is_identical() {
            ui.colored_label(theme::SUCCESS, "The schemas are identical.");
            return;
        }
        ui.horizontal(|ui| {
            if ui.checkbox(&mut self.include_drops, "Include DROPs of objects only in the target").changed() {
                for (i, it) in diff.items.iter().enumerate() {
                    if it.destructive {
                        self.checked[i] = self.include_drops && it.status != DiffStatus::Same;
                    }
                }
            }
            if ui.small_button("Select all").clicked() {
                self.checked = default_selection(&diff, true);
            }
            if ui.small_button("Select none").clicked() {
                self.checked.iter_mut().for_each(|c| *c = false);
            }
        });

        let height = (ui.available_height() * 0.5).max(160.0);
        egui::ScrollArea::vertical().id_salt("cmp_items").max_height(height).show(ui, |ui| {
            for (status, title, colour) in [
                (DiffStatus::OnlyInSource, "Missing in target (will be created)", theme::SUCCESS),
                (DiffStatus::Different, "Different (will be altered)", theme::WARNING),
                (DiffStatus::OnlyInTarget, "Only in target (dropped when DROPs are included)", theme::DANGER),
            ] {
                let idx = group_indices(&diff, status);
                if idx.is_empty() {
                    continue;
                }
                ui.label(RichText::new(format!("{title} — {}", idx.len())).strong().color(colour));
                for i in idx {
                    let it = &diff.items[i];
                    ui.horizontal(|ui| {
                        ui.checkbox(&mut self.checked[i], "");
                        egui::CollapsingHeader::new(format!("{} {} — {}", it.kind.keyword(), it.name, it.summary))
                            .id_salt(("cmp_item", i))
                            .show(ui, |ui| {
                                for s in &it.statements {
                                    ui.add(egui::Label::new(RichText::new(s).monospace()).wrap());
                                }
                            });
                    });
                }
            }
        });

        // Script.
        let key = (self.checked.clone(), self.include_drops);
        if self.script_key.as_ref() != Some(&key) {
            let sel = selected_indices(&self.checked);
            self.script = diff.sync_script_for(Some(&sel), self.include_drops);
            self.script_key = Some(key);
        }
        ui.separator();
        ui.horizontal(|ui| {
            ui.label(RichText::new("Synchronisation script").strong());
            if ui.small_button("📋 Copy").clicked() {
                ui.ctx().copy_text(self.script.clone());
            }
            if ui.small_button("💾 Save…").clicked() {
                if let Some(p) = rfd::FileDialog::new().set_file_name("schema_sync.sql").add_filter("SQL", &["sql"]).save_file() {
                    match std::fs::write(&p, &self.script) {
                        Ok(()) => ctx.toasts.success(format!("Saved {}", p.display())),
                        Err(e) => ctx.toasts.error(format!("Cannot save: {e}")),
                    }
                }
            }
            if ui.small_button("🖹 Open in query tab").clicked() {
                ctx.push(Action::OpenQuery {
                    server: self.target.server,
                    database: Some(self.target.db.clone()),
                    sql: self.script.clone(),
                });
            }
        });
        egui::ScrollArea::vertical().id_salt("cmp_script").max_height(180.0).show(ui, |ui| {
            ui.add(egui::TextEdit::multiline(&mut self.script.as_str()).code_editor().desired_width(f32::INFINITY));
        });

        let n = selected_indices(&self.checked).len();
        let ro = self.target_read_only(ctx);
        ui.horizontal(|ui| {
            let busy = self.apply_task.is_running();
            let btn = egui::Button::new(RichText::new(format!("Apply {n} selected to target…")).color(theme::DANGER));
            if ui.add_enabled(n > 0 && !ro && !busy, btn).clicked() {
                self.confirm_apply = true;
            }
            if ro {
                ui.label(RichText::new("The target connection is read-only").color(theme::WARNING));
            }
            if busy {
                ui.spinner();
            }
        });
        match &self.apply_report {
            Some(Ok(r)) => {
                let colour = if r.failures.is_empty() { theme::SUCCESS } else { theme::WARNING };
                ui.colored_label(
                    colour,
                    format!(
                        "Applied {} objects, {} statements, {} failed{}",
                        r.items_applied,
                        r.statements_executed,
                        r.failures.len(),
                        if r.cancelled { " (cancelled)" } else { "" }
                    ),
                );
                for f in &r.failures {
                    ui.colored_label(theme::DANGER, format!("{} — {}", f.sql, f.error));
                }
            }
            Some(Err(e)) => {
                ui.colored_label(theme::DANGER, e);
            }
            None => {}
        }

        if self.confirm_apply {
            let tname = self.handle(ctx, self.target.server).map(|h| h.name.clone()).unwrap_or_default();
            let mut decision = None;
            egui::Modal::new(egui::Id::unique("cmp_apply")).show(&egui_ctx, |ui| {
                ui.heading("Apply schema changes?");
                ui.label(format!(
                    "{n} object change(s) will be executed on database '{}' of {tname}.{} This cannot be undone.",
                    self.target.db,
                    if self.include_drops { " DROP statements are included." } else { "" }
                ));
                ui.horizontal(|ui| {
                    if ui.button(RichText::new("Apply").color(theme::DANGER)).clicked() {
                        decision = Some(true);
                    }
                    if ui.button("Cancel").clicked() {
                        decision = Some(false);
                    }
                });
            });
            match decision {
                Some(true) => {
                    self.confirm_apply = false;
                    if let Some((_, t)) = self.sessions(ctx) {
                        let sel = selected_indices(&self.checked);
                        let opts = SyncOptions { include_drops: self.include_drops, stop_on_error: true };
                        self.apply_report = None;
                        self.apply_task = runtime::spawn(&egui_ctx, async move {
                            let tm = backup::mysql_session(&t).map_err(|e| e.to_string())?;
                            diff.apply(tm, Some(&sel), opts, &CancelToken::new()).await.map_err(|e| e.to_string())
                        });
                    }
                }
                Some(false) => self.confirm_apply = false,
                None => {}
            }
        }
    }

    // ------------------------------------------------------------------ data

    fn load_tables(&mut self, egui_ctx: &egui::Context, ctx: &AppCtx) {
        let Some((s, t)) = self.sessions(ctx) else { return };
        let (sdb, tdb) = (self.source.db.clone(), self.target.db.clone());
        self.tables_task = runtime::spawn(egui_ctx, async move {
            let mut a = s.conn().await.map_err(|e| e.to_string())?;
            let mut b = t.conn().await.map_err(|e| e.to_string())?;
            let ta = a.list_objects(&sdb).await.map_err(|e| e.to_string())?;
            let tb = b.list_objects(&tdb).await.map_err(|e| e.to_string())?;
            Ok(common_tables(
                &ta.tables.into_iter().map(|t| t.name).collect::<Vec<_>>(),
                &tb.tables.into_iter().map(|t| t.name).collect::<Vec<_>>(),
            ))
        });
    }

    fn run_data(&mut self, egui_ctx: &egui::Context, ctx: &AppCtx) {
        let Some((s, t)) = self.sessions(ctx) else { return };
        let names: Vec<String> = self.tables.iter().filter(|t| t.1).map(|t| t.0.clone()).collect();
        let (sdb, tdb) = (self.source.db.clone(), self.target.db.clone());
        let opts = DataCompareOptions { key_columns: parse_key_columns(&self.key_cols), ..Default::default() };
        let progress = Arc::new(Mutex::new((0usize, names.len(), String::new())));
        let cancel = CancelToken::new();
        let (p2, c2, rctx) = (progress.clone(), cancel.clone(), egui_ctx.clone());
        self.data_results.clear();
        self.data_apply_out.clear();
        let task = runtime::spawn(egui_ctx, async move {
            let mut out: DataResults = Vec::new();
            for (i, name) in names.iter().enumerate() {
                if c2.is_cancelled() {
                    break;
                }
                if let Ok(mut g) = p2.lock() {
                    *g = (i, names.len(), name.clone());
                }
                rctx.request_repaint();
                let r = async {
                    let sm = backup::mysql_session(&s).map_err(|e| e.to_string())?;
                    let tm = backup::mysql_session(&t).map_err(|e| e.to_string())?;
                    compare_table(sm, &sdb, tm, &tdb, name, &opts, &c2).await.map_err(|e| e.to_string())
                }
                .await;
                out.push((name.clone(), r));
            }
            out
        });
        self.data_run = Some(DataRun { task, progress, cancel });
    }

    fn data_ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        let egui_ctx = ui.ctx().clone();
        let running = self.data_run.is_some();
        ui.horizontal(|ui| {
            if ui.add_enabled(self.can_run() && !self.tables_task.is_running(), egui::Button::new("Load common tables")).clicked() {
                self.load_tables(&egui_ctx, ctx);
            }
            if self.tables_task.is_running() {
                ui.spinner();
            }
        });
        if let Some(e) = &self.error {
            ui.colored_label(theme::DANGER, e);
        }
        if !self.tables.is_empty() {
            ui.horizontal(|ui| {
                ui.label(format!("{} tables exist on both sides", self.tables.len()));
                if ui.small_button("All").clicked() {
                    self.tables.iter_mut().for_each(|t| t.1 = true);
                }
                if ui.small_button("None").clicked() {
                    self.tables.iter_mut().for_each(|t| t.1 = false);
                }
            });
            egui::ScrollArea::vertical().id_salt("cmp_tables").max_height(140.0).show(ui, |ui| {
                for (n, on) in &mut self.tables {
                    ui.checkbox(on, n.as_str());
                }
            });
            ui.horizontal(|ui| {
                ui.label("Key columns");
                ui.add(egui::TextEdit::singleline(&mut self.key_cols).hint_text("default: primary key").desired_width(220.0));
            });
            ui.horizontal(|ui| {
                let any = self.tables.iter().any(|t| t.1);
                if running {
                    if ui.button("Cancel").clicked() {
                        if let Some(r) = &self.data_run {
                            r.cancel.cancel();
                        }
                    }
                } else if ui.add_enabled(any, egui::Button::new("⬌ Compare data")).clicked() {
                    self.run_data(&egui_ctx, ctx);
                }
            });
        }
        if let Some(run) = &self.data_run {
            let (done, total, name) = run.progress.lock().map(|g| g.clone()).unwrap_or_default();
            let frac = if total > 0 { done as f32 / total as f32 } else { 0.0 };
            ui.add(egui::ProgressBar::new(frac).text(format!("{name} ({done}/{total})")));
            egui_ctx.request_repaint_after(std::time::Duration::from_millis(200));
        }
        if self.data_results.is_empty() {
            return;
        }
        ui.separator();
        egui::ScrollArea::vertical().id_salt("cmp_data_results").max_height(180.0).show(ui, |ui| {
            egui::Grid::new("cmp_data_grid").striped(true).num_columns(8).spacing([12.0, 4.0]).show(ui, |ui| {
                for h in ["Table", "Source rows", "Target rows", "Insert", "Update", "Delete", "Same", "Result"] {
                    ui.label(RichText::new(h).strong());
                }
                ui.end_row();
                for (i, (name, r)) in self.data_results.iter().enumerate() {
                    let sel = self.selected_result == Some(i);
                    if ui.selectable_label(sel, name).clicked() {
                        self.selected_result = Some(i);
                    }
                    match r {
                        Ok(d) => {
                            ui.label(d.source_rows.to_string());
                            ui.label(d.target_rows.to_string());
                            ui.label(d.inserts.to_string());
                            ui.label(d.updates.to_string());
                            ui.label(d.deletes.to_string());
                            ui.label(d.same.to_string());
                            if d.is_identical() {
                                ui.colored_label(theme::SUCCESS, "identical");
                            } else if d.truncated {
                                ui.colored_label(theme::WARNING, "differs (truncated)");
                            } else {
                                ui.colored_label(theme::WARNING, "differs");
                            }
                        }
                        Err(e) => {
                            for _ in 0..6 {
                                ui.label("");
                            }
                            ui.colored_label(theme::DANGER, e);
                        }
                    }
                    ui.end_row();
                }
            });
        });
        let diff = self.selected_result.and_then(|i| self.data_results.get(i)).and_then(|(_, r)| r.as_ref().ok()).cloned();
        if let Some(d) = &diff {
            if !d.skipped_columns.is_empty() {
                ui.label(RichText::new(format!("Skipped columns: {}", d.skipped_columns.join(", "))).color(theme::muted(ui)));
            }
            let script = d.script();
            ui.horizontal(|ui| {
                ui.label(RichText::new(format!("Script for {} (keys: {})", d.table, d.key_columns.join(", "))).strong());
                if ui.small_button("📋 Copy").clicked() {
                    ui.ctx().copy_text(script.clone());
                }
                if ui.small_button("💾 Save…").clicked() {
                    if let Some(p) = rfd::FileDialog::new().set_file_name(format!("{}_data_sync.sql", d.table)).save_file() {
                        match std::fs::write(&p, &script) {
                            Ok(()) => ctx.toasts.success(format!("Saved {}", p.display())),
                            Err(e) => ctx.toasts.error(format!("Cannot save: {e}")),
                        }
                    }
                }
                if ui.small_button("🖹 Open in query tab").clicked() {
                    ctx.push(Action::OpenQuery { server: self.target.server, database: Some(self.target.db.clone()), sql: script.clone() });
                }
            });
            egui::ScrollArea::vertical().id_salt("cmp_data_script").max_height(160.0).show(ui, |ui| {
                // Showing a huge script in a text widget is slow; cap the preview.
                let preview: String = script.chars().take(100_000).collect();
                ui.add(egui::TextEdit::multiline(&mut preview.as_str()).code_editor().desired_width(f32::INFINITY));
            });
        }

        ui.separator();
        ui.horizontal(|ui| {
            ui.checkbox(&mut self.data_apply_opts.transaction, "Run in one transaction");
            ui.checkbox(&mut self.data_apply_opts.include_deletes, "Include DELETEs");
            ui.checkbox(&mut self.data_apply_opts.stop_on_error, "Stop on error");
        });
        let changed = self.data_results.iter().filter(|(_, r)| matches!(r, Ok(d) if !d.is_identical() && !d.truncated)).count();
        let ro = self.target_read_only(ctx);
        ui.horizontal(|ui| {
            let busy = self.data_apply_task.is_running();
            let btn = egui::Button::new(RichText::new(format!("Apply {changed} table(s) to target…")).color(theme::DANGER));
            if ui.add_enabled(changed > 0 && !ro && !busy, btn).clicked() {
                self.confirm_data_apply = true;
            }
            if busy {
                ui.spinner();
            }
            if ro {
                ui.label(RichText::new("The target connection is read-only").color(theme::WARNING));
            }
        });
        for (name, r) in &self.data_apply_out {
            match r {
                Ok(r) => {
                    let ok = r.failures.is_empty() && !r.rolled_back;
                    ui.colored_label(
                        if ok { theme::SUCCESS } else { theme::WARNING },
                        format!(
                            "{name}: {} inserted, {} updated, {} deleted{}",
                            r.inserted,
                            r.updated,
                            r.deleted,
                            if r.rolled_back { " — rolled back" } else { "" }
                        ),
                    );
                    for (sql, e) in &r.failures {
                        ui.colored_label(theme::DANGER, format!("{sql} — {e}"));
                    }
                }
                Err(e) => {
                    ui.colored_label(theme::DANGER, format!("{name}: {e}"));
                }
            }
        }

        if self.confirm_data_apply {
            let tname = self.handle(ctx, self.target.server).map(|h| h.name.clone()).unwrap_or_default();
            let mut decision = None;
            egui::Modal::new(egui::Id::unique("cmp_data_apply")).show(&egui_ctx, |ui| {
                ui.heading("Apply data changes?");
                ui.label(format!(
                    "Rows in {changed} table(s) of database '{}' on {tname} will be inserted, updated{}. This cannot be undone.",
                    self.target.db,
                    if self.data_apply_opts.include_deletes { " and deleted" } else { "" }
                ));
                ui.horizontal(|ui| {
                    if ui.button(RichText::new("Apply").color(theme::DANGER)).clicked() {
                        decision = Some(true);
                    }
                    if ui.button("Cancel").clicked() {
                        decision = Some(false);
                    }
                });
            });
            match decision {
                Some(true) => {
                    self.confirm_data_apply = false;
                    if let Some((_, t)) = self.sessions(ctx) {
                        let diffs: Vec<(String, DataDiff)> = self
                            .data_results
                            .iter()
                            .filter_map(|(n, r)| {
                                r.as_ref().ok().filter(|d| !d.is_identical() && !d.truncated).map(|d| (n.clone(), d.clone()))
                            })
                            .collect();
                        let opts = self.data_apply_opts;
                        self.data_apply_out.clear();
                        self.data_apply_task = runtime::spawn(&egui_ctx, async move {
                            let mut out = Vec::new();
                            let cancel = CancelToken::new();
                            for (n, d) in diffs {
                                let r = match backup::mysql_session(&t) {
                                    Ok(tm) => d.apply(tm, opts, &cancel).await.map_err(|e| e.to_string()),
                                    Err(e) => Err(e.to_string()),
                                };
                                let stop = r.is_err() && opts.stop_on_error;
                                out.push((n, r));
                                if stop {
                                    break;
                                }
                            }
                            out
                        });
                    }
                }
                Some(false) => self.confirm_data_apply = false,
                None => {}
            }
        }
    }
}

// ------------------------------------------------------------------ helpers

/// Indices of the items with `status`, in item order.
pub fn group_indices(diff: &SchemaDiff, status: DiffStatus) -> Vec<usize> {
    diff.items.iter().enumerate().filter(|(_, i)| i.status == status).map(|(i, _)| i).collect()
}

fn default_checked(it: &DiffItem, include_drops: bool) -> bool {
    it.status != DiffStatus::Same && !it.statements.is_empty() && (include_drops || !it.destructive)
}

/// Which items start out ticked.
pub fn default_selection(diff: &SchemaDiff, include_drops: bool) -> Vec<bool> {
    diff.items.iter().map(|i| default_checked(i, include_drops)).collect()
}

pub fn selected_indices(checked: &[bool]) -> Vec<usize> {
    checked.iter().enumerate().filter(|(_, c)| **c).map(|(i, _)| i).collect()
}

/// `a, b` -> `Some(["a","b"])`; empty -> `None` (use the primary key).
pub fn parse_key_columns(text: &str) -> Option<Vec<String>> {
    let v: Vec<String> = text.split(',').map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect();
    if v.is_empty() {
        None
    } else {
        Some(v)
    }
}

/// Names present in both lists, in the order of `a`.
pub fn common_tables(a: &[String], b: &[String]) -> Vec<String> {
    a.iter().filter(|n| b.contains(n)).cloned().collect()
}

impl TabView for CompareTab {
    fn title(&self) -> String {
        match &self.database {
            Some(d) => format!("Compare · {d}"),
            None => "Compare".into(),
        }
    }
    fn icon(&self) -> crate::icons::Icon {
        crate::icons::Icon::DbSync
    }
    fn busy(&mut self) -> bool {
        self.data_run.as_mut().is_some_and(|r| r.task.working())
            || self.schema_task.working()
            || self.apply_task.working()
            || self.data_apply_task.working()
    }
    fn server(&self) -> Option<Uuid> {
        Some(self.server.id)
    }

    fn ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        if !self.server.session.capabilities().schema_compare || self.server.session.as_mysql().is_none() {
            ui.add_space(20.0);
            ui.label(RichText::new("Schema and data comparison is available for MySQL and MariaDB").color(theme::muted(ui)));
            return;
        }
        let egui_ctx = ui.ctx().clone();
        self.ensure_dbs(&egui_ctx, ctx);
        self.poll();
        if self.schema_task.is_running() || self.apply_task.is_running() || self.data_apply_task.is_running() {
            egui_ctx.request_repaint_after(std::time::Duration::from_millis(200));
        }
        if self.refresh_pending {
            self.refresh_pending = false;
            ctx.push(Action::Refresh { server: self.target.server, database: Some(self.target.db.clone()) });
        }
        self.endpoints_ui(ui, ctx);
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.sub, Sub::Schema, "Schema compare");
            ui.selectable_value(&mut self.sub, Sub::Data, "Data compare");
        });
        ui.separator();
        egui::ScrollArea::vertical().id_salt("cmp_main").auto_shrink([false, false]).show(ui, |ui| match self.sub {
            Sub::Schema => self.schema_ui(ui, ctx),
            Sub::Data => self.data_ui(ui, ctx),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlvanta_core::db::meta::ObjectKind;

    fn item(name: &str, status: DiffStatus, destructive: bool) -> DiffItem {
        DiffItem {
            kind: ObjectKind::Table,
            name: name.into(),
            status,
            statements: if status == DiffStatus::Same { vec![] } else { vec![format!("-- {name}")] },
            destructive,
            summary: String::new(),
        }
    }

    fn diff() -> SchemaDiff {
        SchemaDiff {
            source_db: "a".into(),
            target_db: "b".into(),
            items: vec![
                item("new", DiffStatus::OnlyInSource, false),
                item("same", DiffStatus::Same, false),
                item("old", DiffStatus::OnlyInTarget, true),
                item("chg", DiffStatus::Different, false),
            ],
            warnings: vec![],
        }
    }

    #[test]
    fn default_selection_skips_drops_and_same() {
        let d = diff();
        assert_eq!(default_selection(&d, false), vec![true, false, false, true]);
        assert_eq!(default_selection(&d, true), vec![true, false, true, true]);
    }

    #[test]
    fn groups_by_status() {
        let d = diff();
        assert_eq!(group_indices(&d, DiffStatus::Different), vec![3]);
        assert_eq!(group_indices(&d, DiffStatus::OnlyInTarget), vec![2]);
        assert_eq!(selected_indices(&[true, false, true]), vec![0, 2]);
    }

    #[test]
    fn parses_keys_and_common_tables() {
        assert_eq!(parse_key_columns(" a , b,"), Some(vec!["a".into(), "b".into()]));
        assert_eq!(parse_key_columns("  "), None);
        let a = vec!["x".to_string(), "y".into(), "z".into()];
        let b = vec!["z".to_string(), "x".into()];
        assert_eq!(common_tables(&a, &b), vec!["x", "z"]);
    }
}
