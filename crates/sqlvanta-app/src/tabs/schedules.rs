//! Scheduled jobs: the list, the editor for every job type and the background
//! [`Scheduler`] that runs due jobs while the application is open.

use crate::i18n::tr;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{Local, Weekday};
use egui::RichText;
use sqlvanta_core::backup::is_system_database_for;
use sqlvanta_core::compare::TableSpec;
use sqlvanta_core::db::CancelToken;
use sqlvanta_core::engine::Session;
use sqlvanta_core::io::import::{ImportFormat, ImportMode};
use sqlvanta_core::jobs::os::{self, Registration};
use sqlvanta_core::jobs::run::{self, RunOptions};
use sqlvanta_core::jobs::{
    self, BackupTask, DataSyncTask, DbSelect, Endpoint, ImportTask, Job, QueryTask, RunBy, Saved, SchemaSyncTask, Task as JobTask,
};
use sqlvanta_core::mail::{Mail, MailSettings, NotifyWhen, Security, SubjectDate};
use sqlvanta_core::msix::StorePackage;
use sqlvanta_core::profile::{profiles_from_env, EngineKind};
use sqlvanta_core::schedule::Schedule;
use sqlvanta_core::store::ProfileStore;

use super::backup::{is_system_schema, options_ui, ObjectTree};
use super::report::{query_ui, TestState};
use super::{AppCtx, ServerHandle, TabView};
use crate::runtime::{self, Task};
use crate::theme;
use crate::toast::Toasts;

const WEEKDAYS: [Weekday; 7] = [Weekday::Mon, Weekday::Tue, Weekday::Wed, Weekday::Thu, Weekday::Fri, Weekday::Sat, Weekday::Sun];

fn open_sessions(servers: &HashMap<uuid::Uuid, ServerHandle>) -> HashMap<String, Arc<Session>> {
    let sql = servers.values().filter(|s| s.session.kind().is_sql());
    sql.map(|s| (s.name.to_lowercase(), s.session.clone())).collect()
}

// ---------------------------------------------------------------------------
// Background scheduler
// ---------------------------------------------------------------------------

/// Runs the due jobs that the application is in charge of. It never asks for
/// passwords: a job waits until its connections are open or their passwords
/// can be looked up.
#[derive(Default)]
pub struct Scheduler {
    last_check: Option<Instant>,
    running: Task<Vec<(String, bool, String)>>,
    warned: HashSet<PathBuf>,
}

/// Can the job connect right now without asking?
fn ready(job: &Job, sessions: &HashMap<String, Arc<Session>>, data_dir: &Path) -> bool {
    job.task.endpoints().into_iter().all(|e| {
        sessions.contains_key(&e.connection.to_lowercase())
            || jobs::resolve(data_dir, e).is_ok_and(|r| r.password.is_some() || !r.profile.engine.is_networked())
    })
}

impl Scheduler {
    pub fn new() -> Self {
        Self::default()
    }

    /// Call once per frame; does real work at most once a minute.
    pub fn tick(&mut self, ctx: &egui::Context, servers: &HashMap<uuid::Uuid, ServerHandle>, data_dir: &Path, toasts: &mut Toasts) {
        for (name, ok, summary) in self.running.take().unwrap_or_default() {
            if ok {
                toasts.success(tr!("Scheduled job '{name}' finished: {summary}", name = name, summary = summary));
            } else {
                toasts.error(tr!("Scheduled job '{name}': {summary}", name = name, summary = summary));
            }
        }
        if self.running.is_running() {
            return;
        }
        if let Some(t) = self.last_check.filter(|t| t.elapsed() < Duration::from_secs(60)) {
            ctx.request_repaint_after(Duration::from_secs(60) - t.elapsed());
            return;
        }
        self.last_check = Some(Instant::now());
        ctx.request_repaint_after(Duration::from_secs(60));

        let Ok((saved, _)) = jobs::list(data_dir) else { return };
        let sessions = open_sessions(servers);
        let mut due = Vec::new();
        for s in saved {
            let is_due = s.job.enabled && s.job.run_by == RunBy::App && s.job.next_due(&s.state).is_some_and(|t| t <= Local::now());
            if !is_due {
                continue;
            }
            if ready(&s.job, &sessions, data_dir) {
                self.warned.remove(&s.path);
                due.push(s.path);
            } else if self.warned.insert(s.path) {
                toasts.warn(tr!("Connect to the server of '{name}' to run the scheduled job", name = s.job.name));
            }
        }
        if due.is_empty() {
            return;
        }
        let dir = data_dir.to_path_buf();
        self.running = runtime::spawn(ctx, async move {
            let mut done = Vec::new();
            for path in due {
                let name = path.file_stem().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                let opts = RunOptions { sessions: sessions.clone(), ..Default::default() };
                done.push(match run::run_file(&path, &dir, opts).await {
                    Ok(r) => (name, r.ok, r.summary),
                    Err(e) => (name, false, e.to_string()),
                });
            }
            done
        });
    }
}

// ---------------------------------------------------------------------------
// Editor
// ---------------------------------------------------------------------------

type Databases = Task<Result<Vec<String>, String>>;

#[derive(Default)]
struct Editor {
    job: Option<Job>,
    /// The saved file, if the job was saved once.
    path: Option<PathBuf>,
    /// The job as last saved.
    saved: Option<Job>,
    databases: HashMap<String, (Databases, Vec<String>)>,
    tree: ObjectTree,
    /// Apply the job's object selection to the tree once.
    tree_set: bool,
    tables_text: String,
    databases_text: String,
    passwords: [String; 2],
    smtp_password: String,
    mail_test: Task<Result<(), String>>,
    test: TestState,
    register: Option<Registration>,
    remove_registration: bool,
}

fn comma_list(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for d in text.split([',', '\n', ';']).map(str::trim).filter(|d| !d.is_empty()) {
        if !out.iter().any(|x| x == d) {
            out.push(d.to_string());
        }
    }
    out
}

