//! Scheduled backups: the editor tab and the background [`Scheduler`].

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{Local, Utc, Weekday};
use egui::RichText;
use sqlvanta_core::backup::{self, DumpOptions};
use sqlvanta_core::db::CancelToken;
use sqlvanta_core::engine::Session;
use sqlvanta_core::profile::ConnectionProfile;
use sqlvanta_core::schedule::{self, BackupJob, RunOutcome, Schedule, ScheduleStore};
use sqlvanta_core::store::ProfileStore;
use uuid::Uuid;

use super::{AppCtx, TabView};
use crate::runtime::{self, Task};
use crate::theme;
use crate::toast::Toasts;

const NOT_CONNECTED: &str = "profile is not connected";
const WEEKDAYS: [Weekday; 7] = [
    Weekday::Mon,
    Weekday::Tue,
    Weekday::Wed,
    Weekday::Thu,
    Weekday::Fri,
    Weekday::Sat,
    Weekday::Sun,
];

// ---------------------------------------------------------------------------
// Running a job
// ---------------------------------------------------------------------------

/// Dump the databases of `job` into `target` using a connected session.
async fn run_job(session: Arc<Session>, job: BackupJob, target: PathBuf) -> sqlvanta_core::Result<PathBuf> {
    let my = backup::mysql_session(&session)?;
    let opts = DumpOptions {
        databases: job.databases.clone(),
        gzip: job.compress,
        ..Default::default()
    };
    let cancel = CancelToken::new();
    backup::dump_to_file(my, &opts, &target, &mut |_| {}, &cancel).await?;
    Ok(target)
}

/// "Run now": dump, prune old files and return the status text.
async fn run_now(session: Arc<Session>, job: BackupJob) -> Result<String, String> {
    std::fs::create_dir_all(&job.output_dir).map_err(|e| format!("Cannot create {}: {e}", job.output_dir.display()))?;
    let target = job.target_path(Local::now());
    let path = run_job(session, job.clone(), target).await.map_err(|e| e.to_string())?;
    let file = path.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
    let pruned = schedule::prune_old_backups(&job.output_dir, &job.name, job.keep_last).unwrap_or_default();
    Ok(if pruned.is_empty() {
        format!("OK: {file}")
    } else {
        format!("OK: {file} ({} old removed)", pruned.len())
    })
}

// ---------------------------------------------------------------------------
// Background scheduler
// ---------------------------------------------------------------------------

/// Runs due backup jobs while the application is open. Only connected
/// profiles are used; the scheduler never asks for passwords.
pub struct Scheduler {
    last_check: Option<Instant>,
    running: Task<Vec<RunOutcome>>,
    warned: HashSet<Uuid>,
}

impl Default for Scheduler {
    fn default() -> Self {
        Self::new()
    }
}

impl Scheduler {
    pub fn new() -> Self {
        Self {
            last_check: None,
            running: Task::idle(),
            warned: HashSet::new(),
        }
    }

