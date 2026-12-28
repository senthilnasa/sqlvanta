//! Backup as SQL dump and "Execute SQL script" for every engine, and SQLite
//! file copies. The object tree and the dump options are also used by the copy
//! dialog and the job editor.

use crate::i18n::{mark, tr};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use egui::RichText;
use sqlvanta_core::backup::{
    self, DumpObject, DumpOptions, DumpPhase, DumpProgress, DumpStats, RestoreOptions, RestoreProgress, RestoreStats,
};
use sqlvanta_core::db::meta::{DbObjects, ObjectKind};
use sqlvanta_core::db::CancelToken;
use sqlvanta_core::jobs::{BackupTask, DbSelect, Endpoint, Job, Task as JobTask};
use sqlvanta_core::profile::EngineKind;
use uuid::Uuid;

use super::schedules::SchedulesTab;
use super::{Action, AppCtx, ServerHandle, TabView};
use crate::runtime::{self, Task};
use crate::theme;

const KINDS: [ObjectKind; 10] = [
    ObjectKind::Table,
    ObjectKind::View,
    ObjectKind::MaterializedView,
    ObjectKind::Procedure,
    ObjectKind::Function,
    ObjectKind::Package,
    ObjectKind::Trigger,
    ObjectKind::Sequence,
    ObjectKind::Synonym,
    ObjectKind::Event,
];

/// What a dump is busy with, as shown.
pub fn phase_name(phase: DumpPhase) -> &'static str {
    crate::i18n::tr_or(match phase {
        DumpPhase::Tables => mark("Tables"),
        DumpPhase::Routines => mark("Routines"),
        DumpPhase::Views => mark("Views"),
        DumpPhase::Triggers => mark("Triggers"),
        DumpPhase::Events => mark("Events"),
        DumpPhase::Done => mark("Done"),
    })
}

// ---------------------------------------------------------------------------
// Object tree
// ---------------------------------------------------------------------------

/// Every object of one database with a checkbox each.
#[derive(Default)]
pub struct ObjectTree {
    items: Vec<(ObjectKind, String, bool)>,
    filter: String,
    task: Task<Result<DbObjects, String>>,
    loaded_for: Option<(Uuid, String)>,
    error: Option<String>,
    /// Selection to apply when the list arrives.
    pending: Option<Vec<DumpObject>>,
}

impl ObjectTree {
    /// List the objects of `db`, unless they are listed already.
    pub fn load(&mut self, ctx: &egui::Context, server: &ServerHandle, db: &str) {
        let key = (server.id, db.to_string());
        if self.loaded_for.as_ref() != Some(&key) {
            self.loaded_for = Some(key);
            self.items.clear();
            self.error = None;
            let (session, db) = (server.session.clone(), db.to_string());
            self.task = runtime::spawn(ctx, async move {
                let mut c = session.conn().await.map_err(|e| e.to_string())?;
                c.list_objects(&db).await.map_err(|e| e.to_string())
            });
        }
        if let Some(r) = self.task.take() {
            match r {
                Ok(o) => self.fill(o),
                Err(e) => self.error = Some(e),
            }
        }
    }

    fn fill(&mut self, o: DbObjects) {
        let mut items: Vec<(ObjectKind, String)> = o.tables.into_iter().map(|t| (ObjectKind::Table, t.name)).collect();
        items.extend(o.views.into_iter().map(|v| (ObjectKind::View, v)));
        items.extend(o.procedures.into_iter().map(|r| (ObjectKind::Procedure, r.name)));
        items.extend(o.functions.into_iter().map(|r| (ObjectKind::Function, r.name)));
        items.extend(o.triggers.into_iter().map(|t| (ObjectKind::Trigger, t.name)));
        items.extend(o.events.into_iter().map(|e| (ObjectKind::Event, e.name)));
        // Listed for Oracle only.
        items.extend(o.materialized_views.into_iter().map(|n| (ObjectKind::MaterializedView, n)));
        items.extend(o.packages.into_iter().map(|n| (ObjectKind::Package, n)));
        items.extend(o.sequences.into_iter().map(|n| (ObjectKind::Sequence, n)));
        items.extend(o.synonyms.into_iter().map(|n| (ObjectKind::Synonym, n)));
        let pending = self.pending.take();
        self.items = items
            .into_iter()
            .map(|(k, n)| {
                let on = pending.as_ref().is_none_or(|p| p.iter().any(|o| o.kind == k && o.name == n));
                (k, n, on)
            })
            .collect();
    }

    /// Tick exactly these objects (once the list is there).
    pub fn select(&mut self, objects: Vec<DumpObject>) {
        for (k, n, on) in &mut self.items {
            *on = objects.iter().any(|o| o.kind == *k && o.name == *n);
        }
        if self.items.is_empty() {
            self.pending = Some(objects);
        }
    }