fn schedule_ui(ui: &mut egui::Ui, schedule: &mut Option<Schedule>) {
    let label = |s: &Option<Schedule>| match s {
        None => tr("Only when I run it"),
        Some(Schedule::Hourly { .. }) => tr("Hourly"),
        Some(Schedule::Daily { .. }) => tr("Daily"),
        Some(Schedule::Weekly { .. }) => tr("Weekly"),
        Some(Schedule::EveryMinutes(_)) => tr("Every N minutes"),
    };
    ui.horizontal(|ui| {
        egui::ComboBox::from_id_salt("job_schedule").width(150.0).selected_text(label(schedule)).show_ui(ui, |ui| {
            for choice in [
                None,
                Some(Schedule::Hourly { minute: 0 }),
                Some(Schedule::Daily { hour: 2, minute: 0 }),
                Some(Schedule::Weekly { weekday: Weekday::Mon, hour: 2, minute: 0 }),
                Some(Schedule::EveryMinutes(60)),
            ] {
                if ui.selectable_label(label(schedule) == label(&choice), label(&choice)).clicked() && label(schedule) != label(&choice) {
                    *schedule = choice;
                }
            }
        });
        let time = |ui: &mut egui::Ui, hour: &mut u32, minute: &mut u32| {
            ui.label(tr("at"));
            ui.add(egui::DragValue::new(hour).range(0..=23));
            ui.label(":");
            ui.add(egui::DragValue::new(minute).range(0..=59));
        };
        match schedule {
            None => {}
            Some(Schedule::Hourly { minute }) => {
                ui.label(tr("at minute"));
                ui.add(egui::DragValue::new(minute).range(0..=59));
            }
            Some(Schedule::Daily { hour, minute }) => time(ui, hour, minute),
            Some(Schedule::Weekly { weekday, hour, minute }) => {
                egui::ComboBox::from_id_salt("job_weekday").width(70.0).selected_text(weekday.to_string()).show_ui(ui, |ui| {
                    for w in WEEKDAYS {
                        ui.selectable_value(weekday, w, w.to_string());
                    }
                });
                time(ui, hour, minute);
            }
            Some(Schedule::EveryMinutes(n)) => {
                ui.add(egui::DragValue::new(n).range(1..=525_600).suffix(tr(" min")));
            }
        }
    });
}

fn file_row(ui: &mut egui::Ui, value: &mut String, save: bool, filter: (&str, &[&str])) {
    ui.horizontal(|ui| {
        ui.add(egui::TextEdit::singleline(value).desired_width(420.0));
        if ui.button(tr("Browse…")).clicked() {
            let dlg = rfd::FileDialog::new().add_filter(filter.0, filter.1);
            if let Some(p) = if save { dlg.save_file() } else { dlg.pick_file() } {
                *value = p.display().to_string();
            }
        }
    });
}

impl Editor {
    fn open(job: Job, path: Option<PathBuf>) -> Self {
        let mut e = Editor { saved: path.is_some().then(|| job.clone()), path, ..Default::default() };
        match &job.task {
            JobTask::Backup(t) => {
                if let DbSelect::Named(l) = &t.databases {
                    e.databases_text = l.join(", ");
                }
            }
            JobTask::DataSync(t) => e.tables_text = t.sync.tables.iter().map(|s| s.table.as_str()).collect::<Vec<_>>().join(", "),
            _ => {}
        }
        e.job = Some(job);
        e
    }

    fn dirty(&self) -> bool {
        self.job != self.saved
    }

    /// The database names of a connected server, once loaded.
    fn databases_of(&mut self, egui: &egui::Context, ctx: &AppCtx, connection: &str) -> Vec<String> {
        let Some(server) = ctx.servers.values().find(|s| s.name.eq_ignore_ascii_case(connection)) else {
            return Vec::new();
        };
        let entry = self.databases.entry(connection.to_string()).or_insert_with(|| {
            let session = server.session.clone();
            let task = runtime::spawn(egui, async move {
                let mut c = session.conn().await.map_err(|e| e.to_string())?;
                let l = c.list_databases().await.map_err(|e| e.to_string())?;
                Ok(l.into_iter().map(|d| d.name).collect())
            });
            (task, Vec::new())
        });
        if let Some(Ok(list)) = entry.0.take() {
            entry.1 = list;
        }
        entry.1.clone()
    }

    /// Connection (and database) rows of the form grid.
    fn endpoint(&mut self, ui: &mut egui::Ui, ctx: &AppCtx, what: &str, e: &mut Endpoint, database: bool, connections: &[String]) {
        ui.label(tr!("{what} connection", what = what));
        ui.horizontal(|ui| {
            ui.add(egui::TextEdit::singleline(&mut e.connection).desired_width(232.0).hint_text(tr("saved connection or URL")));
            egui::ComboBox::from_id_salt((what, "conn")).width(20.0).selected_text("").show_ui(ui, |ui| {
                for c in connections {
                    ui.selectable_value(&mut e.connection, c.clone(), c);
                }
            });
        });
        ui.end_row();
        if database {
            let list = self.databases_of(ui.ctx(), ctx, &e.connection);
            ui.label(tr!("{what} database", what = what));
            ui.horizontal(|ui| {
                ui.add(egui::TextEdit::singleline(&mut e.database).desired_width(232.0));
                egui::ComboBox::from_id_salt((what, "db")).width(20.0).selected_text("").show_ui(ui, |ui| {
                    for d in list.iter().filter(|d| !is_system_schema(d)) {
                        ui.selectable_value(&mut e.database, d.clone(), d);
                    }
                });
            });
            ui.end_row();
        }
    }