    /// Call once per frame; does real work at most once a minute.
    pub fn tick(&mut self, ctx: &egui::Context, servers: &HashMap<Uuid, super::ServerHandle>, data_dir: &Path, toasts: &mut Toasts) {
        if let Some(outcomes) = self.running.take() {
            for o in outcomes {
                match &o.result {
                    Ok(p) => toasts.success(format!(
                        "Scheduled backup '{}' finished: {}",
                        o.name,
                        p.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default()
                    )),
                    Err(e) if e.contains(NOT_CONNECTED) => {
                        toasts.warn(format!("{}: connect to the server to run the scheduled backup '{}'", e, o.name))
                    }
                    Err(e) => toasts.error(format!("Scheduled backup '{}' failed: {e}", o.name)),
                }
            }
        }
        if self.running.is_running() {
            return;
        }
        match self.last_check {
            Some(t) if t.elapsed() < Duration::from_secs(60) => {
                ctx.request_repaint_after(Duration::from_secs(60) - t.elapsed());
                return;
            }
            _ => {}
        }
        self.last_check = Some(Instant::now());
        ctx.request_repaint_after(Duration::from_secs(60));

        let Ok(mut store) = ScheduleStore::load(data_dir) else { return };
        let now = Local::now();
        let due: Vec<(Uuid, String)> = schedule::due_jobs(&store.jobs, now).iter().map(|j| (j.profile_id, j.name.clone())).collect();
        if due.is_empty() {
            return;
        }
        let mut sessions: HashMap<Uuid, Arc<Session>> = HashMap::new();
        for (pid, name) in &due {
            match servers.get(pid) {
                Some(s) => {
                    sessions.insert(*pid, s.session.clone());
                }
                None => {
                    // Warn once per job; the job is recorded as skipped by run_due below.
                    if self.warned.insert(*pid) {
                        toasts.warn(format!("Connect to the server of '{name}' to run the scheduled backup"));
                    }
                }
            }
        }
        if sessions.len() == due.len() {
            self.warned.clear();
        }
        self.running = runtime::spawn(ctx, async move {
            schedule::run_due(&mut store, now, move |job, target| {
                let session = sessions.get(&job.profile_id).cloned();
                async move {
                    match session {
                        Some(s) => run_job(s, job, target).await,
                        None => Err(sqlvanta_core::Error::invalid(NOT_CONNECTED)),
                    }
                }
            })
            .await
        });
    }
}

// ---------------------------------------------------------------------------
// Editing model (UI independent)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ScheduleKind {
    Hourly,
    Daily,
    Weekly,
    Every,
}

impl ScheduleKind {
    const ALL: [ScheduleKind; 4] = [ScheduleKind::Hourly, ScheduleKind::Daily, ScheduleKind::Weekly, ScheduleKind::Every];
    fn label(self) -> &'static str {
        match self {
            ScheduleKind::Hourly => "Hourly",
            ScheduleKind::Daily => "Daily",
            ScheduleKind::Weekly => "Weekly",
            ScheduleKind::Every => "Every N minutes",
        }
    }
}

/// Form state of a job being created or edited.
#[derive(Clone, Debug)]
pub struct Draft {
    pub id: Option<Uuid>,
    pub name: String,
    pub profile_id: Option<Uuid>,
    /// Database names separated by commas or new lines.
    pub databases: String,
    pub output_dir: String,
    pub kind: ScheduleKind,
    pub hour: u32,
    pub minute: u32,
    pub weekday: Weekday,
    pub every: u32,
    pub keep_last: usize,
    pub compress: bool,
    pub enabled: bool,
}

impl Default for Draft {
    fn default() -> Self {
        Self {
            id: None,
            name: String::new(),
            profile_id: None,
            databases: String::new(),
            output_dir: String::new(),
            kind: ScheduleKind::Daily,
            hour: 2,
            minute: 0,
            weekday: Weekday::Mon,
            every: 60,
            keep_last: 7,
            compress: true,
            enabled: true,
        }
    }
}

pub fn parse_databases(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for d in text.split([',', '\n', ';']).map(str::trim).filter(|d| !d.is_empty()) {
        if !out.iter().any(|x| x == d) {
            out.push(d.to_string());
        }
    }
    out
}

impl Draft {
    pub fn from_job(j: &BackupJob) -> Self {
        let mut d = Draft {
            id: Some(j.id),
            name: j.name.clone(),
            profile_id: Some(j.profile_id),
            databases: j.databases.join(", "),
            output_dir: j.output_dir.display().to_string(),
            keep_last: j.keep_last,
            compress: j.compress,
            enabled: j.enabled,
            ..Default::default()
        };
        match j.schedule {
            Schedule::Hourly { minute } => {
                d.kind = ScheduleKind::Hourly;
                d.minute = minute;
            }
            Schedule::Daily { hour, minute } => {
                d.kind = ScheduleKind::Daily;
                d.hour = hour;
                d.minute = minute;
            }
            Schedule::Weekly { weekday, hour, minute } => {
                d.kind = ScheduleKind::Weekly;
                d.weekday = weekday;
                d.hour = hour;
                d.minute = minute;
            }
            Schedule::EveryMinutes(n) => {
                d.kind = ScheduleKind::Every;
                d.every = n;
            }
        }
        d
    }