    /// The ticked objects; `None` = all of them, so that new ones are included.
    pub fn selection(&self) -> Option<Vec<DumpObject>> {
        if self.items.is_empty() {
            return self.pending.clone();
        }
        if self.items.iter().all(|i| i.2) {
            return None;
        }
        Some(self.items.iter().filter(|i| i.2).map(|(k, n, _)| DumpObject { kind: *k, name: n.clone() }).collect())
    }

    pub fn ticked(&self) -> usize {
        self.items.iter().filter(|i| i.2).count()
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, salt: &str, height: f32) {
        if self.task.is_running() {
            ui.spinner();
            return;
        }
        if let Some(e) = &self.error {
            ui.colored_label(theme::danger(), e);
            return;
        }
        ui.add(egui::TextEdit::singleline(&mut self.filter).hint_text(tr("Filter objects")).desired_width(f32::INFINITY));
        let needle = self.filter.to_lowercase();
        let shown = |n: &str| needle.is_empty() || n.to_lowercase().contains(&needle);
        ui.horizontal_wrapped(|ui| {
            if ui.small_button(tr("Select all")).clicked() {
                self.items.iter_mut().filter(|i| shown(&i.1)).for_each(|i| i.2 = true);
            }
            if ui.small_button(tr("Deselect all")).clicked() {
                self.items.iter_mut().filter(|i| shown(&i.1)).for_each(|i| i.2 = false);
            }
            let count = tr!("{ticked} of {count}", ticked = self.ticked(), count = self.items.len());
            ui.add(egui::Label::new(RichText::new(count).color(theme::muted(ui))).extend());
        });
        egui::ScrollArea::vertical().id_salt(salt).max_height(height).auto_shrink([false, true]).show(ui, |ui| {
            for kind in KINDS {
                let of_kind = |i: &(ObjectKind, String, bool)| i.0 == kind && shown(&i.1);
                let total = self.items.iter().filter(|i| of_kind(i)).count();
                if total == 0 {
                    continue;
                }
                let ticked = self.items.iter().filter(|i| of_kind(i) && i.2).count();
                let id = ui.make_persistent_id((salt, kind.keyword()));
                egui::collapsing_header::CollapsingState::load_with_default_open(ui.ctx(), id, kind == ObjectKind::Table)
                    .show_header(ui, |ui| {
                        let mut all = ticked == total;
                        let label = format!("{} ({total})", crate::i18n::tr_or(kind.plural()));
                        if ui.add(egui::Checkbox::new(&mut all, label).indeterminate(ticked > 0 && ticked < total)).changed() {
                            self.items.iter_mut().filter(|i| of_kind(i)).for_each(|i| i.2 = all);
                        }
                    })
                    .body(|ui| {
                        for i in self.items.iter_mut().filter(|i| of_kind(i)) {
                            ui.checkbox(&mut i.2, i.1.as_str());
                        }
                    });
            }
        });
    }
}

// ---------------------------------------------------------------------------
// Dump options
// ---------------------------------------------------------------------------

fn heading(ui: &mut egui::Ui, text: &str) {
    ui.add_space(6.0);
    ui.label(RichText::new(text).strong());
}