    fn backup_ui(&mut self, ui: &mut egui::Ui, ctx: &AppCtx, t: &mut BackupTask, connections: &[String]) {
        egui::Grid::new("job_backup").num_columns(2).spacing([10.0, 6.0]).show(ui, |ui| {
            self.endpoint(ui, ctx, tr("Source"), &mut t.source, false, connections);
            let engine = ctx.servers.values().find(|s| s.name.eq_ignore_ascii_case(&t.source.connection)).map(|s| s.session.kind());
            ui.label(if engine == Some(EngineKind::Postgres) { tr("Schemas") } else { tr("Databases") });
            ui.vertical(|ui| {
                match engine {
                    // Only MySQL tells user data and the `mysql` database apart.
                    Some(EngineKind::Postgres | EngineKind::SqlServer | EngineKind::Sqlite) => {
                        let all = if engine == Some(EngineKind::Postgres) {
                            tr("All schemas, including new ones")
                        } else {
                            tr("All databases, including new ones")
                        };
                        if t.databases == DbSelect::All {
                            t.databases = DbSelect::AllUser;
                        }
                        ui.radio_value(&mut t.databases, DbSelect::AllUser, all);
                    }
                    _ => {
                        ui.radio_value(&mut t.databases, DbSelect::AllUser, tr("All user data (without mysql), including new databases"));
                        ui.radio_value(&mut t.databases, DbSelect::All, tr("All databases, including new ones"));
                    }
                }
                let named = matches!(t.databases, DbSelect::Named(_));
                let label = if engine == Some(EngineKind::Postgres) { tr("Selected schemas") } else { tr("Selected databases") };
                if ui.radio(named, label).clicked() && !named {
                    t.databases = DbSelect::Named(comma_list(&self.databases_text));
                }
                if let DbSelect::Named(list) = &mut t.databases {
                    let known = self.databases_of(ui.ctx(), ctx, &t.source.connection);
                    ui.horizontal(|ui| {
                        if ui
                            .add(egui::TextEdit::singleline(&mut self.databases_text).desired_width(320.0).hint_text(tr("db1, db2")))
                            .changed()
                        {
                            *list = comma_list(&self.databases_text);
                        }
                        ui.menu_button(tr("Pick…"), |ui| {
                            let own = |d: &&String| match engine {
                                None | Some(EngineKind::MySql) => !is_system_schema(d) || *d == "mysql",
                                Some(kind) => !is_system_database_for(kind, d),
                            };
                            for d in known.iter().filter(own) {
                                let mut on = list.contains(d);
                                if ui.checkbox(&mut on, d).changed() {
                                    if on {
                                        list.push(d.clone());
                                    } else {
                                        list.retain(|x| x != d);
                                    }
                                    self.databases_text = list.join(", ");
                                }
                            }
                        });
                    });
                }
            });
            ui.end_row();
            ui.label(tr("Output folder"));
            ui.horizontal(|ui| {
                let mut dir = t.output_dir.display().to_string();
                if ui.add(egui::TextEdit::singleline(&mut dir).desired_width(420.0)).changed() {
                    t.output_dir = dir.into();
                }
                if ui.button(tr("Browse…")).clicked() {
                    if let Some(p) = rfd::FileDialog::new().pick_folder() {
                        t.output_dir = p;
                    }
                }
            });
            ui.end_row();
            ui.label(tr("Keep last"));
            ui.add_enabled_ui(t.options.timestamp, |ui| {
                ui.horizontal(|ui| {
                    ui.add(egui::DragValue::new(&mut t.keep_last).range(0..=10_000));
                    ui.label(RichText::new(tr("timestamped backups (0 = keep all)")).color(theme::muted(ui)));
                });
            });
            ui.end_row();
        });

        // Choosing objects needs exactly one named, reachable database.
        let single = match &t.databases {
            DbSelect::Named(l) if l.len() == 1 => Some(l[0].clone()),
            _ => None,
        };
        let server = ctx.servers.values().find(|s| s.name.eq_ignore_ascii_case(&t.source.connection));
        match (&single, server) {
            (Some(db), Some(server)) => {
                let mut choose = t.options.objects.is_some() || self.tree_set;
                if ui.checkbox(&mut choose, tr("Export selected objects only")).changed() {
                    self.tree_set = choose;
                    if !choose {
                        t.options.objects = None;
                        self.tree = ObjectTree::default();
                    }
                }
                if choose {
                    if !self.tree_set {
                        self.tree.select(t.options.objects.clone().unwrap_or_default());
                        self.tree_set = true;
                    }
                    self.tree.load(ui.ctx(), server, db);
                    self.tree.ui(ui, "job_objects", 200.0);
                    t.options.objects = self.tree.selection();
                }
            }
            _ => match &t.options.objects {
                Some(o) => {
                    ui.label(tr!("{count} selected objects. Connect and pick one database to change them.", count = o.len()));
                    if single.is_none() && ui.button(tr("Export all objects instead")).clicked() {
                        t.options.objects = None;
                    }
                }
                None => {
                    let text = if server.is_some_and(|s| s.session.kind() == EngineKind::Postgres) {
                        tr("All objects. To choose some, pick one schema of a connected server.")
                    } else {
                        tr("All objects. To choose some, pick one database of a connected server.")
                    };
                    ui.label(RichText::new(text).color(theme::muted(ui)));
                }
            },
        }
        let engine = server.map(|s| s.session.kind());
        egui::CollapsingHeader::new(tr("Export options")).id_salt("job_dump_options").show(ui, |ui| options_ui(ui, &mut t.options, engine));
    }

    fn data_sync_ui(&mut self, ui: &mut egui::Ui, ctx: &AppCtx, t: &mut DataSyncTask, connections: &[String]) {
        egui::Grid::new("job_sync").num_columns(2).spacing([10.0, 6.0]).show(ui, |ui| {
            self.endpoint(ui, ctx, tr("Source"), &mut t.source, true, connections);
            self.endpoint(ui, ctx, tr("Target"), &mut t.target, true, connections);
            ui.label(tr("Tables"));
            let hint = tr("empty = every table, including new ones");
            if ui.add(egui::TextEdit::singleline(&mut self.tables_text).desired_width(420.0).hint_text(hint)).changed() {
                // Conditions and columns of tables that stay are kept.
                let old = std::mem::take(&mut t.sync.tables);
                let spec =
                    |table: String| old.iter().find(|s| s.table == table).cloned().unwrap_or(TableSpec { table, ..Default::default() });
                t.sync.tables = comma_list(&self.tables_text).into_iter().map(spec).collect();
                t.sync.all_tables = t.sync.tables.is_empty();
            }
            ui.end_row();
            let filtered = t.sync.tables.iter().filter(|s| !s.where_clause.trim().is_empty()).count();
            if filtered > 0 {
                ui.label("");
                ui.label(
                    RichText::new(trn!(
                        "{filtered} table(s) have a WHERE condition",
                        "{filtered} table(s) have a WHERE condition",
                        filtered,
                        filtered = filtered
                    ))
                    .color(theme::muted(ui)),
                );
                ui.end_row();
            }
            ui.label(tr("Rows per comparison step"));
            ui.add(egui::DragValue::new(&mut t.sync.chunk_rows).range(10..=100_000));
            ui.end_row();
            ui.label(tr("Script file"));
            let mut script = t.sync.script.as_ref().map(|p| p.display().to_string()).unwrap_or_default();
            file_row(ui, &mut script, true, ("SQL", &["sql"]));
            t.sync.script = (!script.trim().is_empty()).then(|| PathBuf::from(script.trim()));
            ui.end_row();
        });
        let o = &mut t.sync;
        ui.checkbox(&mut o.execute, tr("Synchronize the target (otherwise only compare and write the script)"));
        ui.checkbox(&mut o.two_way, tr("Two-way: also copy rows that exist only in the target to the source"));
        ui.add_enabled(!o.two_way, egui::Checkbox::new(&mut o.delete_extra, tr("Delete rows that exist only in the target")));
        ui.checkbox(&mut o.transaction, tr("One transaction per table"));
        ui.checkbox(&mut o.disable_fk_checks, tr("Disable foreign key checks"));
    }

