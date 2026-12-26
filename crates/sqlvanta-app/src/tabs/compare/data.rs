//! Data synchronisation as a wizard: source and target, tables, options, run.

use crate::i18n::{mark, tr};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use egui::RichText;
use sqlvanta_core::compare::sync::{self, JobEnd, SyncJob, SyncProgress, SyncReport};
use sqlvanta_core::compare::TableSpec;
use sqlvanta_core::db::CancelToken;
use sqlvanta_core::jobs::{DataSyncTask, Endpoint, Job, Task as JobTask};
use uuid::Uuid;

use super::{confirm, Ends};
use crate::runtime::{self, Task};
use crate::tabs::schedules::SchedulesTab;
use crate::tabs::{Action, AppCtx};
use crate::theme;

const STEPS: [&str; 4] = [mark("1. Source and target"), mark("2. Tables"), mark("3. Options"), mark("4. Synchronize")];

struct Row {
    spec: TableSpec,
    checked: bool,
    in_target: bool,
}

#[derive(Default)]
struct Listed {
    source: Vec<String>,
    target: Vec<String>,
}

/// Columns of one source table and its primary key.
type Columns = (Vec<String>, Vec<String>);

#[derive(Clone, Copy, PartialEq, Default)]
enum SyncType {
    #[default]
    Direct,
    Script,
    Both,
}

struct Run {
    task: Task<Result<SyncReport, String>>,
    progress: Arc<Mutex<SyncProgress>>,
    cancel: CancelToken,
    executed: bool,
}

pub struct DataPane {
    step: usize,
    rows: Vec<Row>,
    listing: Task<Result<Listed, String>>,
    listed_for: Option<(Uuid, String, Uuid, String)>,
    cursor: Option<usize>,
    anchor: Option<usize>,
    columns: HashMap<String, Columns>,
    loading_columns: Task<Result<(String, Columns), String>>,
    all_tables: bool,
    two_way: bool,
    keep_extra: bool,
    kind: SyncType,
    script: String,
    log: String,
    chunk_rows: usize,
    transaction: bool,
    stop_on_error: bool,
    disable_fk: bool,
    run: Option<Run>,
    report: Option<(Result<SyncReport, String>, bool)>,
    ask: bool,
    error: Option<String>,
    refresh: Option<(Uuid, String)>,
    visual: Option<String>,
    /// A loaded job waiting for the table lists.
    job: Option<SyncJob>,
}

impl Default for DataPane {
    fn default() -> Self {
        Self {
            step: 0,
            rows: Vec::new(),
            listing: Task::idle(),
            listed_for: None,
            cursor: None,
            anchor: None,
            columns: HashMap::new(),
            loading_columns: Task::idle(),
            all_tables: false,
            two_way: false,
            keep_extra: true,
            kind: SyncType::default(),
            script: String::new(),
            log: String::new(),
            chunk_rows: 1000,
            transaction: true,
            stop_on_error: true,
            disable_fk: true,
            run: None,
            report: None,
            ask: false,
            error: None,
            refresh: None,
            visual: None,
            job: None,
        }
    }
}

/// Rows from the listed tables, in the order and with the settings of a job.
fn rows_from(listed: &Listed, job: Option<&SyncJob>) -> Vec<Row> {
    let row = |spec: TableSpec, checked| Row { in_target: listed.target.contains(&spec.table), spec, checked };
    let mut out: Vec<Row> = job
        .map(|j| j.tables.iter().filter(|s| listed.source.contains(&s.table)).map(|s| row(s.clone(), true)).collect())
        .unwrap_or_default();
    for t in &listed.source {
        if !out.iter().any(|r| &r.spec.table == t) {
            let checked = job.map_or(listed.target.contains(t), |j| j.all_tables);
            out.push(row(TableSpec { table: t.clone(), ..Default::default() }, checked));
        }
    }
    out
}

/// Shift+click: give every row between the two the same tick.
fn tick_range(rows: &mut [Row], from: usize, to: usize, on: bool) {
    let (a, b) = (from.min(to), from.max(to).min(rows.len().saturating_sub(1)));
    rows[a..=b].iter_mut().for_each(|r| r.checked = on);
}

