//! "Copy database / table to different host or database", between two
//! connections of the same engine.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use egui::RichText;
use sqlvanta_core::backup::{self, DumpObject};
use sqlvanta_core::copy::{self, CopyOptions, CopyProgress, CopyStats};
use sqlvanta_core::db::meta::ObjectKind;
use sqlvanta_core::db::CancelToken;
use sqlvanta_core::profile::EngineKind;
use uuid::Uuid;

use super::backup::{human_bytes, ObjectTree};
use super::{Action, AppCtx, ServerHandle, TabView};
use crate::runtime::{self, Task};
use crate::theme;

/// Database names of a server.
type Databases = Task<(Uuid, Result<Vec<String>, String>)>;

struct Running {
    task: Task<Result<CopyStats, String>>,
    progress: Arc<Mutex<Option<CopyProgress>>>,
    cancel: CancelToken,
}

pub struct CopyTab {
    source: ServerHandle,
    database: String,
    tree: ObjectTree,

    target: Option<Uuid>,
    target_db: String,
    target_dbs: Vec<String>,
    dbs_for: Option<Uuid>,
    dbs_task: Databases,

    opts: CopyOptions,
    confirm: bool,
    run: Option<Running>,
    result: Option<Result<CopyStats, String>>,
}

impl CopyTab {
    pub fn new(source: ServerHandle, database: String) -> Self {
        // An SQLite connection has one database: its file.
        let target_db = if source.session.kind() == EngineKind::Sqlite { "main".to_string() } else { String::new() };
        Self {
            target: Some(source.id),
            source,
            database,
            tree: ObjectTree::default(),
            target_db,
            target_dbs: Vec::new(),
            dbs_for: None,
            dbs_task: Task::idle(),
            opts: CopyOptions::default(),
            confirm: false,
            run: None,
            result: None,
        }
    }

    /// Preselect these tables (and nothing else).
    pub fn select_tables(&mut self, tables: Vec<String>) {
        self.tree.select(tables.into_iter().map(|name| DumpObject { kind: ObjectKind::Table, name }).collect());
    }

    fn start(&mut self, ctx: &egui::Context, target: ServerHandle) {
        let mut opts = self.opts.clone();
        opts.objects = self.tree.selection();
        let (source, db, to_db) = (self.source.session.clone(), self.database.clone(), self.target_db.trim().to_string());
        let progress = Arc::new(Mutex::new(None));
        let cancel = CancelToken::new();
        let (p2, c2, rctx) = (progress.clone(), cancel.clone(), ctx.clone());
        self.result = None;
        let task = runtime::spawn(ctx, async move {
            let mut report = move |p: CopyProgress| {
                if let Ok(mut g) = p2.lock() {
                    *g = Some(p);
                }
                rctx.request_repaint();
            };
            copy::copy_session(&source, &db, &target.session, &to_db, &opts, &mut report, &c2).await.map_err(|e| e.to_string())
        });
        self.run = Some(Running { task, progress, cancel });
    }

    fn poll(&mut self, ctx: &mut AppCtx, egui: &egui::Context) {
        self.tree.load(egui, &self.source, &self.database);
        if let Some(target) = self.target.filter(|t| self.dbs_for != Some(*t)) {
            if let Some(h) = ctx.server(target) {
                let session = h.session.clone();
                self.dbs_for = Some(target);
                self.target_dbs.clear();
                self.dbs_task = runtime::spawn(egui, async move {
                    let list = async {
                        let mut c = session.conn().await.map_err(|e| e.to_string())?;
                        let l = c.list_databases().await.map_err(|e| e.to_string())?;
                        let kind = session.kind();
                        Ok(l.into_iter().map(|d| d.name).filter(|n| !backup::is_system_database_for(kind, n)).collect())
                    }
                    .await;
                    (target, list)
                });
            }
        }
        if let Some((id, r)) = self.dbs_task.take() {
            if self.target == Some(id) {
                match r {
                    Ok(l) => self.target_dbs = l,
                    Err(e) => ctx.toasts.error(e),
                }
            }
        }
        if let Some(r) = self.run.as_mut().and_then(|run| run.task.take()) {
            self.run = None;
            if let (Ok(s), Some(server)) = (&r, self.target) {
                if !s.cancelled {
                    ctx.push(Action::Refresh { server, database: None });
                }
            }
            self.dbs_for = None;
            self.result = Some(r);
        }
    }

    /// Why the copy cannot start, if so.
    fn problem(&self, servers: &HashMap<Uuid, ServerHandle>) -> Option<String> {
        let Some(target) = self.target.and_then(|t| servers.get(&t)) else {
            return Some("Choose a connected target".into());
        };
        if target.session.profile().read_only {
            return Some(format!("{} is a read-only connection", target.name));
        }
        let db = self.target_db.trim();
        let oracle = self.source.session.kind() == EngineKind::Oracle;
        if db.is_empty() {
            return Some(format!("Type or pick the target {}", if oracle { "schema" } else { "database" }));
        }
        let same_name = match self.source.session.kind() {
            EngineKind::Postgres => db == self.database,
            // As the copy reads it: the exact name, or the unquoted one.
            EngineKind::Oracle => db == self.database || (!self.target_dbs.iter().any(|d| d == db) && db.to_uppercase() == self.database),
            _ => db.eq_ignore_ascii_case(&self.database),
        };
        if target.id == self.source.id && same_name {
            return Some(format!("Source and target are the same {}", if oracle { "schema" } else { "database" }));
        }
        if self.tree.selection().is_some_and(|s| s.is_empty()) {
            return Some("Select at least one object".into());
        }
        None
    }