    fn schema_sync_ui(&mut self, ui: &mut egui::Ui, ctx: &AppCtx, t: &mut SchemaSyncTask, connections: &[String]) {
        egui::Grid::new("job_schema").num_columns(2).spacing([10.0, 6.0]).show(ui, |ui| {
            self.endpoint(ui, ctx, tr("Source"), &mut t.source, true, connections);
            self.endpoint(ui, ctx, tr("Target"), &mut t.target, true, connections);
            ui.label(tr("Compare"));
            ui.horizontal(|ui| {
                let o = &mut t.options;
                ui.checkbox(&mut o.tables, tr("Tables"));
                ui.checkbox(&mut o.views, tr("Views"));
                ui.checkbox(&mut o.routines, tr("Routines"));
                ui.checkbox(&mut o.triggers, tr("Triggers"));
                ui.checkbox(&mut o.events, tr("Events"));
            });
            ui.end_row();
            ui.label(tr("Script file"));
            file_row(ui, &mut t.script_file, true, ("SQL", &["sql"]));
            ui.end_row();
        });
        ui.checkbox(&mut t.apply, tr("Synchronize the target (otherwise only compare and write the script)"));
        ui.checkbox(&mut t.include_drops, tr("Drop objects that exist only in the target"));
    }

    fn import_ui(&mut self, ui: &mut egui::Ui, ctx: &AppCtx, t: &mut ImportTask, connections: &[String]) {
        egui::Grid::new("job_import").num_columns(2).spacing([10.0, 6.0]).show(ui, |ui| {
            self.endpoint(ui, ctx, tr("Target"), &mut t.target, true, connections);
            ui.label(tr("Table"));
            ui.add(egui::TextEdit::singleline(&mut t.table).desired_width(232.0));
            ui.end_row();
            ui.label(tr("File"));
            let before = t.file.clone();
            file_row(
                ui,
                &mut t.file,
                false,
                (tr("Data files"), &["csv", "tsv", "txt", "json", "xml", "xlsx", "xlsm", "xlsb", "xls", "ods"]),
            );
            if t.file != before {
                if let Some(f) = ImportFormat::from_path(&t.file) {
                    t.source.format = f;
                }
            }
            ui.end_row();
            ui.label(tr("Existing rows"));
            egui::ComboBox::from_id_salt("job_import_mode").selected_text(crate::i18n::tr_or(t.options.mode.label())).show_ui(ui, |ui| {
                for m in ImportMode::ALL {
                    ui.selectable_value(&mut t.options.mode, m, crate::i18n::tr_or(m.label()));
                }
            });
            ui.end_row();
            if let Some(note) = t.options.mode.limit_note() {
                ui.label("");
                ui.label(note);
                ui.end_row();
            }
            match t.source.format {
                ImportFormat::Csv => {
                    ui.label(tr("Fields separated by"));
                    ui.horizontal(|ui| {
                        let mut d = t.source.delimiter.replace('\t', "\\t");
                        if ui.add(egui::TextEdit::singleline(&mut d).desired_width(40.0)).changed() && !d.is_empty() {
                            t.source.delimiter = d.replace("\\t", "\t");
                        }
                        ui.checkbox(&mut t.source.has_header, tr("First row holds the column names"));
                    });
                    ui.end_row();
                }
                ImportFormat::Xml => {
                    ui.label(tr("Tag of a row"));
                    ui.add(egui::TextEdit::singleline(&mut t.source.row_tag).desired_width(120.0));
                    ui.end_row();
                }
                _ => {}
            }
        });
        ui.checkbox(&mut t.truncate, tr("Empty the table first"));
        ui.checkbox(&mut t.options.disable_fk_checks, tr("Disable foreign key checks"));
    }

    fn mail_ui(&mut self, ui: &mut egui::Ui, m: &mut MailSettings, query: bool, toasts: &mut Toasts) {
        ui.horizontal(|ui| {
            ui.label(tr("Send mail"));
            egui::ComboBox::from_id_salt("job_mail_when").selected_text(crate::i18n::tr_or(m.when.label())).show_ui(ui, |ui| {
                // Only a query job has rows to go by.
                for w in NotifyWhen::ALL.into_iter().filter(|w| query || *w != NotifyWhen::OnRows) {
                    ui.selectable_value(&mut m.when, w, crate::i18n::tr_or(w.label()));
                }
            });
        });
        if m.when == NotifyWhen::Never {
            return;
        }
        let text = |ui: &mut egui::Ui, label: &str, value: &mut String, hint: &str| {
            ui.label(label);
            ui.add(egui::TextEdit::singleline(value).desired_width(320.0).hint_text(hint));
            ui.end_row();
        };
        egui::Grid::new("job_mail").num_columns(2).spacing([10.0, 6.0]).show(ui, |ui| {
            text(ui, tr("SMTP server"), &mut m.host, "smtp.example.com");
            ui.label(tr("Port and security"));
            ui.horizontal(|ui| {
                ui.add(egui::DragValue::new(&mut m.port).range(1..=65535));
                egui::ComboBox::from_id_salt("job_mail_security").selected_text(crate::i18n::tr_or(m.security.label())).show_ui(ui, |ui| {
                    for s in Security::ALL {
                        if ui.selectable_value(&mut m.security, s, crate::i18n::tr_or(s.label())).clicked() {
                            m.port = match s {
                                Security::Tls => 465,
                                Security::StartTls => 587,
                                Security::None => 25,
                            };
                        }
                    }
                });
            });
            ui.end_row();
            text(ui, tr("SMTP user"), &mut m.user, tr("empty = no login"));
            if !m.user.is_empty() {
                ui.label(tr("SMTP password"));
                ui.horizontal(|ui| {
                    ui.add(egui::TextEdit::singleline(&mut self.smtp_password).password(true).desired_width(200.0));
                    if ui.add_enabled(!self.smtp_password.is_empty(), egui::Button::new(tr("Save in credential store"))).clicked() {
                        match jobs::secret::set(&m.secret_key(), &self.smtp_password) {
                            Ok(()) => {
                                self.smtp_password.clear();
                                toasts.success(tr("SMTP password stored"));
                            }
                            Err(e) => toasts.error(e.to_string()),
                        }
                    }
                });
                ui.end_row();
                text(ui, tr("…or environment variable"), &mut m.password_env, tr("name of a variable holding the password"));
            }
            text(ui, tr("From name"), &mut m.from_name, "");
            text(ui, tr("From e-mail"), &mut m.from_email, "");
            text(ui, tr("Reply-To"), &mut m.reply_to, "");
            text(ui, tr("To"), &mut m.to, tr("several: separate with , or ;"));
            text(ui, tr("Cc"), &mut m.cc, "");
            text(ui, tr("Bcc"), &mut m.bcc, "");
            text(ui, tr("Subject"), &mut m.subject, tr("empty = job name and result"));
            ui.label(tr("Date in subject"));
            egui::ComboBox::from_id_salt("job_mail_date").selected_text(crate::i18n::tr_or(m.subject_date.label())).show_ui(ui, |ui| {
                for d in SubjectDate::ALL {
                    ui.selectable_value(&mut m.subject_date, d, crate::i18n::tr_or(d.label()));
                }
            });
            ui.end_row();
        });
        if let Some(r) = self.mail_test.take() {
            match r {
                Ok(()) => toasts.success(tr("Test mail sent")),
                Err(e) => toasts.error(e),
            }
        }
        ui.horizontal(|ui| {
            if ui.add_enabled(!self.mail_test.is_running(), egui::Button::new(tr("Send test mail"))).clicked() {
                let settings = m.clone();
                let typed = (!self.smtp_password.is_empty()).then(|| zeroize::Zeroizing::new(self.smtp_password.clone()));
                self.mail_test = runtime::spawn(ui.ctx(), async move {
                    let password = match typed {
                        Some(p) => Some(p),
                        None => run::mail_password(&settings).map_err(|e| e.to_string())?,
                    };
                    let mail = Mail {
                        subject: settings.full_subject(tr("SQLvanta test mail")),
                        text: tr("The mail settings of the job work.").into(),
                        ..Default::default()
                    };
                    sqlvanta_core::mail::send(&settings, password.as_deref().map(String::as_str), &mail).await.map_err(|e| e.to_string())
                });
            }
            if self.mail_test.is_running() {
                ui.spinner();
            }
        });
    }