    pub fn schedule(&self) -> Schedule {
        match self.kind {
            ScheduleKind::Hourly => Schedule::Hourly { minute: self.minute },
            ScheduleKind::Daily => Schedule::Daily { hour: self.hour, minute: self.minute },
            ScheduleKind::Weekly => Schedule::Weekly { weekday: self.weekday, hour: self.hour, minute: self.minute },
            ScheduleKind::Every => Schedule::EveryMinutes(self.every),
        }
    }

    /// Build the job; `existing` keeps the bookkeeping fields of an edited job.
    pub fn to_job(&self, existing: Option<&BackupJob>) -> Result<BackupJob, String> {
        let profile = self.profile_id.ok_or("Choose a connection")?;
        if self.name.trim().is_empty() {
            return Err("A backup job needs a name".into());
        }
        let dbs = parse_databases(&self.databases);
        if dbs.is_empty() {
            return Err("Enter at least one database".into());
        }
        if self.output_dir.trim().is_empty() {
            return Err("Choose an output folder".into());
        }
        let schedule = self.schedule();
        schedule.validate().map_err(|e| e.to_string())?;
        let mut job = BackupJob::new(self.name.trim(), profile, dbs, PathBuf::from(self.output_dir.trim()), schedule);
        if let Some(old) = existing {
            job.id = old.id;
            job.created_at = old.created_at;
            job.last_run = old.last_run;
            job.last_status = old.last_status.clone();
        }
        job.keep_last = self.keep_last;
        job.compress = self.compress;
        job.enabled = self.enabled;
        Ok(job)
    }
}

/// Name, folder, schedule, retention: the part of the form shared with the
/// backup tab's "Schedule this backup" dialog.
pub fn schedule_fields(ui: &mut egui::Ui, d: &mut Draft) {
    egui::Grid::new("sched_fields").num_columns(2).spacing([10.0, 6.0]).show(ui, |ui| {
        ui.label("Name");
        ui.add(egui::TextEdit::singleline(&mut d.name).desired_width(280.0));
        ui.end_row();
        ui.label("Output folder");
        ui.horizontal(|ui| {
            ui.add(egui::TextEdit::singleline(&mut d.output_dir).desired_width(280.0));
            if ui.button("Browse…").clicked() {
                if let Some(p) = rfd::FileDialog::new().pick_folder() {
                    d.output_dir = p.display().to_string();
                }
            }
        });
        ui.end_row();
        ui.label("Schedule");
        ui.horizontal(|ui| {
            egui::ComboBox::from_id_salt("sched_kind").selected_text(d.kind.label()).show_ui(ui, |ui| {
                for k in ScheduleKind::ALL {
                    ui.selectable_value(&mut d.kind, k, k.label());
                }
            });
            match d.kind {
                ScheduleKind::Hourly => {
                    ui.label("at minute");
                    ui.add(egui::DragValue::new(&mut d.minute).range(0..=59));
                }
                ScheduleKind::Daily | ScheduleKind::Weekly => {
                    if d.kind == ScheduleKind::Weekly {
                        egui::ComboBox::from_id_salt("sched_wd").selected_text(d.weekday.to_string()).show_ui(ui, |ui| {
                            for w in WEEKDAYS {
                                ui.selectable_value(&mut d.weekday, w, w.to_string());
                            }
                        });
                    }
                    ui.label("at");
                    ui.add(egui::DragValue::new(&mut d.hour).range(0..=23));
                    ui.label(":");
                    ui.add(egui::DragValue::new(&mut d.minute).range(0..=59));
                }
                ScheduleKind::Every => {
                    ui.add(egui::DragValue::new(&mut d.every).range(1..=10080).suffix(" min"));
                }
            }
        });
        ui.end_row();
        ui.label("Keep last");
        ui.horizontal(|ui| {
            ui.add(egui::DragValue::new(&mut d.keep_last).range(0..=10000));
            ui.label(RichText::new("backups (0 = keep all)").color(theme::muted(ui)));
        });
        ui.end_row();
        ui.label("Options");
        ui.horizontal(|ui| {
            ui.checkbox(&mut d.compress, "Compress (.sql.gz)");
            ui.checkbox(&mut d.enabled, "Enabled");
        });
        ui.end_row();
    });
}