/// Every option of a dump, in SQLyog's groups. Only those that `engine` knows
/// are shown; `None` (not connected yet) shows all of them.
pub fn options_ui(ui: &mut egui::Ui, o: &mut DumpOptions, engine: Option<EngineKind>) {
    let mysql = matches!(engine, None | Some(EngineKind::MySql));
    let postgres = engine == Some(EngineKind::Postgres);
    // A schema is a user: the script neither creates nor drops it.
    let oracle = engine == Some(EngineKind::Oracle);
    let sqlite = engine == Some(EngineKind::Sqlite);
    heading(ui, tr("Export as SQL"));
    ui.horizontal_wrapped(|ui| {
        for (label, s, d) in [(tr("Structure and data"), true, true), (tr("Structure only"), true, false), (tr("Data only"), false, true)] {
            if ui.radio(o.structure == s && o.data == d, label).clicked() {
                (o.structure, o.data) = (s, d);
            }
        }
    });

    heading(ui, tr("Options having effect on source"));
    ui.horizontal_wrapped(|ui| {
        let snapshot = ui.checkbox(&mut o.single_transaction, tr("Single transaction"));
        if snapshot.on_hover_text(tr("Read every table from one consistent snapshot")).changed() && o.single_transaction {
            o.lock_tables = false;
        }
        if mysql {
            if ui.checkbox(&mut o.lock_tables, tr("Lock all tables for read")).changed() && o.lock_tables {
                o.single_transaction = false;
            }
            ui.checkbox(&mut o.flush_logs, tr("Flush logs before dump"));
            ui.checkbox(&mut o.flush_master_logs, tr("Flush master log"));
            ui.checkbox(&mut o.flush_slave_logs, tr("Flush slave logs"));
        }
    });

    heading(ui, tr("Options written to file"));
    ui.horizontal_wrapped(|ui| {
        if oracle {
            let text = tr("Include \"ALTER SESSION SET CURRENT_SCHEMA\"");
            ui.checkbox(&mut o.use_database, text).on_hover_text(tr("Without it the script runs in the schema that is signed in"));
        } else if !postgres && !sqlite {
            ui.checkbox(&mut o.use_database, tr("Include \"USE database\""));
        }
        if !sqlite && !oracle {
            let create = if postgres { tr("Include \"CREATE SCHEMA\"") } else { tr("Include \"CREATE DATABASE\"") };
            ui.checkbox(&mut o.create_database, create);
        }
        ui.checkbox(&mut o.add_drop, tr("Include \"DROP\" for tables and objects"));
        if mysql {
            ui.checkbox(&mut o.fk_checks_off, tr("Set FOREIGN_KEY_CHECKS=0"));
            ui.checkbox(&mut o.lock_inserts, tr("Add lock around INSERT statements"));
            ui.checkbox(&mut o.disable_keys, tr("Disable keys around INSERT statements"));
            ui.checkbox(&mut o.strip_definer, tr("Ignore DEFINER"));
        }
        ui.checkbox(&mut o.version_comment, tr("Write version and date comment"));
    });
    ui.horizontal_wrapped(|ui| {
        // Oracle takes one row per INSERT.
        if oracle {
            return;
        }
        ui.checkbox(&mut o.bulk_insert, tr("Create bulk INSERT statements"));
        ui.add_enabled_ui(o.bulk_insert, |ui| {
            let mut kb = (o.max_insert_bytes / 1024).max(1);
            ui.label(tr("max. size"));
            if ui.add(egui::DragValue::new(&mut kb).range(1..=16384).suffix(" KB")).changed() {
                o.max_insert_bytes = kb * 1024;
                o.rows_per_insert = usize::MAX;
            }
        });
    });
    if !sqlite && !oracle {
        let (label, warning) = if postgres {
            (tr("Include \"DROP SCHEMA\""), tr("Running the script deletes the whole schema first, with everything in it."))
        } else {
            (tr("Include \"DROP DATABASE\""), tr("Running the script deletes the whole database first, with everything in it."))
        };
        ui.checkbox(&mut o.drop_database, label);
        if o.drop_database {
            ui.colored_label(theme::danger(), warning);
        }
    }

    heading(ui, tr("Advanced"));
    ui.horizontal_wrapped(|ui| {
        ui.checkbox(&mut o.timestamp, tr("Prefix with timestamp"));
        ui.checkbox(&mut o.file_per_object, tr("One file per object"));
        ui.add_enabled(!o.zip, egui::Checkbox::new(&mut o.append, tr("Append to an existing file")));
        ui.checkbox(&mut o.abort_on_error, tr("Abort on error"));
    });
    ui.horizontal(|ui| {
        ui.label(tr("Compression"));
        if ui.radio(!o.gzip && !o.zip, tr("None")).clicked() {
            (o.gzip, o.zip) = (false, false);
        }
        if ui.radio(o.gzip, "gzip").clicked() {
            (o.gzip, o.zip) = (true, false);
        }
        if ui.radio(o.zip, "zip").clicked() {
            (o.gzip, o.zip, o.append) = (false, true, false);
        }
    });
}

/// File extension that goes with the compression of `o`.
fn extension(o: &DumpOptions) -> &'static str {
    if o.zip {
        ".zip"
    } else if o.gzip {
        ".sql.gz"
    } else {
        ".sql"
    }
}

/// `path` with its `.sql` / `.sql.gz` / `.zip` ending matching the options.
fn with_extension(path: &str, o: &DumpOptions) -> String {
    for ext in [".sql.gz", ".sql", ".zip"] {
        if let Some(stem) = path.strip_suffix(ext) {
            return format!("{stem}{}", extension(o));
        }
    }
    path.to_string()
}