    fn target_ui(&mut self, ui: &mut egui::Ui, servers: &HashMap<Uuid, ServerHandle>) {
        let kind = self.source.session.kind();
        let heading = if kind == EngineKind::Oracle { "Copy to host / schema" } else { "Copy to host / database" };
        ui.label(RichText::new(heading).strong());
        let mut names: Vec<&ServerHandle> = servers.values().filter(|s| s.session.kind() == kind).collect();
        names.sort_by_key(|s| s.name.to_lowercase());
        let current = self.target.and_then(|t| servers.get(&t)).map(|s| s.name.clone()).unwrap_or_else(|| "Choose…".into());
        let oracle = kind == EngineKind::Oracle;
        egui::Grid::new("copy_target").num_columns(2).spacing([10.0, 6.0]).show(ui, |ui| {
            ui.label("Connection");
            egui::ComboBox::from_id_salt("copy_conn").width(240.0).selected_text(current).show_ui(ui, |ui| {
                for s in &names {
                    ui.selectable_value(&mut self.target, Some(s.id), &s.name);
                }
            });
            ui.end_row();
            ui.label(if oracle { "Schema" } else { "Database" });
            ui.horizontal(|ui| {
                if kind == EngineKind::Sqlite {
                    ui.label("main (the database file of the connection)");
                    return;
                }
                ui.add(egui::TextEdit::singleline(&mut self.target_db).desired_width(212.0).hint_text(if oracle {
                    "existing schema"
                } else {
                    "new or existing"
                }));
                egui::ComboBox::from_id_salt("copy_db").width(20.0).selected_text("").show_ui(ui, |ui| {
                    for d in &self.target_dbs {
                        ui.selectable_value(&mut self.target_db, d.clone(), d);
                    }
                });
            });
            ui.end_row();
        });
        ui.label(RichText::new("To copy to another server, connect to it first.").small().color(theme::muted(ui)));
        let other = "Only connections of the same engine are listed. For another engine use \"Import from another connection\".";
        ui.label(RichText::new(other).small().color(theme::muted(ui)));

        ui.add_space(8.0);
        let o = &mut self.opts;
        ui.radio_value(&mut o.data, false, "Structure only");
        ui.radio_value(&mut o.data, true, "Structure and data");
        ui.add_space(4.0);
        ui.checkbox(&mut o.drop_if_exists, "Drop if exists in target");
        ui.checkbox(&mut o.triggers, "Copy associated triggers");
        match kind {
            EngineKind::MySql => {
                ui.checkbox(&mut o.strip_definer, "Ignore DEFINER");
                ui.checkbox(&mut o.abort_on_error, "Abort on error");
            }
            EngineKind::Oracle => {
                ui.checkbox(&mut o.abort_on_error, "Abort on error");
                let note = "Oracle commits each definition: a run that stops leaves what it has created. Grants are not copied.";
                ui.label(RichText::new(note).small().color(theme::muted(ui)));
                return;
            }
            _ => {
                ui.checkbox(&mut o.abort_on_error, "Abort on error and change nothing");
            }
        }
        ui.horizontal(|ui| {
            ui.label("Bulk insert size");
            ui.add(egui::DragValue::new(&mut o.bulk_kb).range(0..=16384).suffix(" KB"));
            ui.label(RichText::new("0 = one row per INSERT").small().color(theme::muted(ui)));
        });
    }