    /// Passwords a job needs when the application is closed.
    fn secrets_ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx, task: &mut JobTask) {
        let endpoints: Vec<&mut Endpoint> = match task {
            JobTask::Backup(t) => vec![&mut t.source],
            JobTask::DataSync(t) => vec![&mut t.source, &mut t.target],
            JobTask::SchemaSync(t) => vec![&mut t.source, &mut t.target],
            JobTask::Import(t) => vec![&mut t.target],
            JobTask::Query(t) => vec![&mut t.source],
        };
        ui.label(
            RichText::new(tr("A job that runs without you takes each password from the operating system's credential store or from an \
                 environment variable. It is never written to the job file."))
            .color(theme::muted(ui)),
        );
        egui::Grid::new("job_secrets").num_columns(2).spacing([10.0, 6.0]).show(ui, |ui| {
            for (i, e) in endpoints.into_iter().enumerate() {
                if e.connection.is_empty() {
                    continue;
                }
                ui.label(tr!("Password of {connection}", connection = e.connection));
                ui.horizontal(|ui| {
                    ui.add(egui::TextEdit::singleline(&mut self.passwords[i]).password(true).desired_width(160.0));
                    let profile = jobs::profile(ctx.data_dir, &e.connection);
                    if ui.add_enabled(!self.passwords[i].is_empty(), egui::Button::new(tr("Save in credential store"))).clicked() {
                        match profile.and_then(|(p, _)| jobs::secret::set(&jobs::secret_key(&p), &self.passwords[i])) {
                            Ok(()) => {
                                self.passwords[i].clear();
                                ctx.toasts.success(tr("Password stored"));
                            }
                            Err(e) => ctx.toasts.error(e.to_string()),
                        }
                    }
                    ui.label(tr("or variable"));
                    ui.add(egui::TextEdit::singleline(&mut e.password_env).desired_width(140.0));
                });
                ui.end_row();
            }
        });
    }

    fn save(&mut self, data_dir: &Path, toasts: &mut Toasts) -> Option<PathBuf> {
        let job = self.job.as_ref()?;
        match jobs::check_unattended(data_dir, job).and_then(|()| jobs::store(data_dir, job, self.path.as_deref())) {
            Ok(path) => {
                self.path = Some(path.clone());
                self.saved = Some(job.clone());
                Some(path)
            }
            Err(e) => {
                toasts.error(e.to_string());
                None
            }
        }
    }

    /// The form; true = close the editor.
    fn ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx, connections: &[String]) -> bool {
        let Some(mut job) = self.job.take() else { return true };
        let system = job.run_by == RunBy::System;
        let scheduler = if cfg!(windows) { tr("Windows Task Scheduler") } else { "cron" };
        ui.label(RichText::new(tr!("{task} job", task = crate::i18n::tr_or(job.task.label()))).strong());
        egui::Grid::new("job_common").num_columns(2).spacing([10.0, 6.0]).show(ui, |ui| {
            ui.label(tr("Name"));
            ui.add_enabled(!system, egui::TextEdit::singleline(&mut job.name).desired_width(280.0))
                .on_disabled_hover_text(tr!("Remove the job from {scheduler} to rename it", scheduler = scheduler));
            ui.end_row();
            ui.label(tr("Schedule"));
            schedule_ui(ui, &mut job.schedule);
            ui.end_row();
            ui.label(tr("On error"));
            ui.horizontal(|ui| {
                ui.radio_value(&mut job.abort_on_error, true, tr("Abort"));
                ui.radio_value(&mut job.abort_on_error, false, tr("Continue with the next item"));
            });
            ui.end_row();
            ui.label(tr("Log file"));
            ui.horizontal(|ui| {
                let hint = job.log_path(ctx.data_dir).display().to_string();
                ui.add(egui::TextEdit::singleline(&mut job.log_file).desired_width(420.0).hint_text(hint));
                if ui.button(tr("Browse…")).clicked() {
                    if let Some(mut p) = rfd::FileDialog::new().add_filter(tr("Log"), &["log", "txt"]).save_file() {
                        // Not every system's dialog adds it, and a name without one is refused.
                        if p.extension().is_none() {
                            p.set_extension("log");
                        }
                        job.log_file = p.display().to_string();
                    }
                }
            });
            ui.end_row();
            ui.label(tr("Enabled"));
            ui.checkbox(&mut job.enabled, tr("Run on schedule"));
            ui.end_row();
        });
        ui.separator();
        let abort = job.abort_on_error;
        match &mut job.task {
            JobTask::Backup(t) => self.backup_ui(ui, ctx, t, connections),
            JobTask::DataSync(t) => self.data_sync_ui(ui, ctx, t, connections),
            JobTask::SchemaSync(t) => self.schema_sync_ui(ui, ctx, t, connections),
            JobTask::Import(t) => self.import_ui(ui, ctx, t, connections),
            JobTask::Query(t) => {
                egui::Grid::new("job_query").num_columns(2).spacing([10.0, 6.0]).show(ui, |ui| {
                    self.endpoint(ui, ctx, tr("Query"), &mut t.source, true, connections);
                });
                query_ui(ui, t, &mut self.test, abort, ctx);
            }
        }
        ui.separator();
        let query = matches!(job.task, JobTask::Query(_));
        egui::CollapsingHeader::new(tr("E-mail notification"))
            .id_salt("job-mail")
            .default_open(job.mail.when != NotifyWhen::Never || query)
            .show(ui, |ui| self.mail_ui(ui, &mut job.mail, query, ctx.toasts));
        egui::CollapsingHeader::new(tr("Unattended passwords"))
            .id_salt("job-secrets")
            .default_open(system)
            .show(ui, |ui| self.secrets_ui(ui, ctx, &mut job.task));

        ui.add_space(8.0);
        let problem = job.validate().err().map(|e| e.to_string());
        self.job = Some(job);
        let mut close = false;
        ui.horizontal(|ui| {
            if ui.add_enabled(problem.is_none(), egui::Button::new(tr("Save"))).clicked() && self.save(ctx.data_dir, ctx.toasts).is_some() {
                ctx.toasts.success(tr("Job saved"));
                close = true;
            }
            if ui.button(tr("Cancel")).clicked() {
                close = true;
            }
            let scheduled = self.job.as_ref().is_some_and(|j| j.schedule.is_some());
            let button = egui::Button::new(tr!("Save and schedule with {scheduler}…", scheduler = scheduler));
            if ui.add_enabled(problem.is_none() && scheduled, button).clicked() {
                if let Some(path) = self.save(ctx.data_dir, ctx.toasts) {
                    self.prepare_registration(ctx, &path, false);
                }
            }
            if system && ui.button(tr!("Remove from {scheduler}…", scheduler = scheduler)).clicked() {
                if let Some(path) = self.path.clone() {
                    self.prepare_registration(ctx, &path, true);
                }
            }
            if cfg!(windows) && system && ui.button(tr("Open Task Scheduler")).clicked() {
                if let Err(e) = std::process::Command::new("cmd").args(["/C", "start", "", "taskschd.msc"]).spawn() {
                    ctx.toasts.error(e.to_string());
                }
            }
        });
        if let Some(p) = &problem {
            ui.label(RichText::new(p).color(theme::warning()));
        }
        if system {
            let note = tr!("{scheduler} runs this job. After changing its schedule or log file, schedule it again.", scheduler = scheduler);
            ui.label(RichText::new(note).color(theme::muted(ui)));
        }
        self.registration_dialog(ui.ctx(), ctx);
        close
    }

    fn prepare_registration(&mut self, ctx: &mut AppCtx, path: &Path, remove: bool) {
        let Some(job) = &self.job else { return };
        let cli = cli_path();
        if !remove && cli.symlink_metadata().is_err() {
            ctx.toasts.error(tr!("{path} is missing: it runs scheduled jobs", path = cli.display()));
            return;
        }
        // Task Scheduler needs a schedule even to describe a removal.
        let schedule = job.schedule.unwrap_or(Schedule::Daily { hour: 0, minute: 0 });
        match os::registration(&job.name, &cli, path, &job.log_path(ctx.data_dir), &schedule, remove) {
            Ok(r) => {
                self.register = Some(r);
                self.remove_registration = remove;
            }
            Err(e) => ctx.toasts.error(e.to_string()),
        }
    }

    /// Shows the exact command; nothing runs before the click.
    fn registration_dialog(&mut self, egui: &egui::Context, ctx: &mut AppCtx) {
        let Some(registration) = &self.register else { return };
        let mut decision = None;
        egui::Modal::new(egui::Id::unique("job_register")).show(egui, |ui| {
            ui.set_max_width(620.0);
            ui.heading(if self.remove_registration { tr("Remove the scheduled task?") } else { tr("Schedule the job?") });
            ui.label(tr("This changes the scheduled tasks of your user account. The command is:"));
            ui.add(egui::Label::new(RichText::new(&registration.shown).monospace()).wrap());
            ui.horizontal(|ui| {
                if ui.button(tr("Run this command")).clicked() {
                    decision = Some(true);
                }
                if ui.button(tr("Copy")).clicked() {
                    ui.ctx().copy_text(registration.shown.clone());
                }
                if ui.button(tr("Cancel")).clicked() {
                    decision = Some(false);
                }
            });
        });
        if decision == Some(true) {
            match registration.apply() {
                Ok(()) => {
                    if let Some(job) = &mut self.job {
                        job.run_by = if self.remove_registration { RunBy::App } else { RunBy::System };
                    }
                    self.save(ctx.data_dir, ctx.toasts);
                    ctx.toasts.success(tr("Done"));
                }
                Err(e) => ctx.toasts.error(e.to_string()),
            }
        }
        if decision.is_some() {
            self.register = None;
        }
    }
}

