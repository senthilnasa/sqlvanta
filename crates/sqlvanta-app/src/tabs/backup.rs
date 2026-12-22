//! Backup and restore tab (MySQL / MariaDB SQL dumps, SQLite file copies).

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use egui::RichText;
use sqlvanta_core::backup::{self, DumpOptions, DumpProgress, DumpStats, RestoreOptions, RestoreProgress, RestoreStats};
use sqlvanta_core::db::CancelToken;
use sqlvanta_core::profile::EngineKind;
use sqlvanta_core::schedule::ScheduleStore;
use uuid::Uuid;

use super::schedules::{schedule_fields, Draft, SchedulesTab};
use super::{Action, AppCtx, ServerHandle, TabView};
use crate::runtime::{self, Task};
use crate::theme;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Sub {
    Backup,
    Restore,
}

#[derive(Clone, PartialEq, Eq)]
enum RestoreTarget {
    FromFile,
    Existing(String),
    New,
}

struct DumpRun {
    task: Task<Result<DumpStats, String>>,
    progress: Arc<Mutex<Option<DumpProgress>>>,
    cancel: CancelToken,
}

struct RestoreRun {
    task: Task<Result<RestoreStats, String>>,
    progress: Arc<Mutex<Option<RestoreProgress>>>,
    cancel: CancelToken,
}

pub struct BackupTab {
    server: ServerHandle,
    database: Option<String>,
    sub: Sub,

    db_task: Task<Result<Vec<String>, String>>,
    db_loaded: bool,
    dbs: Vec<(String, bool)>,
    db_error: Option<String>,

    /// Table list of the single selected database.
    tables_for: Option<String>,
    tables_task: Task<(String, Result<Vec<String>, String>)>,
    tables: Vec<(String, bool)>,
    use_subset: bool,
    pending_tables: Vec<String>,

    opts: DumpOptions,
    out_path: String,
    run: Option<DumpRun>,
    result: Option<Result<DumpStats, String>>,

    // Restore
    restore_file: String,
    restore_target: RestoreTarget,
    new_db: String,
    continue_on_error: bool,
    confirm_restore: bool,
    restore_run: Option<RestoreRun>,
    restore_result: Option<Result<RestoreStats, String>>,

    // SQLite
    lite_task: Task<Result<String, String>>,
    lite_message: Option<Result<String, String>>,
    confirm_lite_restore: Option<PathBuf>,

    schedule_draft: Option<Draft>,
}

impl BackupTab {
    pub fn new(server: ServerHandle, database: Option<String>) -> Self {
        Self {
            server,
            database,
            sub: Sub::Backup,
            db_task: Task::idle(),
            db_loaded: false,
            dbs: Vec::new(),
            db_error: None,
            tables_for: None,
            tables_task: Task::idle(),
            tables: Vec::new(),
            use_subset: false,
            pending_tables: Vec::new(),
            opts: DumpOptions::default(),
            out_path: String::new(),
            run: None,
            result: None,
            restore_file: String::new(),
            restore_target: RestoreTarget::FromFile,
            new_db: String::new(),
            continue_on_error: false,
            confirm_restore: false,
            restore_run: None,
            restore_result: None,
            lite_task: Task::idle(),
            lite_message: None,
            confirm_lite_restore: None,
            schedule_draft: None,
        }
    }

    /// Preselect these tables (and restrict the dump to them).
    pub fn select_tables(&mut self, t: Vec<String>) {
        self.use_subset = !t.is_empty();
        self.pending_tables = t;
        self.apply_pending_tables();
    }

    fn apply_pending_tables(&mut self) {
        if self.tables.is_empty() {
            return;
        }
        let pending = std::mem::take(&mut self.pending_tables);
        if pending.is_empty() {
            return;
        }
        for (name, on) in &mut self.tables {
            *on = pending.contains(name);
        }
    }

    fn selected_dbs(&self) -> Vec<String> {
        self.dbs.iter().filter(|(_, on)| *on).map(|(n, _)| n.clone()).collect()
    }