impl DataPane {
    pub fn busy(&mut self) -> bool {
        self.run.as_mut().is_some_and(|r| r.task.working())
    }

    pub fn running(&self) -> bool {
        self.run.is_some()
    }

    pub fn take_refresh(&mut self) -> Option<(Uuid, String)> {
        self.refresh.take()
    }

    /// The table to open in the visual compare.
    pub fn take_visual(&mut self) -> Option<String> {
        self.visual.take()
    }

    fn load_tables(&mut self, egui_ctx: &egui::Context, ctx: &AppCtx, ends: &Ends) {
        let Some((s, t)) = ends.sessions(ctx) else { return };
        let (sdb, tdb) = (ends.source.db.clone(), ends.target.db.clone());
        self.listed_for = Some((ends.source.server, sdb.clone(), ends.target.server, tdb.clone()));
        self.rows.clear();
        self.columns.clear();
        self.cursor = None;
        self.listing = runtime::spawn(egui_ctx, async move {
            let names = |o: sqlvanta_core::db::meta::DbObjects| o.tables.into_iter().map(|t| t.name).collect();
            let mut a = s.conn().await.map_err(|e| e.to_string())?;
            let source = names(a.list_objects(&sdb).await.map_err(|e| e.to_string())?);
            let mut b = t.conn().await.map_err(|e| e.to_string())?;
            let target = names(b.list_objects(&tdb).await.map_err(|e| e.to_string())?);
            Ok(Listed { source, target })
        });
    }

    fn job(&self, ctx: &AppCtx, ends: &Ends, execute: bool) -> SyncJob {
        let end = |ep: &super::Endpoint| JobEnd { connection: ends.name(ctx, ep), database: ep.db.clone() };
        let path = |p: &str| (!p.trim().is_empty()).then(|| PathBuf::from(p.trim()));
        SyncJob {
            source: end(&ends.source),
            target: end(&ends.target),
            tables: self.rows.iter().filter(|r| r.checked || self.all_tables).map(|r| r.spec.clone()).collect(),
            all_tables: self.all_tables,
            two_way: self.two_way,
            delete_extra: !self.two_way && !self.keep_extra,
            chunk_rows: self.chunk_rows,
            execute: execute && self.kind != SyncType::Script,
            script: (execute && self.kind != SyncType::Direct).then(|| path(&self.script)).flatten(),
            log: execute.then(|| path(&self.log)).flatten(),
            transaction: self.transaction,
            stop_on_error: self.stop_on_error,
            disable_fk_checks: self.disable_fk,
        }
    }

    fn load_job(&mut self, egui_ctx: &egui::Context, ctx: &AppCtx, ends: &mut Ends, job: SyncJob) {
        let find = |end: &JobEnd| ctx.servers.values().find(|s| s.name == end.connection).map(|s| s.id);
        let (Some(s), Some(t)) = (find(&job.source), find(&job.target)) else {
            self.error = Some(tr!(
                "Connect to '{connection}' and '{connection2}' first, then load the job again.",
                connection = job.source.connection,
                connection2 = job.target.connection
            ));
            return;
        };
        ends.source = super::Endpoint { server: s, db: job.source.database.clone() };
        ends.target = super::Endpoint { server: t, db: job.target.database.clone() };
        (self.all_tables, self.two_way, self.keep_extra) = (job.all_tables, job.two_way, !job.delete_extra);
        (self.chunk_rows, self.transaction, self.stop_on_error, self.disable_fk) =
            (job.chunk_rows, job.transaction, job.stop_on_error, job.disable_fk_checks);
        self.kind = match (job.execute, &job.script) {
            (false, _) => SyncType::Script,
            (true, Some(_)) => SyncType::Both,
            (true, None) => SyncType::Direct,
        };
        let text = |p: &Option<PathBuf>| p.as_ref().map(|p| p.display().to_string()).unwrap_or_default();
        (self.script, self.log) = (text(&job.script), text(&job.log));
        self.job = Some(job);
        self.load_tables(egui_ctx, ctx, ends);
        self.step = 1;
        self.error = None;
    }