/// `sqlvanta-cli` beside the application. The program folder of a Store
/// package changes with every update, its command does not.
fn cli_path() -> PathBuf {
    let name = format!("sqlvanta-cli{}", std::env::consts::EXE_SUFFIX);
    if let Some(alias) = StorePackage::current().and_then(|p| p.alias(&name)) {
        return alias;
    }
    std::env::current_exe().map(|p| p.with_file_name(&name)).unwrap_or_else(|_| name.into())
}

// ---------------------------------------------------------------------------
// Tab
// ---------------------------------------------------------------------------

struct Running {
    path: PathBuf,
    cancel: CancelToken,
    task: Task<Result<(bool, String), String>>,
}

#[derive(Default)]
pub struct SchedulesTab {
    jobs: Vec<Saved>,
    loaded: bool,
    problems: Vec<String>,
    connections: Vec<String>,
    editor: Option<Editor>,
    running: Vec<Running>,
    delete: Option<PathBuf>,
    /// Name and text of the log being shown.
    log: Option<(String, String)>,
    /// Opened as the SQL scheduler and reporting tool.
    report: bool,
}

impl SchedulesTab {
    pub fn new() -> Self {
        Self::default()
    }

    /// Open with a new job in the editor.
    pub fn editing(job: Job) -> Self {
        Self { editor: Some(Editor::open(job, None)), ..Default::default() }
    }