    fn build_options(&self) -> DumpOptions {
        let mut o = self.opts.clone();
        o.databases = self.selected_dbs();
        o.tables = None;
        if self.use_subset && o.databases.len() == 1 {
            let t: Vec<String> = self.tables.iter().filter(|(_, on)| *on).map(|(n, _)| n.clone()).collect();
            o.tables = Some(t);
        }
        o
    }

    fn label(&self) -> String {
        file_label(&self.selected_dbs(), &self.server.name)
    }

    fn kind(&self) -> EngineKind {
        self.server.session.kind()
    }

    fn load_databases(&mut self, ctx: &egui::Context) {
        let sess = self.server.session.clone();
        self.db_loaded = true;
        self.db_task = runtime::spawn(ctx, async move {
            let mut c = sess.conn().await.map_err(|e| e.to_string())?;
            let list = c.list_databases().await.map_err(|e| e.to_string())?;
            Ok(list.into_iter().map(|d| d.name).filter(|n| !is_system_schema(n)).collect())
        });
    }

    fn poll(&mut self, ctx: &egui::Context) {
        if let Some(r) = self.db_task.take() {
            match r {
                Ok(list) => {
                    self.dbs = list
                        .into_iter()
                        .map(|n| {
                            let on = self.database.as_deref() == Some(n.as_str());
                            (n, on)
                        })
                        .collect();
                    self.db_error = None;
                }
                Err(e) => self.db_error = Some(e),
            }
        }
        if let Some((db, r)) = self.tables_task.take() {
            if self.tables_for.as_deref() == Some(db.as_str()) {
                self.tables = r.unwrap_or_default().into_iter().map(|n| (n, true)).collect();
                self.apply_pending_tables();
            }
        }
        // Keep the table list in step with the selection.
        let sel = self.selected_dbs();
        let want = if sel.len() == 1 { Some(sel[0].clone()) } else { None };
        if want != self.tables_for {
            self.tables_for = want.clone();
            self.tables.clear();
            if let Some(db) = want {
                let sess = self.server.session.clone();
                self.tables_task = runtime::spawn(ctx, async move {
                    let r = async {
                        let mut c = sess.conn().await.map_err(|e| e.to_string())?;
                        let o = c.list_objects(&db).await.map_err(|e| e.to_string())?;
                        let mut names: Vec<String> = o.tables.into_iter().map(|t| t.name).collect();
                        names.extend(o.views);
                        Ok::<_, String>(names)
                    }
                    .await;
                    (db, r)
                });
            }
        }
        if let Some(run) = &mut self.run {
            if let Some(r) = run.task.take() {
                self.result = Some(r);
                self.run = None;
            }
        }
        if let Some(run) = &mut self.restore_run {
            if let Some(r) = run.task.take() {
                self.restore_result = Some(r);
                self.restore_run = None;
            }
        }
        if let Some(r) = self.lite_task.take() {
            self.lite_message = Some(r);
        }
    }

    fn start_backup(&mut self, ctx: &egui::Context) {
        let opts = self.build_options();
        if opts.databases.is_empty() {
            self.result = Some(Err("Select at least one database".into()));
            return;
        }
        if self.out_path.trim().is_empty() {
            self.result = Some(Err("Choose an output file".into()));
            return;
        }
        let path = PathBuf::from(self.out_path.trim());
        let sess = self.server.session.clone();
        let progress = Arc::new(Mutex::new(None));
        let cancel = CancelToken::new();
        let (p2, c2, rctx) = (progress.clone(), cancel.clone(), ctx.clone());
        self.result = None;
        let task = runtime::spawn(ctx, async move {
            let my = backup::mysql_session(&sess).map_err(|e| e.to_string())?;
            let mut cb = move |p: DumpProgress| {
                if let Ok(mut g) = p2.lock() {
                    *g = Some(p);
                }
                rctx.request_repaint();
            };
            backup::dump_to_file(my, &opts, &path, &mut cb, &c2).await.map_err(|e| match e {
                sqlvanta_core::Error::Cancelled => "Cancelled".to_string(),
                e => e.to_string(),
            })
        });
        self.run = Some(DumpRun { task, progress, cancel });
    }