    fn start(&mut self, egui_ctx: &egui::Context, ctx: &AppCtx, ends: &Ends, execute: bool) {
        let Some((s, t)) = ends.sessions(ctx) else { return };
        let job = self.job(ctx, ends, execute);
        let progress = Arc::new(Mutex::new(SyncProgress::default()));
        let cancel = CancelToken::new();
        let (p, c, repaint) = (progress.clone(), cancel.clone(), egui_ctx.clone());
        let executed = job.execute;
        self.report = None;
        let task = runtime::spawn(egui_ctx, async move {
            sync::run(&s, &t, &job, &c, move |now| {
                if let Ok(mut g) = p.lock() {
                    *g = now;
                }
                repaint.request_repaint();
            })
            .await
            .map_err(|e| e.to_string())
        });
        self.run = Some(Run { task, progress, cancel, executed });
    }

    fn poll(&mut self, ends: &Ends) {
        if let Some(r) = self.listing.take() {
            match r {
                Ok(l) => self.rows = rows_from(&l, self.job.take().as_ref()),
                Err(e) => self.error = Some(e),
            }
        }
        if let Some(r) = self.loading_columns.take() {
            match r {
                Ok((t, c)) => {
                    self.columns.insert(t, c);
                }
                Err(e) => self.error = Some(e),
            }
        }
        if let Some(run) = &mut self.run {
            if let Some(r) = run.task.take() {
                if run.executed {
                    self.refresh = Some((ends.target.server, ends.target.db.clone()));
                }
                self.report = Some((r, run.executed));
                self.run = None;
            }
        }
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx, ends: &mut Ends, autorun: bool) {
        let egui_ctx = ui.ctx().clone();
        self.poll(ends);
        if self.run.is_some() {
            egui_ctx.request_repaint_after(std::time::Duration::from_millis(200));
        }
        ui.horizontal(|ui| {
            for (i, name) in STEPS.iter().enumerate() {
                let can = i == 0 || ends.ready();
                if ui.add_enabled(can, egui::Button::selectable(self.step == i, tr(name))).clicked() {
                    self.step = i;
                }
            }
        });
        ui.separator();
        if autorun && ends.ready() {
            self.load_tables(&egui_ctx, ctx, ends);
            self.step = 1;
        }
        let listed_for = (ends.source.server, ends.source.db.clone(), ends.target.server, ends.target.db.clone());
        if self.step > 0 && ends.ready() && self.listed_for.as_ref() != Some(&listed_for) && !self.listing.is_running() {
            self.load_tables(&egui_ctx, ctx, ends);
        }
        if let Some(e) = &self.error {
            ui.colored_label(theme::danger(), e);
        }
        egui::Panel::bottom(egui::Id::unique("ds_nav")).show(ui, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if ui.add_enabled(self.step > 0, egui::Button::new(tr("< Back"))).clicked() {
                    self.step -= 1;
                }
                if ui.add_enabled(self.step < 3 && ends.ready(), egui::Button::new(tr("Next >"))).clicked() {
                    self.step += 1;
                }
                ui.separator();
                let ready = ends.ready() && !self.rows.is_empty();
                if ui.add_enabled(ready, egui::Button::new(tr("Schedule…"))).on_hover_text(tr("Run this from a saved job")).clicked() {
                    let mut sync = self.job(ctx, ends, true);
                    sync.execute = self.kind != SyncType::Script;
                    sync.log = None; // Jobs keep their own log.
                    let end = |e: &JobEnd| Endpoint::new(e.connection.clone(), e.database.clone());
                    let name = tr!("{source} to {target}", source = sync.source.database, target = sync.target.database);
                    let task = DataSyncTask { source: end(&sync.source), target: end(&sync.target), sync };
                    let tab = SchedulesTab::editing(Job::new(name, JobTask::DataSync(Box::new(task))));
                    ctx.push(Action::OpenTab(Box::new(tab)));
                }
                if ui.button(tr("Load job file…")).clicked() {
                    if let Some(p) = rfd::FileDialog::new().add_filter(tr("Sync job"), &["json"]).pick_file() {
                        match SyncJob::load(&p) {
                            Ok(j) => self.load_job(&egui_ctx, ctx, ends, j),
                            Err(e) => self.error = Some(e.to_string()),
                        }
                    }
                }
                if ui.add_enabled(ends.ready() && !self.rows.is_empty(), egui::Button::new(tr("Save job file…"))).clicked() {
                    if let Some(p) =
                        rfd::FileDialog::new().set_file_name("data_sync.json").add_filter(tr("Sync job"), &["json"]).save_file()
                    {
                        let mut job = self.job(ctx, ends, true);
                        job.execute = self.kind != SyncType::Script;
                        match job.save(&p) {
                            Ok(()) => ctx.toasts.success(tr!("Saved {path}", path = p.display())),
                            Err(e) => ctx.toasts.error(tr!("Cannot save: {e}", e = e)),
                        }
                    }
                }
            });
        });
        egui::CentralPanel::default().show(ui, |ui| match self.step {
            0 => {
                if ends.ui(ui, ctx, |_| true) {
                    self.report = None;
                }
                ui.add_space(8.0);
                ui.label(
                    RichText::new(tr("The source holds the data to copy; the target is made to match it. \
                         Both must be the same kind of server. Tables are matched by name."))
                    .color(theme::muted(ui)),
                );
            }
            1 => self.tables_ui(ui, ctx, ends),
            2 => self.options_ui(ui),
            _ => self.run_ui(ui, ctx, ends),
        });
        if self.ask {
            let n = self.rows.iter().filter(|r| r.checked || self.all_tables).count();
            let extra = match (self.two_way, self.keep_extra) {
                (true, _) => tr!(" Rows are also copied back to '{db}'.", db = ends.source.db),
                (false, false) => tr(" Rows that exist only in the target are deleted.").into(),
                (false, true) => String::new(),
            };
            let text = tr!(
                "Rows in {n} table(s) of database '{db}' on {name} will be inserted and updated.{extra} This cannot be undone.",
                n = n,
                db = ends.target.db,
                name = ends.name(ctx, &ends.target),
                extra = extra
            );
            match confirm(&egui_ctx, "ds_confirm", tr("Synchronize now?"), &text, tr("Synchronize")) {
                Some(true) => {
                    self.ask = false;
                    self.start(&egui_ctx, ctx, ends, true);
                }
                Some(false) => self.ask = false,
                None => {}
            }
        }
    }

    fn tables_ui(&mut self, ui: &mut egui::Ui, ctx: &AppCtx, ends: &Ends) {
        if self.listing.is_running() {
            ui.spinner();
            return;
        }
        ui.horizontal_wrapped(|ui| {
            ui.checkbox(&mut self.all_tables, tr("Sync all tables in database (also tables added later)"));
            if ui.small_button(tr("Select all")).clicked() {
                self.rows.iter_mut().for_each(|r| r.checked = r.in_target);
            }
            if ui.small_button(tr("Deselect all")).clicked() {
                self.rows.iter_mut().for_each(|r| r.checked = false);
            }
            let up = self.cursor.is_some_and(|c| c > 0);
            if ui.add_enabled(up, egui::Button::new(tr("Move up")).small()).clicked() {
                if let Some(c) = self.cursor {
                    self.rows.swap(c, c - 1);
                    self.cursor = Some(c - 1);
                }
            }
            let down = self.cursor.is_some_and(|c| c + 1 < self.rows.len());
            if ui.add_enabled(down, egui::Button::new(tr("Move down")).small()).clicked() {
                if let Some(c) = self.cursor {
                    self.rows.swap(c, c + 1);
                    self.cursor = Some(c + 1);
                }
            }
            ui.label(RichText::new(tr("Shift+click selects a range")).color(theme::muted(ui)));
        });
        egui::Panel::left(egui::Id::unique("ds_tables")).resizable(true).default_size(280.0).show(ui, |ui| {
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                let shift = ui.input(|i| i.modifiers.shift);
                let mut range = None;
                for (i, r) in self.rows.iter_mut().enumerate() {
                    ui.horizontal(|ui| {
                        let mut on = r.checked || (self.all_tables && r.in_target);
                        if ui.add_enabled(r.in_target && !self.all_tables, egui::Checkbox::without_text(&mut on)).clicked() {
                            r.checked = on;
                            if let (true, Some(a)) = (shift, self.anchor) {
                                range = Some((a, i, on));
                            }
                            self.anchor = Some(i);
                            self.cursor = Some(i);
                        }
                        let mut name = RichText::new(&r.spec.table);
                        if !r.in_target {
                            name = name.color(theme::muted(ui));
                        }
                        let response = ui.selectable_label(self.cursor == Some(i), name);
                        let response = if r.in_target { response } else { response.on_hover_text(tr("Not in the target")) };
                        if response.clicked() {
                            if let (true, Some(a)) = (shift, self.anchor) {
                                range = Some((a, i, true));
                            }
                            self.anchor = Some(i);
                            self.cursor = Some(i);
                        }
                    });
                }
                if let Some((a, b, on)) = range {
                    tick_range(&mut self.rows, a, b, on);
                    self.rows.iter_mut().for_each(|r| r.checked &= r.in_target);
                }
            });
        });
        egui::CentralPanel::default().show(ui, |ui| self.table_settings(ui, ctx, ends));
    }

    /// Key columns, compare and copy columns and WHERE of the current table.
    fn table_settings(&mut self, ui: &mut egui::Ui, ctx: &AppCtx, ends: &Ends) {
        let Some(row) = self.cursor.and_then(|c| self.rows.get_mut(c)) else {
            ui.label(RichText::new(tr("Click a table to set its columns and WHERE condition.")).color(theme::muted(ui)));
            return;
        };
        let table = row.spec.table.clone();
        if !self.columns.contains_key(&table) && !self.loading_columns.is_running() && self.error.is_none() {
            if let Some((s, _)) = ends.sessions(ctx) {
                let (db, t) = (ends.source.db.clone(), table.clone());
                self.loading_columns = runtime::spawn(ui.ctx(), async move {
                    let mut c = s.conn().await.map_err(|e| e.to_string())?;
                    let cols = c.columns(&db, &t).await.map_err(|e| e.to_string())?;
                    let key = c.primary_key(&db, &t).await.map_err(|e| e.to_string())?;
                    Ok((t, (cols.into_iter().filter(|c| !c.is_generated()).map(|c| c.name).collect(), key)))
                });
            }
        }
        ui.horizontal(|ui| {
            ui.heading(&table);
            if ui.button(tr("Visual compare")).on_hover_text(tr("Compare this table row by row")).clicked() {
                self.visual = Some(table.clone());
            }
        });
        let Some((columns, key)) = self.columns.get(&table) else {
            ui.spinner();
            return;
        };
        ui.label(tr("WHERE (rows of the source to copy; with a condition nothing is deleted)"));
        ui.add(
            egui::TextEdit::singleline(&mut row.spec.where_clause)
                .hint_text(tr("for example: updated_at > '2026-01-01'"))
                .font(egui::TextStyle::Monospace)
                .desired_width(f32::INFINITY),
        );
        let spec = &mut row.spec;
        egui::ScrollArea::vertical().id_salt("ds_cols").auto_shrink([false, false]).show(ui, |ui| {
            egui::Grid::new("ds_cols_grid").striped(true).num_columns(4).spacing([24.0, 4.0]).show(ui, |ui| {
                for h in [tr("Column"), tr("Key"), tr("Compare"), tr("Copy")] {
                    ui.label(RichText::new(h).strong());
                }
                ui.end_row();
                for c in columns {
                    ui.label(c);
                    let is_key = if spec.key_columns.is_empty() { key.contains(c) } else { spec.key_columns.contains(c) };
                    let mut on = is_key;
                    if ui.checkbox(&mut on, "").changed() {
                        if spec.key_columns.is_empty() {
                            spec.key_columns = key.clone();
                        }
                        toggle_in(&mut spec.key_columns, c, on);
                    }
                    for list in [&mut spec.compare_columns, &mut spec.copy_columns] {
                        let mut on = is_key || list.is_empty() || list.contains(c);
                        if ui.add_enabled(!is_key, egui::Checkbox::without_text(&mut on)).changed() {
                            // An empty list means "all columns".
                            if list.is_empty() {
                                *list = columns.clone();
                            }
                            toggle_in(list, c, on);
                            if list.len() == columns.len() {
                                list.clear();
                            }
                        }
                    }
                    ui.end_row();
                }
            });
        });
    }

    fn options_ui(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            ui.label(RichText::new(tr("Synchronization option")).strong());
            ui.radio_value(&mut self.two_way, false, tr("One-way synchronization (the source is not changed)"));
            ui.indent("ds_one", |ui| {
                ui.add_enabled(
                    !self.two_way,
                    egui::Checkbox::new(&mut self.keep_extra, tr("Don't delete extra row(s) in Target database")),
                );
            });
            ui.radio_value(&mut self.two_way, true, tr("Two-way synchronization (the source wins when rows conflict)"));
            ui.add_space(8.0);
            ui.label(RichText::new(tr("Synchronization type")).strong());
            ui.radio_value(&mut self.kind, SyncType::Direct, tr("Direct synchronization"));
            ui.radio_value(&mut self.kind, SyncType::Script, tr("Generate SQL script for later execution"));
            ui.radio_value(&mut self.kind, SyncType::Both, tr("Both (synchronize and keep the script)"));
            let file = |ui: &mut egui::Ui, label: &str, value: &mut String, name: &str, enabled: bool| {
                ui.add_enabled_ui(enabled, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(label);
                        ui.add(egui::TextEdit::singleline(value).desired_width(360.0));
                        if ui.button(tr("Browse…")).clicked() {
                            if let Some(p) = rfd::FileDialog::new().set_file_name(name).save_file() {
                                *value = p.display().to_string();
                            }
                        }
                    });
                });
            };
            file(ui, tr("Script file"), &mut self.script, "data_sync.sql", self.kind != SyncType::Direct);
            file(ui, tr("Log file (optional)"), &mut self.log, "data_sync.log", true);
            ui.add_space(8.0);
            ui.label(RichText::new(tr("Advanced")).strong());
            ui.horizontal(|ui| {
                ui.label(tr("Rows per checksummed chunk"));
                ui.add(egui::DragValue::new(&mut self.chunk_rows).range(10..=100_000));
            });
            ui.checkbox(&mut self.transaction, tr("One transaction per table"));
            ui.checkbox(&mut self.stop_on_error, tr("Stop on the first error"));
            ui.checkbox(&mut self.disable_fk, tr("Set FOREIGN_KEY_CHECKS=0 on the server"));
            ui.label(
                RichText::new(tr("Between MySQL / MariaDB (or PostgreSQL) servers only the chunks whose checksums differ are read. \
                     Statements are batched below the server's max_allowed_packet."))
                .color(theme::muted(ui)),
            );
        });
    }

    fn run_ui(&mut self, ui: &mut egui::Ui, ctx: &AppCtx, ends: &Ends) {
        let tables = self.rows.iter().filter(|r| r.checked || (self.all_tables && r.in_target)).count();
        ui.label(tr!(
            "{mode} {source} ({source_server}) to {target} ({target_server}), {tables} table(s).",
            mode = if self.two_way { tr("Two-way:") } else { tr("One-way:") },
            source = ends.source.db,
            source_server = ends.name(ctx, &ends.source),
            target = ends.target.db,
            target_server = ends.name(ctx, &ends.target),
            tables = tables
        ));
        let ro_target = ends.read_only(ctx, &ends.target);
        let ro_source = self.two_way && ends.read_only(ctx, &ends.source);
        let writes = self.kind != SyncType::Script;
        let blocked = writes && (ro_target || ro_source);
        let need_script = self.kind != SyncType::Direct && self.script.trim().is_empty();
        ui.horizontal(|ui| {
            if let Some(run) = &self.run {
                if ui.button(tr("Stop")).clicked() {
                    run.cancel.cancel();
                }
                return;
            }
            let ok = tables > 0 && ends.ready() && !blocked && !need_script;
            let label = if writes { tr("Synchronize now…") } else { tr("Generate script") };
            if ui.add_enabled(ok, egui::Button::new(label)).clicked() {
                if writes {
                    self.ask = true;
                } else {
                    let egui_ctx = ui.ctx().clone();
                    self.start(&egui_ctx, ctx, ends, true);
                }
            }
            if ui.add_enabled(tables > 0 && ends.ready(), egui::Button::new(tr("Compare only"))).clicked() {
                let egui_ctx = ui.ctx().clone();
                self.start(&egui_ctx, ctx, ends, false);
            }
        });
        if blocked {
            ui.colored_label(theme::warning(), tr("A connection that would be written is read-only."));
        }
        if need_script {
            ui.colored_label(theme::warning(), tr("Choose the script file in step 3."));
        }
        if let Some(run) = &self.run {
            let p = run.progress.lock().map(|g| g.clone()).unwrap_or_default();
            let frac = p.done as f32 / p.total.max(1) as f32;
            ui.add(egui::ProgressBar::new(frac).text(tr!(
                "{table} ({done}/{total}), {rows} rows",
                table = p.table,
                done = p.done + 1,
                total = p.total,
                rows = p.rows
            )));
        }
        let Some((report, executed)) = &self.report else { return };
        let report = match report {
            Ok(r) => r,
            Err(e) => {
                ui.colored_label(theme::danger(), e);
                return;
            }
        };
        ui.separator();
        ui.label(match (executed, report.cancelled) {
            (_, true) => tr("Stopped."),
            (true, _) => tr("Synchronized:"),
            (false, _) => tr("Differences found (nothing was written to a database):"),
        });
        egui::ScrollArea::both().auto_shrink([false, false]).show(ui, |ui| {
            egui::Grid::new("ds_report").striped(true).num_columns(8).spacing([18.0, 4.0]).show(ui, |ui| {
                for h in
                    [tr("Table"), tr("Source rows"), tr("Insert"), tr("Update"), tr("Delete"), tr("To source"), tr("Same"), tr("Result")]
                {
                    ui.label(RichText::new(h).strong());
                }
                ui.end_row();
                for t in &report.tables {
                    if ui.link(&t.table).on_hover_text(tr("Open in visual compare")).clicked() {
                        self.visual = Some(t.table.clone());
                    }
                    for n in [t.source_rows, t.inserted, t.updated, t.deleted, t.to_source, t.same] {
                        ui.label(n.to_string());
                    }
                    if let Some(e) = t.errors.first() {
                        let text = if t.rolled_back { tr!("rolled back: {e}", e = e) } else { e.clone() };
                        ui.colored_label(theme::danger(), text).on_hover_text(t.errors.join("\n"));
                    } else if !t.note.is_empty() {
                        ui.colored_label(theme::warning(), &t.note);
                    } else if t.is_identical() {
                        ui.colored_label(theme::success(), "identical");
                    } else {
                        ui.colored_label(theme::success(), "ok");
                    }
                    ui.end_row();
                }
            });
        });
    }
}