// ---------------------------------------------------------------------------
// Tab
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Sub {
    Backup,
    Script,
    /// SQLite: copy of the database file.
    File,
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
    /// Objects of the single selected database.
    tree: ObjectTree,
    /// "Backup table": tick only these once the tree is there.
    tables_only: Option<BTreeSet<String>>,

    opts: DumpOptions,
    out_path: String,
    run: Option<DumpRun>,
    result: Option<Result<DumpStats, String>>,

    // Execute SQL script
    script_file: String,
    restore_target: RestoreTarget,
    new_db: String,
    continue_on_error: bool,
    log_errors: bool,
    error_log: String,
    confirm_restore: bool,
    restore_run: Option<RestoreRun>,
    restore_result: Option<Result<RestoreStats, String>>,

    // SQLite
    lite_task: Task<Result<String, String>>,
    lite_message: Option<Result<String, String>>,
    confirm_lite_restore: Option<PathBuf>,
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
            tree: ObjectTree::default(),
            tables_only: None,
            opts: DumpOptions::default(),
            out_path: String::new(),
            run: None,
            result: None,
            script_file: String::new(),
            restore_target: RestoreTarget::FromFile,
            new_db: String::new(),
            continue_on_error: false,
            log_errors: true,
            error_log: String::new(),
            confirm_restore: false,
            restore_run: None,
            restore_result: None,
            lite_task: Task::idle(),
            lite_message: None,
            confirm_lite_restore: None,
        }
    }

    /// Preselect these tables (and nothing else).
    pub fn select_tables(&mut self, t: Vec<String>) {
        if !t.is_empty() {
            self.tree.select(t.iter().map(|n| DumpObject { kind: ObjectKind::Table, name: n.clone() }).collect());
            self.tables_only = Some(t.into_iter().collect());
        }
    }

    /// Open on "Execute SQL script".
    pub fn show_script(&mut self) {
        self.sub = Sub::Script;
    }

    fn selected_dbs(&self) -> Vec<String> {
        self.dbs.iter().filter(|(_, on)| *on).map(|(n, _)| n.clone()).collect()
    }

    fn build_options(&self) -> DumpOptions {
        let mut o = self.opts.clone();
        o.databases = self.selected_dbs();
        o.objects = if o.databases.len() == 1 { self.tree.selection() } else { None };
        o
    }

    fn label(&self) -> String {
        let dbs = self.selected_dbs();
        match &self.tables_only {
            Some(t) if t.len() == 1 => t.iter().next().cloned().unwrap_or_default(),
            _ => file_label(&dbs, &self.server.name),
        }
    }

    fn kind(&self) -> EngineKind {
        self.server.session.kind()
    }

    fn load_databases(&mut self, ctx: &egui::Context) {
        let sess = self.server.session.clone();
        let kind = self.kind();
        self.db_loaded = true;
        self.db_task = runtime::spawn(ctx, async move {
            let mut c = sess.conn().await.map_err(|e| e.to_string())?;
            let list = c.list_databases().await.map_err(|e| e.to_string())?;
            // A SQLite dump covers the file of the connection.
            let own = |n: &String| !backup::is_system_database_for(kind, n) && (kind != EngineKind::Sqlite || n == "main");
            Ok(list.into_iter().map(|d| d.name).filter(own).collect())
        });
    }

    fn poll(&mut self, ctx: &egui::Context) {
        if let Some(r) = self.db_task.take() {
            match r {
                Ok(list) => {
                    let only = self.server.session.kind() == EngineKind::Sqlite;
                    self.dbs = list
                        .into_iter()
                        .map(|n| {
                            let on = only || self.database.as_deref() == Some(n.as_str());
                            (n, on)
                        })
                        .collect();
                    self.db_error = None;
                }
                Err(e) => self.db_error = Some(e),
            }
        }
        if let [db] = &self.selected_dbs()[..] {
            self.tree.load(ctx, &self.server, db);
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
        let path = PathBuf::from(self.out_path.trim());
        let sess = self.server.session.clone();
        let progress = Arc::new(Mutex::new(None));
        let cancel = CancelToken::new();
        let (p2, c2, rctx) = (progress.clone(), cancel.clone(), ctx.clone());
        self.result = None;
        let task = runtime::spawn(ctx, async move {
            let mut cb = move |p: DumpProgress| {
                if let Ok(mut g) = p2.lock() {
                    *g = Some(p);
                }
                rctx.request_repaint();
            };
            backup::dump_session_to_file(&sess, &opts, &path, &mut cb, &c2).await.map_err(|e| match e {
                sqlvanta_core::Error::Cancelled => tr("Cancelled").to_string(),
                e => e.to_string(),
            })
        });
        self.run = Some(DumpRun { task, progress, cancel });
    }

    fn start_restore(&mut self, ctx: &egui::Context) {
        let target = match &self.restore_target {
            _ if self.kind() == EngineKind::Sqlite => None,
            RestoreTarget::FromFile => None,
            RestoreTarget::Existing(d) => Some(d.clone()),
            RestoreTarget::New => Some(self.new_db.trim().to_string()),
        };
        let file = self.script_file.trim().to_string();
        let log = match self.error_log.trim() {
            "" => format!("{file}.errors.log"),
            l => l.to_string(),
        };
        let opts = RestoreOptions {
            target_database: target,
            continue_on_error: self.continue_on_error,
            total_bytes: None,
            error_log: self.log_errors.then(|| PathBuf::from(log)),
            exact_schema: false,
        };
        let path = PathBuf::from(file);
        let sess = self.server.session.clone();
        let progress = Arc::new(Mutex::new(None));
        let cancel = CancelToken::new();
        let (p2, c2, rctx) = (progress.clone(), cancel.clone(), ctx.clone());
        self.restore_result = None;
        let task = runtime::spawn(ctx, async move {
            let mut cb = move |p: RestoreProgress| {
                if let Ok(mut g) = p2.lock() {
                    *g = Some(p);
                }
                rctx.request_repaint();
            };
            backup::restore_session_file(&sess, &path, opts, &mut cb, &c2).await.map_err(|e| e.to_string())
        });
        self.restore_run = Some(RestoreRun { task, progress, cancel });
    }

    // ---------------------------------------------------------------- UI

    /// A job with the choices made on this screen.
    fn job(&self) -> Job {
        let o = self.build_options();
        let task = BackupTask {
            source: Endpoint::new(self.server.name.clone(), ""),
            databases: DbSelect::Named(o.databases.clone()),
            options: DumpOptions { databases: Vec::new(), timestamp: true, ..o },
            output_dir: PathBuf::from(self.out_path.trim()).parent().map(PathBuf::from).unwrap_or_default(),
            keep_last: 7,
        };
        Job::new(tr!("{label} backup", label = self.label()), JobTask::Backup(Box::new(task)))
    }

    fn backup_ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        let busy = self.run.is_some();
        ui.add_enabled_ui(!busy, |ui| {
            let height = (ui.available_height() - 190.0).max(220.0);
            let size = egui::vec2(ui.available_width(), height);
            ui.allocate_ui_with_layout(size, egui::Layout::left_to_right(egui::Align::Min), |ui| {
                ui.vertical(|ui| {
                    // Leaves the options room in a narrow window.
                    ui.set_width((size.x * 0.4).clamp(200.0, 300.0));
                    let what = if schemas(self.server.session.kind()) { tr("Schemas") } else { tr("Databases") };
                    ui.label(RichText::new(what).strong());
                    ui.horizontal(|ui| {
                        if ui.small_button(tr("All")).clicked() {
                            self.dbs.iter_mut().for_each(|d| d.1 = true);
                        }
                        if ui.small_button(tr("None")).clicked() {
                            self.dbs.iter_mut().for_each(|d| d.1 = false);
                        }
                        if self.db_task.is_running() {
                            ui.spinner();
                        }
                    });
                    if let Some(e) = &self.db_error {
                        ui.colored_label(theme::danger(), e);
                    }
                    egui::ScrollArea::vertical().id_salt("bk_dbs").max_height(120.0).auto_shrink([false, true]).show(ui, |ui| {
                        for (name, on) in &mut self.dbs {
                            ui.checkbox(on, name.as_str());
                        }
                    });
                    heading(ui, tr("Objects to export"));
                    if self.selected_dbs().len() == 1 {
                        self.tree.ui(ui, "bk_objects", (height - 210.0).max(140.0));
                    } else {
                        let one = noun(self.server.session.kind());
                        ui.label(
                            RichText::new(tr!("Every object. Select one {one} to choose objects.", one = one)).color(theme::muted(ui)),
                        );
                    }
                });
                ui.separator();
                ui.vertical(|ui| {
                    egui::ScrollArea::vertical().id_salt("bk_options").max_height(height).auto_shrink([false, true]).show(ui, |ui| {
                        let before = extension(&self.opts);
                        options_ui(ui, &mut self.opts, Some(self.server.session.kind()));
                        if extension(&self.opts) != before {
                            self.out_path = with_extension(&self.out_path, &self.opts);
                        }
                    });
                });
            });

            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.label(tr("Export to file"));
                ui.add(
                    egui::TextEdit::singleline(&mut self.out_path)
                        .desired_width((ui.available_width() - theme::button_room(ui, tr("Browse…"), 90.0)).max(120.0)),
                );
                if ui.button(tr("Browse…")).clicked() {
                    self.browse();
                }
            });
        });

        let options = self.build_options();
        let problem = if options.databases.is_empty() {
            Some(if schemas(self.kind()) { tr("Select at least one schema") } else { tr("Select at least one database") }.to_string())
        } else if options.objects.as_ref().is_some_and(Vec::is_empty) {
            Some(tr("Select at least one object").to_string())
        } else {
            options.validate().err().map(|e| e.to_string())
        };
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            if busy {
                if ui.button(tr("Stop")).clicked() {
                    if let Some(r) = &self.run {
                        r.cancel.cancel();
                    }
                }
            } else {
                let ok = problem.is_none();
                if ui.add_enabled(ok, egui::Button::new(tr("💾 Export"))).clicked() {
                    if self.out_path.trim().is_empty() {
                        self.browse();
                    }
                    if !self.out_path.trim().is_empty() {
                        self.start_backup(&ui.ctx().clone());
                    }
                }
                if ui.add_enabled(ok, egui::Button::new(tr("⏰ Schedule this backup…"))).clicked() {
                    ctx.push(Action::OpenTab(Box::new(SchedulesTab::editing(self.job()))));
                }
                if let Some(p) = &problem {
                    ui.label(RichText::new(p).color(theme::muted(ui)));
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
                    ui.label(format!("{}: {} {}", p.database, phase_name(p.phase), p.object));
                    ui.label(
                        RichText::new(tr!("{rows} rows · {human_bytes}", rows = p.rows, size = human_bytes(p.bytes)))
                            .color(theme::muted(ui)),
                    );
                }
                None => {
                    ui.add(egui::ProgressBar::new(0.0).animate(true));
                }
            }
        }
        match &self.result {
            Some(Ok(s)) => {
                ui.add_space(6.0);
                let kind = self.server.session.kind();
                let what = if schemas(kind) { tr("schema(s)") } else { tr("database(s)") };
                // Only MySQL has events.
                let events = if kind == EngineKind::MySql { tr!("{events} events, ", events = s.events) } else { String::new() };
                ui.colored_label(
                    theme::success(),
                    tr!("Backup written to {path}: {databases} {what}, {tables} tables, {rows} rows, {views} views, {routines} routines, {triggers} triggers, {events}{human_bytes} in {as_secs_f32}s", path = s.path.display(), databases = s.databases, what = what, tables = s.tables, rows = s.rows, views = s.views, routines = s.routines, triggers = s.triggers, events = events, size = human_bytes(s.bytes), seconds = format!("{:.1}", s.duration.as_secs_f32())),
                );
                if !s.warnings.is_empty() {
                    ui.label(RichText::new(tr("Warnings")).color(theme::warning()).strong());
                    for w in &s.warnings {
                        ui.label(RichText::new(w).color(theme::warning()));
                    }
                }
            }
            Some(Err(e)) => {
                ui.add_space(6.0);
                ui.colored_label(theme::danger(), e);
            }
            None => {}
        }
    }

    fn browse(&mut self) {
        let o = &self.opts;
        let name = backup::backup_file_name(&self.label(), false).replace(".sql", extension(o));
        let dlg = rfd::FileDialog::new().set_file_name(name);
        let dlg = if o.zip {
            dlg.add_filter("Zip", &["zip"])
        } else if o.gzip {
            dlg.add_filter("Gzip SQL", &["gz"])
        } else {
            dlg.add_filter("SQL", &["sql"])
        };
        if let Some(p) = dlg.save_file() {
            self.out_path = p.display().to_string();
        }
    }

    fn script_ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        let read_only = self.server.session.profile().read_only;
        let busy = self.restore_run.is_some();
        if read_only {
            ui.colored_label(theme::warning(), tr("This connection is read-only; executing a script is disabled."));
        }
        ui.add_enabled_ui(!busy && !read_only, |ui| {
            egui::Grid::new("rs_fields").num_columns(2).spacing([10.0, 8.0]).show(ui, |ui| {
                ui.label(tr("File to execute"));
                ui.horizontal(|ui| {
                    ui.add(egui::TextEdit::singleline(&mut self.script_file).desired_width(460.0));
                    if ui.button(tr("Browse…")).clicked() {
                        if let Some(p) = rfd::FileDialog::new().add_filter(tr("SQL script"), &["sql", "gz", "zip"]).pick_file() {
                            self.script_file = p.display().to_string();
                        }
                    }
                });
                ui.end_row();
                let kind = self.server.session.kind();
                let (target, new, name) = if schemas(kind) {
                    (tr("Target schema"), tr("New schema…"), tr("schema name"))
                } else {
                    (tr("Target database"), tr("New database…"), tr("database name"))
                };
                ui.label(target);
                ui.horizontal(|ui| {
                    if kind == EngineKind::Sqlite {
                        ui.label(tr("The database file of this connection"));
                        return;
                    }
                    let text = match &self.restore_target {
                        RestoreTarget::FromFile => tr("As named in the file").to_string(),
                        RestoreTarget::Existing(d) => d.clone(),
                        RestoreTarget::New => new.to_string(),
                    };
                    egui::ComboBox::from_id_salt("rs_target").selected_text(text).show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.restore_target, RestoreTarget::FromFile, tr("As named in the file"));
                        for (d, _) in &self.dbs {
                            ui.selectable_value(&mut self.restore_target, RestoreTarget::Existing(d.clone()), d);
                        }
                        // A new Oracle schema is a new user: the user manager makes it.
                        if kind != EngineKind::Oracle {
                            ui.selectable_value(&mut self.restore_target, RestoreTarget::New, new);
                        }
                    });
                    if self.restore_target == RestoreTarget::New {
                        ui.add(egui::TextEdit::singleline(&mut self.new_db).hint_text(name).desired_width(160.0));
                    }
                });
                ui.end_row();
                ui.label(tr("On error"));
                ui.checkbox(&mut self.continue_on_error, tr("Continue with the next statement"));
                ui.end_row();
                ui.checkbox(&mut self.log_errors, tr("Error log file"));
                ui.add_enabled(
                    self.log_errors,
                    egui::TextEdit::singleline(&mut self.error_log).desired_width(460.0).hint_text("<script>.errors.log"),
                );
                ui.end_row();
            });
        });
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            if busy {
                if ui.button(tr("Stop")).clicked() {
                    if let Some(r) = &self.restore_run {
                        r.cancel.cancel();
                    }
                }
            } else {
                let new_ok = self.restore_target != RestoreTarget::New || !self.new_db.trim().is_empty();
                let ok = !read_only && new_ok && !self.script_file.trim().is_empty();
                if ui.add_enabled(ok, egui::Button::new(tr("▶ Execute…"))).clicked() {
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
                    ui.label(tr!(
                        "{statements} statements · {errors} errors · {human_bytes} read",
                        statements = p.statements,
                        errors = p.errors,
                        size = human_bytes(p.bytes_read)
                    ));
                }
                None => {
                    ui.add(egui::ProgressBar::new(0.0).animate(true));
                }
            }
        }
        match &self.restore_result {
            Some(Ok(s)) => {
                ui.add_space(6.0);
                let colour = if s.ok() { theme::success() } else { theme::warning() };
                let state = if s.cancelled {
                    tr("Stopped")
                } else if s.aborted {
                    tr("Aborted at the first error")
                } else {
                    tr("Finished")
                };
                if s.rolled_back {
                    ui.colored_label(theme::warning(), tr("The script's transaction was rolled back: nothing was changed."));
                }
                ui.colored_label(
                    colour,
                    tr!(
                        "{state}: {statements} statements, {skipped} skipped, {failed} failed, {size} in {seconds}s",
                        state = state,
                        statements = s.statements,
                        skipped = s.skipped,
                        failed = s.error_count,
                        size = human_bytes(s.bytes_read),
                        seconds = format!("{:.1}", s.duration.as_secs_f32())
                    ),
                );
                if !s.failed.is_empty() {
                    ui.label(tr!("Failed statements (showing {count} of {error_count})", count = s.failed.len(), failed = s.error_count));
                    egui::ScrollArea::both().id_salt("rs_failed").max_height(240.0).show(ui, |ui| {
                        egui::Grid::new("rs_failed_grid").striped(true).num_columns(3).show(ui, |ui| {
                            ui.label(RichText::new("#").strong());
                            ui.label(RichText::new(tr("Statement")).strong());
                            ui.label(RichText::new(tr("Error")).strong());
                            ui.end_row();
                            for f in &s.failed {
                                ui.label(f.index.to_string());
                                ui.label(RichText::new(&f.sql).monospace());
                                ui.colored_label(theme::danger(), &f.error);
                                ui.end_row();
                            }
                        });
                    });
                }
            }
            Some(Err(e)) => {
                ui.add_space(6.0);
                ui.colored_label(theme::danger(), e);
            }
            None => {}
        }

        if self.confirm_restore {
            let what = noun(self.kind());
            let target = match &self.restore_target {
                _ if self.kind() == EngineKind::Sqlite => tr("its database file").to_string(),
                RestoreTarget::FromFile if schemas(self.kind()) => tr("the schemas named in the file").to_string(),
                RestoreTarget::FromFile => tr("the databases named in the file").to_string(),
                RestoreTarget::Existing(d) => format!("{what} '{d}'"),
                RestoreTarget::New if schemas(self.kind()) => tr!("the new schema '{name}'", name = self.new_db.trim()),
                RestoreTarget::New => tr!("the new database '{name}'", name = self.new_db.trim()),
            };
            let mut decision = None;
            egui::Modal::new(egui::Id::unique("rs_confirm")).show(ui.ctx(), |ui| {
                ui.set_max_width(480.0);
                ui.heading(tr("Execute SQL script?"));
                ui.label(tr!("The script '{script_file}' will be executed on {name} into {target}. Existing objects and rows can be dropped or overwritten. This cannot be undone.", script_file = self.script_file.trim(), name = self.server.name, target = target));
                ui.horizontal(|ui| {
                    if ui.button(RichText::new(tr("Execute")).color(theme::danger())).clicked() {
                        decision = Some(true);
                    }
                    if ui.button(tr("Cancel")).clicked() {
                        decision = Some(false);
                    }
                });
            });
            match decision {
                Some(true) => {
                    self.confirm_restore = false;
                    self.start_restore(&ui.ctx().clone());
                    ctx.push(Action::Refresh { server: self.server.id, database: None });
                }
                Some(false) => self.confirm_restore = false,
                None => {}
            }
        }
    }

    fn sqlite_ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        let read_only = self.server.session.profile().read_only;
        ui.label(tr("A file-level copy of the database (online backup API)."));
        ui.add_space(6.0);
        let busy = self.lite_task.is_running();
        ui.horizontal(|ui| {
            if ui.add_enabled(!busy, egui::Button::new(tr("💾 Back up to file…"))).clicked() {
                let name = format!("{}_{}.sqlite", file_label(&[], &self.server.name), chrono::Local::now().format("%Y%m%d_%H%M%S"));
                if let Some(p) = rfd::FileDialog::new().set_file_name(name).save_file() {
                    let sess = self.server.session.clone();
                    self.lite_message = None;
                    self.lite_task = runtime::spawn(ui.ctx(), async move {
                        let lite = sess.as_sqlite().ok_or(tr("Not a SQLite connection"))?;
                        lite.backup_to(&p).await.map_err(|e| e.to_string())?;
                        Ok(tr!("Backup written to {path}", path = p.display()))
                    });
                }
            }
            if ui
                .add_enabled(!busy && !read_only, egui::Button::new(RichText::new(tr("♻ Restore from file…")).color(theme::danger())))
                .clicked()
            {
                if let Some(p) = rfd::FileDialog::new().add_filter("SQLite", &["sqlite", "sqlite3", "db", "bak"]).pick_file() {
                    self.confirm_lite_restore = Some(p);
                }
            }
        });
        if read_only {
            ui.colored_label(theme::warning(), tr("This connection is read-only; restoring is disabled."));
        }
        if busy {
            ui.add(egui::ProgressBar::new(0.0).animate(true));
        }
        match &self.lite_message {
            Some(Ok(m)) => {
                ui.colored_label(theme::success(), m);
            }
            Some(Err(e)) => {
                ui.colored_label(theme::danger(), e);
            }
            None => {}
        }
        if let Some(p) = self.confirm_lite_restore.clone() {
            let mut decision = None;
            egui::Modal::new(egui::Id::unique("lite_confirm")).show(ui.ctx(), |ui| {
                ui.heading(tr("Restore SQLite database?"));
                ui.label(tr!(
                    "Everything currently in '{name}' will be replaced by the contents of {path}. This cannot be undone.",
                    name = self.server.name,
                    path = p.display()
                ));
                ui.horizontal(|ui| {
                    if ui.button(RichText::new(tr("Restore")).color(theme::danger())).clicked() {
                        decision = Some(true);
                    }
                    if ui.button(tr("Cancel")).clicked() {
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
                        let lite = sess.as_sqlite().ok_or(tr("Not a SQLite connection"))?;
                        lite.restore_from(&p).await.map_err(|e| e.to_string())?;
                        Ok(tr!("Restored from {path}", path = p.display()))
                    });
                    ctx.push(Action::Refresh { server, database: None });
                }
                Some(false) => self.confirm_lite_restore = None,
                None => {}
            }
        }
    }
}