    fn outcome_ui(&self, ui: &mut egui::Ui) {
        if let Some(run) = &self.run {
            match run.progress.lock().ok().and_then(|g| g.clone()) {
                Some(CopyProgress::Reading(p)) => {
                    let frac = if p.objects_total > 0 { p.objects_done as f32 / p.objects_total as f32 } else { 0.0 };
                    ui.add(egui::ProgressBar::new(frac).show_percentage());
                    ui.label(format!("Reading {:?} {} · {} rows", p.phase, p.object, p.rows));
                }
                Some(CopyProgress::Writing(p)) => {
                    let frac = p.total_bytes.filter(|t| *t > 0).map(|t| (p.bytes_read as f32 / t as f32).min(1.0)).unwrap_or(0.0);
                    ui.add(egui::ProgressBar::new(frac).show_percentage());
                    ui.label(format!("Writing to the target · {} statements · {}", p.statements, human_bytes(p.bytes_read)));
                }
                None => {
                    ui.add(egui::ProgressBar::new(0.0).animate(true));
                }
            }
        }
        match &self.result {
            Some(Ok(s)) => {
                let (colour, state) = if s.rolled_back {
                    let what = if s.cancelled { "Stopped" } else { "The copy failed" };
                    (theme::warning(), format!("{what}. Nothing was copied: the objects in the target are as they were."))
                } else if s.cancelled {
                    (theme::warning(), "Stopped. What was copied stays in the target.".to_string())
                } else if s.aborted {
                    (theme::danger(), "Aborted at the first error. What was copied stays in the target.".to_string())
                } else if s.failed.is_empty() {
                    (theme::success(), "Copy finished".to_string())
                } else {
                    (theme::warning(), "Copy finished with errors".to_string())
                };
                ui.colored_label(colour, state);
                if !s.cancelled && !s.rolled_back {
                    ui.label(format!(
                        "{} tables, {} rows, {} views, {} routines, {} triggers, {} events in {:.1}s",
                        s.tables,
                        s.rows,
                        s.views,
                        s.routines,
                        s.triggers,
                        s.events,
                        s.duration.as_secs_f32()
                    ));
                }
                for w in &s.warnings {
                    ui.colored_label(theme::warning(), w);
                }
                for f in &s.failed {
                    ui.colored_label(theme::danger(), format!("{}\n    {}", f.error, f.sql));
                }
            }
            Some(Err(e)) => {
                ui.colored_label(theme::danger(), e);
            }
            None => {}
        }
    }
}

impl TabView for CopyTab {
    fn busy(&mut self) -> bool {
        self.run.as_mut().is_some_and(|r| r.task.working())
    }
    fn title(&self) -> String {
        format!("Copy · {}", self.database)
    }
    fn icon(&self) -> crate::icons::Icon {
        crate::icons::Icon::Copy
    }
    fn server(&self) -> Option<Uuid> {
        Some(self.source.id)
    }
    fn dirty(&self) -> bool {
        self.run.is_some()
    }

    fn ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        if let Some(why) = copy::unavailable(self.source.session.kind()) {
            ui.label(RichText::new(why).color(theme::muted(ui)));
            return;
        }
        let egui_ctx = ui.ctx().clone();
        self.poll(ctx, &egui_ctx);
        let busy = self.run.is_some();
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            let what = if self.source.session.kind() == EngineKind::Oracle { "schema" } else { "database" };
            ui.heading(format!("Copy {what} to different host / {what}"));
            ui.label(format!("Source: {} · {what} {}", self.source.name, self.database));
            ui.separator();
            ui.add_enabled_ui(!busy, |ui| {
                let size = egui::vec2(ui.available_width(), 390.0);
                ui.allocate_ui_with_layout(size, egui::Layout::left_to_right(egui::Align::Min), |ui| {
                    ui.vertical(|ui| {
                        ui.set_width(300.0);
                        ui.label(RichText::new("Objects to copy").strong());
                        self.tree.ui(ui, "copy_objects", 300.0);
                    });
                    ui.separator();
                    ui.vertical(|ui| self.target_ui(ui, ctx.servers));
                });
            });
            ui.add_space(8.0);
            let problem = self.problem(ctx.servers);
            ui.horizontal(|ui| {
                if let Some(run) = &self.run {
                    if ui.button("Stop").clicked() {
                        run.cancel.cancel();
                    }
                } else if ui.add_enabled(problem.is_none(), egui::Button::new("Copy")).clicked() {
                    self.confirm = true;
                }
                if let Some(p) = problem.as_ref().filter(|_| !busy) {
                    ui.label(RichText::new(p).color(theme::muted(ui)));
                }
            });
            self.outcome_ui(ui);
        });

        if self.confirm {
            let Some(target) = self.target.and_then(|t| ctx.server(t)).cloned() else {
                self.confirm = false;
                return;
            };
            if !self.opts.drop_if_exists {
                // Nothing in the target can be overwritten: no question.
                self.confirm = false;
                self.start(&egui_ctx, target);
                return;
            }
            let mut decision = None;
            egui::Modal::new(egui::Id::unique("copy_confirm")).show(&egui_ctx, |ui| {
                ui.set_max_width(480.0);
                ui.heading("Drop and replace in the target?");
                let oracle = self.source.session.kind() == EngineKind::Oracle;
                ui.label(format!(
                    "Objects of {} '{}' on {} that have the same name as a copied object are dropped first, with their data. This cannot be undone.",
                    if oracle { "schema" } else { "database" },
                    self.target_db.trim(),
                    target.name
                ));
                if oracle {
                    ui.label("Foreign keys of other tables that point to a dropped table are removed with it.");
                }
                ui.horizontal(|ui| {
                    if ui.button(RichText::new("Drop and copy").color(theme::danger())).clicked() {
                        decision = Some(true);
                    }
                    if ui.button("Cancel").clicked() {
                        decision = Some(false);
                    }
                });
            });
            if let Some(go) = decision {
                self.confirm = false;
                if go {
                    self.start(&egui_ctx, target);
                }
            }
        }
    }
}