fn toggle_in(list: &mut Vec<String>, item: &str, on: bool) {
    list.retain(|x| x != item);
    if on {
        list.push(item.to_string());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listed() -> Listed {
        let v = |s: &[&str]| s.iter().map(|x| x.to_string()).collect();
        Listed { source: v(&["a", "b", "c", "d"]), target: v(&["a", "b", "c"]) }
    }

    #[test]
    fn rows_follow_the_job_order() {
        let rows = rows_from(&listed(), None);
        assert_eq!(rows.iter().map(|r| r.checked).collect::<Vec<_>>(), [true, true, true, false]);
        let job =
            SyncJob { tables: vec![TableSpec { table: "c".into(), where_clause: "1".into(), ..Default::default() }], ..Default::default() };
        let rows = rows_from(&listed(), Some(&job));
        assert_eq!(rows.iter().map(|r| r.spec.table.as_str()).collect::<Vec<_>>(), ["c", "a", "b", "d"]);
        assert_eq!(rows.iter().map(|r| r.checked).collect::<Vec<_>>(), [true, false, false, false]);
    }

    #[test]
    fn shift_range_and_column_lists() {
        let mut rows = rows_from(&listed(), None);
        tick_range(&mut rows, 2, 0, false);
        assert_eq!(rows.iter().filter(|r| r.checked).count(), 0);
        let mut l = vec!["a".to_string(), "b".into()];
        toggle_in(&mut l, "a", false);
        toggle_in(&mut l, "c", true);
        assert_eq!(l, ["b", "c"]);
    }
}