    fn start_restore(&mut self, ctx: &egui::Context) {
        let target = match &self.restore_target {
            RestoreTarget::FromFile => None,
            RestoreTarget::Existing(d) => Some(d.clone()),
            RestoreTarget::New => Some(self.new_db.trim().to_string()),
        };
        let opts = RestoreOptions { target_database: target, continue_on_error: self.continue_on_error, total_bytes: None };
        let path = PathBuf::from(self.restore_file.trim());
        let sess = self.server.session.clone();
        let progress = Arc::new(Mutex::new(None));
        let cancel = CancelToken::new();
        let (p2, c2, rctx) = (progress.clone(), cancel.clone(), ctx.clone());
        self.restore_result = None;
        let task = runtime::spawn(ctx, async move {
            let my = backup::mysql_session(&sess).map_err(|e| e.to_string())?;
            let mut cb = move |p: RestoreProgress| {
                if let Ok(mut g) = p2.lock() {
                    *g = Some(p);
                }
                rctx.request_repaint();
            };
            backup::restore_file(my, &path, opts, &mut cb, &c2).await.map_err(|e| e.to_string())
        });
        self.restore_run = Some(RestoreRun { task, progress, cancel });
    }

    // ---------------------------------------------------------------- UI

    fn backup_ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        let busy = self.run.is_some();
        ui.add_enabled_ui(!busy, |ui| {
            ui.label(RichText::new("Databases").strong());
            ui.horizontal(|ui| {
                if ui.small_button("All").clicked() {
                    self.dbs.iter_mut().for_each(|d| d.1 = true);
                }
                if ui.small_button("None").clicked() {
                    self.dbs.iter_mut().for_each(|d| d.1 = false);
                }
                if self.db_task.is_running() {
                    ui.spinner();
                }
            });
            if let Some(e) = &self.db_error {
                ui.colored_label(theme::DANGER, e);
            }
            egui::ScrollArea::vertical().id_salt("bk_dbs").max_height(150.0).show(ui, |ui| {
                for (name, on) in &mut self.dbs {
                    ui.checkbox(on, name.as_str());
                }
            });

            if self.tables_for.is_some() {
                ui.add_space(4.0);
                ui.checkbox(&mut self.use_subset, "Only back up some tables of this database");
                if self.use_subset {
                    ui.horizontal(|ui| {
                        if ui.small_button("All").clicked() {
                            self.tables.iter_mut().for_each(|t| t.1 = true);
                        }
                        if ui.small_button("None").clicked() {
                            self.tables.iter_mut().for_each(|t| t.1 = false);
                        }
                        let n = self.tables.iter().filter(|t| t.1).count();
                        ui.label(RichText::new(format!("{n} of {} selected", self.tables.len())).color(theme::muted(ui)));
                    });
                    egui::ScrollArea::vertical().id_salt("bk_tables").max_height(150.0).show(ui, |ui| {
                        for (name, on) in &mut self.tables {
                            ui.checkbox(on, name.as_str());
                        }
                    });
                }
            }

            ui.add_space(8.0);
            ui.label(RichText::new("Contents").strong());
            let o = &mut self.opts;
            ui.horizontal_wrapped(|ui| {
                ui.checkbox(&mut o.structure, "Structure");
                ui.checkbox(&mut o.data, "Data");
                ui.checkbox(&mut o.views, "Views");
                ui.checkbox(&mut o.routines, "Routines");
                ui.checkbox(&mut o.triggers, "Triggers");
                ui.checkbox(&mut o.events, "Events");
            });
            ui.label(RichText::new("Options").strong());
            ui.horizontal_wrapped(|ui| {
                ui.checkbox(&mut o.add_drop, "Add DROP before CREATE");
                ui.checkbox(&mut o.create_database, "CREATE DATABASE / USE");
                ui.checkbox(&mut o.single_transaction, "Single transaction");
                ui.checkbox(&mut o.strip_definer, "Strip DEFINER");
                ui.checkbox(&mut o.gzip, "Compress (gzip)");
            });
            ui.horizontal(|ui| {
                ui.label("Rows per INSERT");
                ui.add(egui::DragValue::new(&mut o.rows_per_insert).range(1..=100_000));
            });

            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.label("Output file");
                ui.add(egui::TextEdit::singleline(&mut self.out_path).desired_width(ui.available_width() - 100.0));
                if ui.button("Browse…").clicked() {
                    let gz = self.opts.gzip;
                    let name = backup::backup_file_name(&self.label(), gz);
                    let mut dlg = rfd::FileDialog::new().set_file_name(name);
                    dlg = if gz { dlg.add_filter("Gzip SQL", &["gz"]) } else { dlg.add_filter("SQL", &["sql"]) };
                    if let Some(p) = dlg.save_file() {
                        self.out_path = p.display().to_string();
                    }
                }
            });
        });

        ui.add_space(8.0);
        ui.horizontal(|ui| {
            if busy {
                if ui.button("Cancel").clicked() {
                    if let Some(r) = &self.run {
                        r.cancel.cancel();
                    }
                }
            } else {
                let ok = !self.selected_dbs().is_empty();
                if ui.add_enabled(ok, egui::Button::new("💾 Start backup")).clicked() {
                    if self.out_path.trim().is_empty() {
                        let name = backup::backup_file_name(&self.label(), self.opts.gzip);
                        if let Some(p) = rfd::FileDialog::new().set_file_name(name).save_file() {
                            self.out_path = p.display().to_string();
                        }
                    }
                    if !self.out_path.trim().is_empty() {
                        self.start_backup(&ui.ctx().clone());
                    }
                }
                if ui.add_enabled(ok, egui::Button::new("⏰ Schedule this backup…")).clicked() {
                    let d = Draft {
                        profile_id: Some(self.server.id),
                        databases: self.selected_dbs().join(", "),
                        name: format!("{} backup", self.label()),
                        compress: self.opts.gzip,
                        ..Default::default()
                    };
                    self.schedule_draft = Some(d);
                }
            }
        });

        if let Some(run) = &self.run {
            let p = run.progress.lock().ok().and_then(|g| g.clone());
            ui.add_space(6.0);
            match p {
                Some(p) => {
                    let frac = if p.objects_total > 0 { p.objects_done as f32 / p.objects_total as f32 } else { 0.0 };
                    ui.add(egui::ProgressBar::new(frac).show_percentage());
                    ui.label(format!("{}: {:?} {}", p.database, p.phase, p.object));
                    ui.label(RichText::new(format!("{} rows · {}", p.rows, human_bytes(p.bytes))).color(theme::muted(ui)));
                }
                None => {
                    ui.add(egui::ProgressBar::new(0.0).animate(true));
                }
            }
        }
        match &self.result {
            Some(Ok(s)) => {
                ui.add_space(6.0);
                ui.colored_label(
                    theme::SUCCESS,
                    format!(
                        "Backup written: {} database(s), {} tables, {} rows, {} views, {} routines, {} triggers, {} events, {} in {:.1}s",
                        s.databases,
                        s.tables,
                        s.rows,
                        s.views,
                        s.routines,
                        s.triggers,
                        s.events,
                        human_bytes(s.bytes),
                        s.duration.as_secs_f32()
                    ),
                );
                if !s.warnings.is_empty() {
                    ui.label(RichText::new("Warnings").color(theme::WARNING).strong());
                    for w in &s.warnings {
                        ui.label(RichText::new(w).color(theme::WARNING));
                    }
                }
            }
            Some(Err(e)) => {
                ui.add_space(6.0);
                ui.colored_label(theme::DANGER, e);
            }
            None => {}
        }

        self.schedule_dialog(ui, ctx);
    }

    fn schedule_dialog(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        let Some(d) = &mut self.schedule_draft else { return };
        let mut save = false;
        let mut cancel = false;
        egui::Modal::new(egui::Id::unique("bk_schedule")).show(ui.ctx(), |ui| {
            ui.heading("Schedule this backup");
            ui.label(format!("Databases: {}  ·  Connection: {}", d.databases, self.server.name));
            schedule_fields(ui, d);
            ui.horizontal(|ui| {
                save = ui.button("Create schedule").clicked();
                cancel = ui.button("Cancel").clicked();
            });
        });
        if cancel {
            self.schedule_draft = None;
        } else if save {
            let draft = self.schedule_draft.clone().unwrap();
            match draft.to_job(None) {
                Err(e) => ctx.toasts.error(e),
                Ok(job) => match ScheduleStore::load(ctx.data_dir).and_then(|mut s| s.add(job)) {
                    Ok(_) => {
                        ctx.toasts.success("Backup schedule saved");
                        ctx.push(Action::OpenTab(Box::new(SchedulesTab::new())));
                        self.schedule_draft = None;
                    }
                    Err(e) => ctx.toasts.error(e.to_string()),
                },
            }
        }
    }

    fn restore_ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        let read_only = self.server.session.profile().read_only;
        let busy = self.restore_run.is_some();
        if read_only {
            ui.colored_label(theme::WARNING, "This connection is read-only; restoring is disabled.");
        }
        ui.add_enabled_ui(!busy && !read_only, |ui| {
            ui.horizontal(|ui| {
                ui.label("Backup file");
                ui.add(egui::TextEdit::singleline(&mut self.restore_file).desired_width(ui.available_width() - 100.0));
                if ui.button("Browse…").clicked() {
                    if let Some(p) = rfd::FileDialog::new().add_filter("SQL dump", &["sql", "gz"]).pick_file() {
                        self.restore_file = p.display().to_string();
                    }
                }
            });
            ui.horizontal(|ui| {
                ui.label("Target database");
                let text = match &self.restore_target {
                    RestoreTarget::FromFile => "As named in the file".to_string(),
                    RestoreTarget::Existing(d) => d.clone(),
                    RestoreTarget::New => "New database…".to_string(),
                };
                egui::ComboBox::from_id_salt("rs_target").selected_text(text).show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.restore_target, RestoreTarget::FromFile, "As named in the file");
                    for (d, _) in &self.dbs {
                        ui.selectable_value(&mut self.restore_target, RestoreTarget::Existing(d.clone()), d);
                    }
                    ui.selectable_value(&mut self.restore_target, RestoreTarget::New, "New database…");
                });
                if self.restore_target == RestoreTarget::New {
                    ui.add(egui::TextEdit::singleline(&mut self.new_db).hint_text("database name").desired_width(160.0));
                }
            });
            ui.checkbox(&mut self.continue_on_error, "Continue after errors");
        });
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            if busy {
                if ui.button("Cancel").clicked() {
                    if let Some(r) = &self.restore_run {
                        r.cancel.cancel();
                    }
                }
            } else {
                let new_ok = self.restore_target != RestoreTarget::New || !self.new_db.trim().is_empty();
                let ok = !read_only && new_ok && !self.restore_file.trim().is_empty();
                if ui.add_enabled(ok, egui::Button::new(RichText::new("♻ Restore…").color(theme::DANGER))).clicked() {
                    self.confirm_restore = true;
                }
            }
        });

        if let Some(run) = &self.restore_run {
            let p = run.progress.lock().ok().and_then(|g| g.clone());
            ui.add_space(6.0);
            match p {
                Some(p) => {
                    let frac = p.total_bytes.filter(|t| *t > 0).map(|t| (p.bytes_read as f32 / t as f32).min(1.0)).unwrap_or(0.0);
                    ui.add(egui::ProgressBar::new(frac).show_percentage());
                    ui.label(format!("{} statements · {} errors · {} read", p.statements, p.errors, human_bytes(p.bytes_read)));
                }
                None => {
                    ui.add(egui::ProgressBar::new(0.0).animate(true));
                }
            }
        }
        match &self.restore_result {
            Some(Ok(s)) => {
                ui.add_space(6.0);
                let colour = if s.ok() { theme::SUCCESS } else { theme::WARNING };
                let state = if s.cancelled {
                    "Cancelled"
                } else if s.aborted {
                    "Aborted at the first error"
                } else {
                    "Finished"
                };
                ui.colored_label(
                    colour,
                    format!(
                        "{state}: {} statements, {} skipped, {} failed, {} in {:.1}s",
                        s.statements,
                        s.skipped,
                        s.error_count,
                        human_bytes(s.bytes_read),
                        s.duration.as_secs_f32()
                    ),
                );
                if !s.failed.is_empty() {
                    ui.label(format!("Failed statements (showing {} of {})", s.failed.len(), s.error_count));
                    egui::ScrollArea::both().id_salt("rs_failed").max_height(240.0).show(ui, |ui| {
                        egui::Grid::new("rs_failed_grid").striped(true).num_columns(3).show(ui, |ui| {
                            ui.label(RichText::new("#").strong());
                            ui.label(RichText::new("Statement").strong());
                            ui.label(RichText::new("Error").strong());
                            ui.end_row();
                            for f in &s.failed {
                                ui.label(f.index.to_string());
                                ui.label(RichText::new(&f.sql).monospace());
                                ui.colored_label(theme::DANGER, &f.error);
                                ui.end_row();
                            }
                        });
                    });
                }
            }
            Some(Err(e)) => {
                ui.add_space(6.0);
                ui.colored_label(theme::DANGER, e);
            }
            None => {}
        }

        if self.confirm_restore {
            let target = match &self.restore_target {
                RestoreTarget::FromFile => "the databases named in the file".to_string(),
                RestoreTarget::Existing(d) => format!("database '{d}'"),
                RestoreTarget::New => format!("the new database '{}'", self.new_db.trim()),
            };
            let mut decision = None;
            egui::Modal::new(egui::Id::unique("rs_confirm")).show(ui.ctx(), |ui| {
                ui.heading("Restore backup?");
                ui.label(format!(
                    "The script '{}' will be executed on {} into {}. Existing objects and rows can be dropped or overwritten. This cannot be undone.",
                    self.restore_file.trim(),
                    self.server.name,
                    target
                ));
                ui.horizontal(|ui| {
                    if ui.button(RichText::new("Restore").color(theme::DANGER)).clicked() {
                        decision = Some(true);
                    }
                    if ui.button("Cancel").clicked() {
                        decision = Some(false);
                    }
                });
            });
            match decision {
                Some(true) => {
                    self.confirm_restore = false;
                    self.start_restore(&ui.ctx().clone());
                    let _ = ctx;
                }
                Some(false) => self.confirm_restore = false,
                None => {}
            }
        }
    }

    fn sqlite_ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        let read_only = self.server.session.profile().read_only;
        ui.label("SQLite backups are file-level copies of the database (online backup API).");
        ui.add_space(6.0);
        let busy = self.lite_task.is_running();
        ui.horizontal(|ui| {
            if ui.add_enabled(!busy, egui::Button::new("💾 Back up to file…")).clicked() {
                let name = format!("{}_{}.sqlite", file_label(&[], &self.server.name), chrono::Local::now().format("%Y%m%d_%H%M%S"));
                if let Some(p) = rfd::FileDialog::new().set_file_name(name).save_file() {
                    let sess = self.server.session.clone();
                    self.lite_message = None;
                    self.lite_task = runtime::spawn(ui.ctx(), async move {
                        let lite = sess.as_sqlite().ok_or("Not a SQLite connection")?;
                        lite.backup_to(&p).await.map_err(|e| e.to_string())?;
                        Ok(format!("Backup written to {}", p.display()))
                    });
                }
            }
            if ui.add_enabled(!busy && !read_only, egui::Button::new(RichText::new("♻ Restore from file…").color(theme::DANGER))).clicked()
            {
                if let Some(p) = rfd::FileDialog::new().add_filter("SQLite", &["sqlite", "sqlite3", "db", "bak"]).pick_file() {
                    self.confirm_lite_restore = Some(p);
                }
            }
        });
        if read_only {
            ui.colored_label(theme::WARNING, "This connection is read-only; restoring is disabled.");
        }
        if busy {
            ui.add(egui::ProgressBar::new(0.0).animate(true));
        }
        match &self.lite_message {
            Some(Ok(m)) => {
                ui.colored_label(theme::SUCCESS, m);
            }
            Some(Err(e)) => {
                ui.colored_label(theme::DANGER, e);
            }
            None => {}
        }
        if let Some(p) = self.confirm_lite_restore.clone() {
            let mut decision = None;
            egui::Modal::new(egui::Id::unique("lite_confirm")).show(ui.ctx(), |ui| {
                ui.heading("Restore SQLite database?");
                ui.label(format!(
                    "Everything currently in '{}' will be replaced by the contents of {}. This cannot be undone.",
                    self.server.name,
                    p.display()
                ));
                ui.horizontal(|ui| {
                    if ui.button(RichText::new("Restore").color(theme::DANGER)).clicked() {
                        decision = Some(true);
                    }
                    if ui.button("Cancel").clicked() {
                        decision = Some(false);
                    }
                });
            });
            match decision {
                Some(true) => {
                    let sess = self.server.session.clone();
                    self.confirm_lite_restore = None;
                    self.lite_message = None;
                    let server = self.server.id;
                    self.lite_task = runtime::spawn(ui.ctx(), async move {
                        let lite = sess.as_sqlite().ok_or("Not a SQLite connection")?;
                        lite.restore_from(&p).await.map_err(|e| e.to_string())?;
                        Ok(format!("Restored from {}", p.display()))
                    });
                    ctx.push(Action::Refresh { server, database: None });
                }
                Some(false) => self.confirm_lite_restore = None,
                None => {}
            }
        }
    }
}