/// Whether the engine's dumps are per schema.
fn schemas(kind: EngineKind) -> bool {
    matches!(kind, EngineKind::Postgres | EngineKind::Oracle)
}

fn noun(kind: EngineKind) -> &'static str {
    if schemas(kind) {
        tr("schema")
    } else {
        tr("database")
    }
}

/// Names that are part of the server, not of the user's data.
pub fn is_system_schema(name: &str) -> bool {
    backup::is_system_database(name)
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
        let what = if self.sub == Sub::Script { tr("Execute SQL script") } else { tr("Backup") };
        match &self.database {
            Some(d) => format!("{what} · {d}"),
            None => what.into(),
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
        let egui_ctx = ui.ctx().clone();
        if !self.db_loaded {
            self.load_databases(&egui_ctx);
        }
        self.poll(&egui_ctx);
        if self.run.is_some() || self.restore_run.is_some() {
            egui_ctx.request_repaint_after(std::time::Duration::from_millis(200));
        }
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.sub, Sub::Backup, tr("Backup as SQL dump"));
            ui.selectable_value(&mut self.sub, Sub::Script, tr("Execute SQL script"));
            if self.server.session.kind() == EngineKind::Sqlite {
                ui.selectable_value(&mut self.sub, Sub::File, tr("Database file copy"));
            }
        });
        ui.separator();
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| match self.sub {
            Sub::Backup => self.backup_ui(ui, ctx),
            Sub::Script => self.script_ui(ui, ctx),
            Sub::File => self.sqlite_ui(ui, ctx),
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

    #[test]
    fn extension_follows_compression() {
        let zip = DumpOptions { zip: true, ..Default::default() };
        assert_eq!(with_extension("a/b.sql.gz", &zip), "a/b.zip");
        assert_eq!(with_extension("b.zip", &DumpOptions::default()), "b.sql");
        assert_eq!(with_extension("b.txt", &zip), "b.txt");
    }

    #[test]
    fn a_table_backup_selects_only_that_table() {
        let mut tree = ObjectTree::default();
        tree.select(vec![DumpObject { kind: ObjectKind::Table, name: "a".into() }]);
        assert_eq!(tree.selection().unwrap().len(), 1, "before the list is loaded");
        tree.fill(DbObjects { views: vec!["a".into()], tables: vec![Default::default()], ..Default::default() });
        assert_eq!(tree.selection(), Some(vec![]), "the view of the same name is not the table");
    }
}