// ---------------------------------------------------------------------------
// Tab
// ---------------------------------------------------------------------------

pub struct SchedulesTab {
    store: Option<ScheduleStore>,
    profiles: Vec<ConnectionProfile>,
    draft: Option<Draft>,
    running: Vec<(Uuid, Task<Result<String, String>>)>,
    delete: Option<Uuid>,
    error: Option<String>,
}

impl Default for SchedulesTab {
    fn default() -> Self {
        Self::new()
    }
}

impl SchedulesTab {
    pub fn new() -> Self {
        Self {
            store: None,
            profiles: Vec::new(),
            draft: None,
            running: Vec::new(),
            delete: None,
            error: None,
        }
    }

    fn reload(&mut self, data_dir: &Path) {
        match ScheduleStore::load(data_dir) {
            Ok(s) => {
                self.store = Some(s);
                self.error = None;
            }
            Err(e) => self.error = Some(e.to_string()),
        }
        self.profiles = ProfileStore::load(data_dir).map(|p| p.profiles).unwrap_or_default();
    }

    fn profile_name(&self, id: Uuid) -> String {
        self.profiles.iter().find(|p| p.id == id).map(|p| p.name.clone()).unwrap_or_else(|| "(missing profile)".into())
    }

    fn poll(&mut self, ctx: &mut AppCtx) {
        let mut finished = Vec::new();
        for (id, t) in &mut self.running {
            if let Some(r) = t.take() {
                finished.push((*id, r));
            }
        }
        self.running.retain(|(_, t)| t.is_running());
        for (id, r) in finished {
            let status = match &r {
                Ok(s) => s.clone(),
                Err(e) => format!("Failed: {e}"),
            };
            match &r {
                Ok(s) => ctx.toasts.success(format!("Backup finished ({s})")),
                Err(e) => ctx.toasts.error(format!("Backup failed: {e}")),
            }
            // Reload so a concurrent scheduler write is not lost.
            if let Ok(mut s) = ScheduleStore::load(ctx.data_dir) {
                let _ = s.record(id, Utc::now(), status);
                self.store = Some(s);
            }
        }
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
    fn key(&self) -> Option<String> {
        Some("schedules".into())
    }

    fn ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        if self.store.is_none() && self.error.is_none() {
            self.reload(ctx.data_dir);
        }
        self.poll(ctx);
        let egui_ctx = ui.ctx().clone();
        if !self.running.is_empty() {
            egui_ctx.request_repaint_after(Duration::from_millis(500));
        }

        ui.horizontal(|ui| {
            ui.heading("Scheduled backups");
            if ui.button("➕ New job").clicked() {
                self.draft = Some(Draft { profile_id: self.profiles.first().map(|p| p.id), ..Default::default() });
            }
            if ui.button("⟳ Reload").clicked() {
                self.reload(ctx.data_dir);
            }
        });
        ui.label(
            RichText::new("Jobs run while SQLvanta is open and the job's connection is connected.")
                .small()
                .color(theme::muted(ui)),
        );
        if let Some(e) = &self.error {
            ui.colored_label(theme::DANGER, e);
        }
        ui.separator();

        let mut edit: Option<Uuid> = None;
        let mut run: Option<Uuid> = None;
        let mut toggle: Option<(Uuid, bool)> = None;
        let mut del: Option<Uuid> = None;
        if let Some(store) = &self.store {
            let names: HashMap<Uuid, String> = store.jobs.iter().map(|j| (j.id, self.profile_name(j.profile_id))).collect();
            let running: Vec<Uuid> = self.running.iter().map(|(id, _)| *id).collect();
            if store.jobs.is_empty() {
                ui.label(RichText::new("No scheduled backups yet.").color(theme::muted(ui)));
            }
            egui::ScrollArea::vertical().id_salt("sched_list").max_height(ui.available_height() * 0.5).show(ui, |ui| {
                egui::Grid::new("sched_grid").striped(true).num_columns(8).spacing([12.0, 6.0]).show(ui, |ui| {
                    for h in ["On", "Name", "Connection", "Databases", "Schedule", "Next", "Last run", ""] {
                        ui.label(RichText::new(h).strong());
                    }
                    ui.end_row();
                    for j in &store.jobs {
                        let mut on = j.enabled;
                        if ui.checkbox(&mut on, "").changed() {
                            toggle = Some((j.id, on));
                        }
                        ui.label(&j.name);
                        ui.label(&names[&j.id]);
                        ui.label(j.databases.join(", "));
                        ui.label(j.schedule.describe());
                        ui.label(if j.enabled { j.next_due().format("%Y-%m-%d %H:%M").to_string() } else { "—".into() });
                        let last = match (&j.last_run, &j.last_status) {
                            (Some(t), Some(s)) => format!("{}  {s}", t.with_timezone(&Local).format("%Y-%m-%d %H:%M")),
                            _ => "never".into(),
                        };
                        let failed = j.last_status.as_deref().is_some_and(|s| s.starts_with("Failed"));
                        ui.label(RichText::new(last).color(if failed { theme::DANGER } else { theme::muted(ui) }));
                        ui.horizontal(|ui| {
                            let busy = running.contains(&j.id);
                            if ui.add_enabled(!busy, egui::Button::new("▶ Run now")).clicked() {
                                run = Some(j.id);
                            }
                            if ui.button("✏").on_hover_text("Edit").clicked() {
                                edit = Some(j.id);
                            }
                            if ui.button("🗑").on_hover_text("Delete").clicked() {
                                del = Some(j.id);
                            }
                        });
                        ui.end_row();
                    }
                });
            });
        }

        if del.is_some() {
            self.delete = del;
        }
        if let Some((id, on)) = toggle {
            if let Some(s) = &mut self.store {
                if let Err(e) = s.set_enabled(id, on) {
                    ctx.toasts.error(e.to_string());
                }
            }
        }
        if let Some(id) = edit {
            self.draft = self.store.as_ref().and_then(|s| s.get(id)).map(Draft::from_job);
        }
        if let Some(id) = run {
            let job = self.store.as_ref().and_then(|s| s.get(id)).cloned();
            if let Some(job) = job {
                match ctx.servers.get(&job.profile_id) {
                    Some(h) => {
                        let session = h.session.clone();
                        self.running.push((id, runtime::spawn(&egui_ctx, run_now(session, job))));
                    }
                    None => ctx.toasts.warn(format!("Connect to {} first", self.profile_name(job.profile_id))),
                }
            }
        }

        // Editor.
        let mut save = false;
        let mut cancel = false;
        if let Some(d) = &mut self.draft {
            ui.add_space(8.0);
            ui.separator();
            ui.label(RichText::new(if d.id.is_some() { "Edit job" } else { "New job" }).strong());
            egui::Grid::new("sched_profile").num_columns(2).spacing([10.0, 6.0]).show(ui, |ui| {
                ui.label("Connection");
                let current = d.profile_id.and_then(|id| self.profiles.iter().find(|p| p.id == id)).map(|p| p.name.clone());
                egui::ComboBox::from_id_salt("sched_profile_combo")
                    .selected_text(current.unwrap_or_else(|| "Choose…".into()))
                    .show_ui(ui, |ui| {
                        for p in &self.profiles {
                            ui.selectable_value(&mut d.profile_id, Some(p.id), &p.name);
                        }
                    });
                ui.end_row();
                ui.label("Databases");
                ui.add(egui::TextEdit::multiline(&mut d.databases).desired_rows(2).desired_width(280.0).hint_text("db1, db2"));
                ui.end_row();
            });
            schedule_fields(ui, d);
            ui.horizontal(|ui| {
                save = ui.button("Save").clicked();
                cancel = ui.button("Cancel").clicked();
            });
        }
        if save {
            if let (Some(d), Some(store)) = (&self.draft, &mut self.store) {
                let existing = d.id.and_then(|id| store.get(id)).cloned();
                let res = d.to_job(existing.as_ref()).and_then(|job| {
                    if existing.is_some() {
                        store.update(job).map_err(|e| e.to_string())
                    } else {
                        store.add(job).map(|_| ()).map_err(|e| e.to_string())
                    }
                });
                match res {
                    Ok(()) => {
                        self.draft = None;
                        ctx.toasts.success("Backup job saved");
                    }
                    Err(e) => ctx.toasts.error(e),
                }
            }
        }
        if cancel {
            self.draft = None;
        }

        if let Some(id) = self.delete {
            let name = self.store.as_ref().and_then(|s| s.get(id)).map(|j| j.name.clone()).unwrap_or_default();
            let mut decision = None;
            egui::Modal::new(egui::Id::unique("sched_delete")).show(&egui_ctx, |ui| {
                ui.heading("Delete scheduled backup?");
                ui.label(format!("The job '{name}' will be removed. Existing backup files are kept."));
                ui.horizontal(|ui| {
                    if ui.button(RichText::new("Delete").color(theme::DANGER)).clicked() {
                        decision = Some(true);
                    }
                    if ui.button("Cancel").clicked() {
                        decision = Some(false);
                    }
                });
            });
            match decision {
                Some(true) => {
                    if let Some(s) = &mut self.store {
                        if let Err(e) = s.delete(id) {
                            ctx.toasts.error(e.to_string());
                        }
                    }
                    self.delete = None;
                }
                Some(false) => self.delete = None,
                None => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_database_lists() {
        assert_eq!(parse_databases("a, b\nc;;a , "), vec!["a", "b", "c"]);
        assert!(parse_databases("  ").is_empty());
    }

    #[test]
    fn draft_round_trips() {
        let mut d = Draft::default();
        d.name = "Nightly".into();
        d.profile_id = Some(Uuid::new_v4());
        d.databases = "shop, crm".into();
        d.output_dir = "/tmp/b".into();
        d.kind = ScheduleKind::Weekly;
        d.weekday = Weekday::Fri;
        d.hour = 3;
        d.minute = 15;
        let job = d.to_job(None).unwrap();
        assert_eq!(job.databases, vec!["shop", "crm"]);
        assert_eq!(job.schedule, Schedule::Weekly { weekday: Weekday::Fri, hour: 3, minute: 15 });
        let back = Draft::from_job(&job);
        assert_eq!(back.kind, ScheduleKind::Weekly);
        assert_eq!(back.weekday, Weekday::Fri);
        assert_eq!(back.id, Some(job.id));
    }

    #[test]
    fn draft_validation() {
        let mut d = Draft::default();
        assert!(d.to_job(None).is_err());
        d.profile_id = Some(Uuid::new_v4());
        d.name = "x".into();
        d.databases = "db".into();
        d.output_dir = "out".into();
        assert!(d.to_job(None).is_ok());
        d.kind = ScheduleKind::Daily;
        d.hour = 30;
        assert!(d.to_job(None).is_err());
    }

    #[test]
    fn edit_keeps_bookkeeping() {
        let mut d = Draft::default();
        d.profile_id = Some(Uuid::new_v4());
        d.name = "x".into();
        d.databases = "db".into();
        d.output_dir = "out".into();
        let mut old = d.to_job(None).unwrap();
        old.last_status = Some("OK: f".into());
        d.name = "renamed".into();
        let new = d.to_job(Some(&old)).unwrap();
        assert_eq!(new.id, old.id);
        assert_eq!(new.last_status.as_deref(), Some("OK: f"));
    }
}