/// Names that are part of the server, not of the user's data.
pub fn is_system_schema(name: &str) -> bool {
    matches!(name.to_ascii_lowercase().as_str(), "information_schema" | "performance_schema" | "mysql" | "sys")
}

/// Label for default file names: the single database, or the server name.
pub fn file_label(dbs: &[String], server: &str) -> String {
    if dbs.len() == 1 {
        dbs[0].clone()
    } else {
        server.to_string()
    }
}

pub fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", UNITS[i])
    }
}

impl TabView for BackupTab {
    fn title(&self) -> String {
        match &self.database {
            Some(d) => format!("Backup · {d}"),
            None => "Backup".into(),
        }
    }
    fn icon(&self) -> crate::icons::Icon {
        crate::icons::Icon::DbExport
    }
    fn busy(&mut self) -> bool {
        self.run.as_mut().is_some_and(|r| r.task.working())
            || self.restore_run.as_mut().is_some_and(|r| r.task.working())
            || self.lite_task.working()
    }
    fn server(&self) -> Option<Uuid> {
        Some(self.server.id)
    }

    fn ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        match self.kind() {
            EngineKind::MySql => {}
            EngineKind::Sqlite => {
                ui.heading("Backup and restore");
                self.poll(&ui.ctx().clone());
                self.sqlite_ui(ui, ctx);
                return;
            }
            _ => {
                ui.add_space(20.0);
                ui.label(RichText::new("Backup is available for MySQL, MariaDB and SQLite").color(theme::muted(ui)));
                return;
            }
        }
        let egui_ctx = ui.ctx().clone();
        if !self.db_loaded {
            self.load_databases(&egui_ctx);
        }
        self.poll(&egui_ctx);
        if self.run.is_some() || self.restore_run.is_some() {
            egui_ctx.request_repaint_after(std::time::Duration::from_millis(200));
        }
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.sub, Sub::Backup, "Backup");
            ui.selectable_value(&mut self.sub, Sub::Restore, "Restore");
        });
        ui.separator();
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| match self.sub {
            Sub::Backup => self.backup_ui(ui, ctx),
            Sub::Restore => self.restore_ui(ui, ctx),
        });
    }

    fn dirty(&self) -> bool {
        self.run.is_some() || self.restore_run.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_bytes() {
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(2048), "2.0 KB");
        assert_eq!(human_bytes(5 * 1024 * 1024), "5.0 MB");
    }

    #[test]
    fn hides_system_schemas() {
        assert!(is_system_schema("Information_Schema"));
        assert!(is_system_schema("mysql"));
        assert!(!is_system_schema("shop"));
    }

    #[test]
    fn label_prefers_single_database() {
        assert_eq!(file_label(&["shop".into()], "srv"), "shop");
        assert_eq!(file_label(&["a".into(), "b".into()], "srv"), "srv");
        assert_eq!(file_label(&[], "srv"), "srv");
    }
}