    /// "Scheduled backups": a new backup job of one database.
    pub fn backup(connection: String, database: String) -> Self {
        let databases = if database.is_empty() { DbSelect::default() } else { DbSelect::Named(vec![database]) };
        let task = BackupTask { source: Endpoint::new(connection, ""), databases, ..Default::default() };
        Self::editing(Job::new(tr("Backup"), JobTask::Backup(Box::new(task))))
    }

    /// "SQL scheduler and reporting": a new query job.
    pub fn report(connection: String, database: String) -> Self {
        let task = QueryTask { source: Endpoint::new(connection, database), ..Default::default() };
        Self { report: true, ..Self::editing(Job::new(tr("Report"), JobTask::Query(Box::new(task)))) }
    }

    fn reload(&mut self, ctx: &AppCtx) {
        self.loaded = true;
        match jobs::list(ctx.data_dir) {
            Ok((jobs, problems)) => (self.jobs, self.problems) = (jobs, problems),
            Err(e) => self.problems = vec![e.to_string()],
        }
        // Scheduled jobs run SQL: other connections are left out.
        let mut profiles = ProfileStore::load(ctx.data_dir).map(|p| p.profiles).unwrap_or_default();
        profiles.extend(profiles_from_env().into_iter().map(|(p, _)| p));
        let mut names: Vec<String> = profiles.into_iter().filter(|p| p.engine.is_sql()).map(|p| p.name).collect();
        names.extend(ctx.servers.values().filter(|s| s.session.kind().is_sql()).map(|s| s.name.clone()));
        names.sort_by_key(|n| n.to_lowercase());
        names.dedup();
        self.connections = names;
    }

    fn poll(&mut self, ctx: &mut AppCtx) {
        let mut done = false;
        for r in &mut self.running {
            if let Some(result) = r.task.take() {
                done = true;
                match result {
                    Ok((true, s)) => ctx.toasts.success(tr!("Job finished: {s}", s = s)),
                    Ok((false, s)) => ctx.toasts.error(tr!("Job: {s}", s = s)),
                    Err(e) => ctx.toasts.error(e),
                }
            }
        }
        if done {
            self.running.retain(|r| r.task.is_running());
            self.reload(ctx);
        }
    }

    fn new_menu(&mut self, ui: &mut egui::Ui) {
        ui.menu_button(tr("➕ New job"), |ui| {
            let first = self.connections.first().cloned().unwrap_or_default();
            let at = || Endpoint::new(first.clone(), "");
            let tasks = [
                JobTask::Backup(Box::new(BackupTask { source: at(), ..Default::default() })),
                JobTask::DataSync(Box::new(DataSyncTask { source: at(), target: at(), ..Default::default() })),
                JobTask::SchemaSync(Box::new(SchemaSyncTask { source: at(), target: at(), ..Default::default() })),
                JobTask::Import(Box::new(ImportTask { target: at(), ..Default::default() })),
                JobTask::Query(Box::new(QueryTask { source: at(), ..Default::default() })),
            ];
            for task in tasks {
                if ui.button(crate::i18n::tr_or(task.label())).clicked() {
                    self.editor = Some(Editor::open(Job::new(task.label(), task), None));
                    ui.close();
                }
            }
        });
    }

    fn list_ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        ui.horizontal(|ui| {
            self.new_menu(ui);
            if ui.button(tr("Open job file…")).clicked() {
                if let Some(p) = rfd::FileDialog::new().add_filter(tr("SQLvanta job"), &[jobs::EXTENSION]).pick_file() {
                    match jobs::load(&p) {
                        Ok(job) => self.editor = Some(Editor::open(job, Some(p))),
                        Err(e) => ctx.toasts.error(e.to_string()),
                    }
                }
            }
            if ui.button(tr("⟳ Reload")).clicked() {
                self.reload(ctx);
            }
        });
        let note = tr("Jobs run here while SQLvanta is open, or with the application closed once scheduled with the operating system.");
        ui.label(RichText::new(note).small().color(theme::muted(ui)));
        for p in &self.problems {
            ui.colored_label(theme::danger(), p);
        }
        ui.separator();
        if self.jobs.is_empty() {
            ui.label(RichText::new(tr("No saved jobs yet.")).color(theme::muted(ui)));
            return;
        }

        let mut run_now = None;
        let mut edit = None;
        let mut log = None;
        let mut toggle = None;
        egui::ScrollArea::both().id_salt("job_list").auto_shrink([false, false]).show(ui, |ui| {
            egui::Grid::new("job_grid").striped(true).num_columns(8).spacing([14.0, 6.0]).show(ui, |ui| {
                for h in [tr("On"), tr("Name"), tr("Type"), tr("Schedule"), tr("Run by"), tr("Next"), "", tr("Last run")] {
                    ui.label(RichText::new(h).strong());
                }
                ui.end_row();
                for s in &self.jobs {
                    let j = &s.job;
                    let mut on = j.enabled;
                    if ui.checkbox(&mut on, "").changed() {
                        toggle = Some((s.path.clone(), on));
                    }
                    ui.label(&j.name).on_hover_text(s.path.display().to_string());
                    ui.label(crate::i18n::tr_or(j.task.label()));
                    ui.label(j.schedule.map(|s| s.describe()).unwrap_or_else(|| tr("Manual").into()));
                    ui.label(match j.run_by {
                        RunBy::App => tr("SQLvanta"),
                        RunBy::System => tr("System"),
                    });
                    let next = j.next_due(&s.state).filter(|_| j.enabled && j.run_by == RunBy::App);
                    ui.label(next.map(|t| t.format("%Y-%m-%d %H:%M").to_string()).unwrap_or_else(|| "—".into()));
                    ui.horizontal(|ui| {
                        match self.running.iter().find(|r| r.path == s.path) {
                            Some(r) => {
                                if ui.button(tr("Stop")).clicked() {
                                    r.cancel.cancel();
                                }
                                ui.spinner();
                            }
                            None => {
                                if ui.button(tr("▶ Run now")).clicked() {
                                    run_now = Some(s.path.clone());
                                }
                            }
                        }
                        if ui.button(tr("Edit")).clicked() {
                            edit = Some((j.clone(), s.path.clone()));
                        }
                        if ui.button(tr("Log")).clicked() {
                            log = Some((j.name.clone(), j.log_path(ctx.data_dir)));
                        }
                        if ui.button(tr("Delete")).clicked() {
                            self.delete = Some(s.path.clone());
                        }
                    });
                    match s.state.last_run {
                        Some(t) => {
                            let text = format!("{}  {}", t.with_timezone(&Local).format("%Y-%m-%d %H:%M"), s.state.last_status);
                            let colour = if s.state.ok { theme::muted(ui) } else { theme::danger() };
                            ui.label(RichText::new(text).color(colour));
                        }
                        None => {
                            ui.label(RichText::new(tr("never")).color(theme::muted(ui)));
                        }
                    }
                    ui.end_row();
                }
            });
        });

        if let Some((path, on)) = toggle {
            if let Some(s) = self.jobs.iter_mut().find(|s| s.path == path) {
                s.job.enabled = on;
                if let Err(e) = jobs::save(&path, &s.job) {
                    ctx.toasts.error(e.to_string());
                }
            }
        }
        if let Some((job, path)) = edit {
            self.editor = Some(Editor::open(job, Some(path)));
        }
        if let Some((name, path)) = log {
            let text = std::fs::read_to_string(&path).unwrap_or_else(|_| tr!("No log yet at {path}", path = path.display()));
            let lines: Vec<&str> = text.lines().collect();
            self.log = Some((name, lines[lines.len().saturating_sub(500)..].join("\n")));
        }
        if let Some(path) = run_now {
            let cancel = CancelToken::new();
            let opts = RunOptions { sessions: open_sessions(ctx.servers), cancel: cancel.clone(), ..Default::default() };
            let (file, dir) = (path.clone(), ctx.data_dir.to_path_buf());
            let task = runtime::spawn(ui.ctx(), async move {
                let r = run::run_file(&file, &dir, opts).await.map_err(|e| e.to_string())?;
                Ok((r.ok, r.summary))
            });
            self.running.push(Running { path, cancel, task });
        }
    }

    fn dialogs(&mut self, egui: &egui::Context, ctx: &mut AppCtx) {
        if let Some((name, text)) = &self.log {
            let mut close = false;
            egui::Modal::new(egui::Id::unique("job_log")).show(egui, |ui| {
                ui.set_width(720.0);
                ui.heading(tr!("Log of {name}", name = name));
                egui::ScrollArea::both().max_height(420.0).stick_to_bottom(true).auto_shrink([false, true]).show(ui, |ui| {
                    ui.add(egui::Label::new(RichText::new(text).monospace()).extend());
                });
                ui.horizontal(|ui| {
                    close = ui.button(tr("Close")).clicked();
                    if ui.button(tr("Copy")).clicked() {
                        ui.ctx().copy_text(text.clone());
                    }
                });
            });
            if close {
                self.log = None;
            }
        }

        let Some(path) = self.delete.clone() else { return };
        let Some(s) = self.jobs.iter().find(|s| s.path == path) else {
            self.delete = None;
            return;
        };
        let task = (s.job.run_by == RunBy::System).then(|| {
            let schedule = s.job.schedule.unwrap_or(Schedule::Daily { hour: 0, minute: 0 });
            os::registration(&s.job.name, &cli_path(), &path, &s.job.log_path(ctx.data_dir), &schedule, true)
        });
        let mut decision = None;
        egui::Modal::new(egui::Id::unique("job_delete")).show(egui, |ui| {
            ui.set_max_width(560.0);
            ui.heading(tr("Delete job?"));
            ui.label(tr!("The job '{name}' and its file will be removed. Backups and logs are kept.", name = s.job.name));
            if let Some(Ok(r)) = &task {
                ui.label(tr("Its scheduled task is removed too:"));
                ui.label(RichText::new(&r.shown).monospace());
            }
            ui.horizontal(|ui| {
                if ui.button(RichText::new(tr("Delete")).color(theme::danger())).clicked() {
                    decision = Some(true);
                }
                if ui.button(tr("Cancel")).clicked() {
                    decision = Some(false);
                }
            });
        });
        if decision == Some(true) {
            if let Some(Err(e)) = task.map(|r| r.and_then(|r| r.apply())) {
                ctx.toasts.error(tr!("The scheduled task was not removed: {e}", e = e));
            }
            if let Err(e) = jobs::delete(&path) {
                ctx.toasts.error(e.to_string());
            }
        }
        if decision.is_some() {
            self.delete = None;
            self.reload(ctx);
        }
    }
}

impl TabView for SchedulesTab {
    fn busy(&mut self) -> bool {
        self.running.iter_mut().any(|r| r.task.working())
    }
    fn title(&self) -> String {
        if self.report {
            tr("SQL scheduler and reporting").into()
        } else {
            tr("Scheduled jobs").into()
        }
    }
    fn icon(&self) -> crate::icons::Icon {
        crate::icons::Icon::Clock
    }
    fn key(&self) -> Option<String> {
        // A tab opened to create a job must not be swallowed by an open list.
        (self.editor.is_none() && !self.report).then(|| "schedules".into())
    }
    fn dirty(&self) -> bool {
        !self.running.is_empty() || self.editor.as_ref().is_some_and(|e| e.path.is_some() && e.dirty())
    }

    fn ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        if !self.loaded {
            self.reload(ctx);
        }
        self.poll(ctx);
        let egui_ctx = ui.ctx().clone();
        if !self.running.is_empty() {
            egui_ctx.request_repaint_after(Duration::from_millis(500));
        }
        ui.heading(if self.report { tr("SQL scheduler and reporting") } else { tr("Scheduled jobs") });
        if let Some(mut editor) = self.editor.take() {
            let close = egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| editor.ui(ui, ctx, &self.connections)).inner;
            if close {
                self.report = false;
                self.reload(ctx);
            } else {
                self.editor = Some(editor);
            }
        } else {
            self.list_ui(ui, ctx);
        }
        self.dialogs(&egui_ctx, ctx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_lists() {
        assert_eq!(comma_list("a, b\nc;;a , "), vec!["a", "b", "c"]);
        assert!(comma_list("  ").is_empty());
    }

    #[test]
    fn a_new_job_is_not_saved_yet() {
        let tab = SchedulesTab::report("Local".into(), "shop".into());
        assert_eq!(tab.key(), None);
        assert!(!tab.dirty());
        assert_eq!(SchedulesTab::new().key().as_deref(), Some("schedules"));
    }
}
