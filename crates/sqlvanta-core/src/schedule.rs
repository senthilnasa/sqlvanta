//! Scheduled backups.
//!
//! This module only decides *when* a backup is due and what happens around
//! it (file naming, status bookkeeping, pruning of old files). The dump
//! itself is performed by a caller-supplied closure, see [`run_due`], so the
//! scheduler works with any engine and any backup implementation.
//!
//! Jobs are stored in `schedules.json` in the data directory.
//!
//! All times are local wall-clock times. Around daylight-saving changes a
//! time that does not exist (spring forward) fires at the first valid
//! instant after the gap, and a time that happens twice (fall back) fires
//! the first time.

use std::future::Future;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Datelike, Duration, Local, LocalResult, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Timelike, Utc, Weekday};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::store::write_atomic;
use crate::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Schedule {
    /// Every hour at `minute` past.
    Hourly { minute: u32 },
    /// Every day at `hour:minute`.
    Daily { hour: u32, minute: u32 },
    /// Every week on `weekday` at `hour:minute`.
    Weekly { weekday: Weekday, hour: u32, minute: u32 },
    /// `n` minutes after the previous run.
    EveryMinutes(u32),
}

impl Schedule {
    pub fn validate(&self) -> Result<()> {
        let bad = |what: &str| Err(Error::invalid(format!("Invalid schedule: {what}")));
        match *self {
            Schedule::Hourly { minute } if minute > 59 => bad("minute must be 0-59"),
            Schedule::Daily { hour, minute } | Schedule::Weekly { hour, minute, .. } if hour > 23 || minute > 59 => {
                bad("time must be 00:00-23:59")
            }
            Schedule::EveryMinutes(0) => bad("interval must be at least 1 minute"),
            _ => Ok(()),
        }
    }

    /// Human readable, e.g. `Daily at 02:30`.
    pub fn describe(&self) -> String {
        match *self {
            Schedule::Hourly { minute } => format!("Every hour at :{minute:02}"),
            Schedule::Daily { hour, minute } => format!("Daily at {hour:02}:{minute:02}"),
            Schedule::Weekly { weekday, hour, minute } => format!("Weekly on {weekday} at {hour:02}:{minute:02}"),
            Schedule::EveryMinutes(n) if n % 60 == 0 => format!("Every {} h", n / 60),
            Schedule::EveryMinutes(n) => format!("Every {n} min"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BackupJob {
    pub id: Uuid,
    pub name: String,
    pub profile_id: Uuid,
    pub databases: Vec<String>,
    pub output_dir: PathBuf,
    pub schedule: Schedule,
    /// Number of newest backups of this job to keep; `0` keeps everything.
    pub keep_last: usize,
    pub enabled: bool,
    /// Write `.sql.gz` instead of `.sql`.
    #[serde(default)]
    pub compress: bool,
    #[serde(default = "Utc::now")]
    pub created_at: DateTime<Utc>,
    pub last_run: Option<DateTime<Utc>>,
    pub last_status: Option<String>,
}

impl BackupJob {
    pub fn new(name: &str, profile_id: Uuid, databases: Vec<String>, output_dir: PathBuf, schedule: Schedule) -> Self {
        BackupJob {
            id: Uuid::new_v4(),
            name: name.to_string(),
            profile_id,
            databases,
            output_dir,
            schedule,
            keep_last: 7,
            enabled: true,
            compress: false,
            created_at: Utc::now(),
            last_run: None,
            last_status: None,
        }
    }

    /// Full path of the file a run at `now` should write.
    pub fn target_path(&self, now: DateTime<Local>) -> PathBuf {
        self.output_dir.join(backup_file_name(self, now))
    }

    /// Next time this job is due, from its last run (or creation).
    pub fn next_due(&self) -> DateTime<Local> {
        let reference = self.last_run.unwrap_or(self.created_at).with_timezone(&Local);
        next_run(self, reference)
    }
}

// ---------------------------------------------------------------------------
// Timing
// ---------------------------------------------------------------------------

/// Local time -> instant. Ambiguous times resolve to the first occurrence;
/// times inside a DST gap move forward to the first valid minute.
fn resolve<Tz: TimeZone>(tz: &Tz, mut naive: NaiveDateTime) -> DateTime<Tz> {
    for _ in 0..=240 {
        match tz.from_local_datetime(&naive) {
            LocalResult::Single(t) => return t,
            LocalResult::Ambiguous(first, _) => return first,
            LocalResult::None => naive += Duration::minutes(1),
        }
    }
    // Unreachable for real time zones (gaps are at most a few hours).
    tz.from_utc_datetime(&naive)
}

/// First scheduled time strictly after `after`, in the time zone of `after`.
pub fn next_run<Tz: TimeZone>(job: &BackupJob, after: DateTime<Tz>) -> DateTime<Tz> {
    next_scheduled(&job.schedule, after)
}

pub fn next_scheduled<Tz: TimeZone>(schedule: &Schedule, after: DateTime<Tz>) -> DateTime<Tz> {
    let tz = after.timezone();
    let local = after.naive_local();
    let time = |h: u32, m: u32| NaiveTime::from_hms_opt(h.min(23), m.min(59), 0).unwrap();
    match *schedule {
        Schedule::EveryMinutes(n) => after + Duration::minutes(n.max(1) as i64),
        Schedule::Hourly { minute } => {
            let base = local.date().and_time(NaiveTime::from_hms_opt(local.hour(), minute.min(59), 0).unwrap());
            let mut cand = base;
            for _ in 0..30 {
                let t = resolve(&tz, cand);
                if t > after {
                    return t;
                }
                cand += Duration::hours(1);
            }
            resolve(&tz, cand)
        }
        Schedule::Daily { hour, minute } => {
            let mut date = local.date();
            for _ in 0..4 {
                let t = resolve(&tz, date.and_time(time(hour, minute)));
                if t > after {
                    return t;
                }
                date = date.succ_opt().unwrap_or(date);
            }
            resolve(&tz, date.and_time(time(hour, minute)))
        }
        Schedule::Weekly { weekday, hour, minute } => {
            let mut date: NaiveDate = local.date();
            for _ in 0..15 {
                if date.weekday() == weekday {
                    let t = resolve(&tz, date.and_time(time(hour, minute)));
                    if t > after {
                        return t;
                    }
                }
                date = date.succ_opt().unwrap_or(date);
            }
            resolve(&tz, date.and_time(time(hour, minute)))
        }
    }
}

/// Enabled jobs whose next run (counted from their last run, or creation
/// for jobs that never ran) is at or before `now`. A job missed while the
/// application was closed is therefore due once on the next start.
pub fn due_jobs(jobs: &[BackupJob], now: DateTime<Local>) -> Vec<&BackupJob> {
    jobs.iter().filter(|j| j.enabled && j.next_due() <= now).collect()
}

// ---------------------------------------------------------------------------
// File names and pruning
// ---------------------------------------------------------------------------

/// Lower-case, filesystem-safe form of a job name. Never contains `_`, so
/// `<slug>_<timestamp>` is unambiguous.
pub fn job_slug(name: &str) -> String {
    let mut out = String::new();
    let mut last_dash = true;
    for c in name.chars() {
        if c.is_alphanumeric() {
            out.extend(c.to_lowercase());
            last_dash = false;
        } else if !last_dash {
            out.push('-');
            last_dash = true;
        }
    }
    let out = out.trim_matches('-').to_string();
    if out.is_empty() {
        "backup".into()
    } else {
        out
    }
}

/// `<job-slug>_YYYYMMDD_HHMMSS.sql` (`.sql.gz` when compressed).
pub fn backup_file_name(job: &BackupJob, now: DateTime<Local>) -> String {
    format!("{}_{}.{}", job_slug(&job.name), now.format("%Y%m%d_%H%M%S"), if job.compress { "sql.gz" } else { "sql" })
}

/// Timestamp part of `name` when it is a backup file of `slug`.
fn parse_backup_name<'a>(name: &'a str, slug: &str) -> Option<&'a str> {
    let rest = name.strip_prefix(slug)?.strip_prefix('_')?;
    let stamp = rest.strip_suffix(".sql.gz").or_else(|| rest.strip_suffix(".sql"))?;
    let b = stamp.as_bytes();
    let ok = b.len() == 15 && b[8] == b'_' && b.iter().enumerate().all(|(i, c)| i == 8 || c.is_ascii_digit());
    ok.then_some(stamp)
}

/// Delete the oldest backups of `job_name` in `dir`, keeping the newest
/// `keep_last` (`0` keeps all). Only regular files named like this job's
/// own backups are touched. Returns the deleted paths.
pub fn prune_old_backups(dir: &Path, job_name: &str, keep_last: usize) -> Result<Vec<PathBuf>> {
    if keep_last == 0 {
        return Ok(Vec::new());
    }
    let slug = job_slug(job_name);
    let mut files: Vec<(String, PathBuf)> = Vec::new();
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if let Some(stamp) = parse_backup_name(name, &slug) {
            files.push((stamp.to_string(), entry.path()));
        }
    }
    // Newest first (the timestamp sorts lexicographically).
    files.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    let mut deleted = Vec::new();
    for (_, path) in files.into_iter().skip(keep_last) {
        std::fs::remove_file(&path)?;
        deleted.push(path);
    }
    Ok(deleted)
}

// ---------------------------------------------------------------------------
// Store and runner
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Serialize, Deserialize)]
struct ScheduleFile {
    #[serde(default)]
    jobs: Vec<BackupJob>,
}

/// Backup jobs (`schedules.json`).
#[derive(Debug)]
pub struct ScheduleStore {
    path: PathBuf,
    pub jobs: Vec<BackupJob>,
}

impl ScheduleStore {
    pub fn load(dir: &Path) -> Result<Self> {
        let path = dir.join("schedules.json");
        let jobs = match std::fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str::<ScheduleFile>(&text)?.jobs,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e.into()),
        };
        Ok(Self { path, jobs })
    }

    pub fn save(&self) -> Result<()> {
        write_atomic(&self.path, &serde_json::to_vec_pretty(&ScheduleFile { jobs: self.jobs.clone() })?)
    }

    pub fn get(&self, id: Uuid) -> Option<&BackupJob> {
        self.jobs.iter().find(|j| j.id == id)
    }

    pub fn add(&mut self, job: BackupJob) -> Result<Uuid> {
        Self::validate(&job)?;
        let id = job.id;
        self.jobs.push(job);
        self.save()?;
        Ok(id)
    }

    pub fn update(&mut self, job: BackupJob) -> Result<()> {
        Self::validate(&job)?;
        let slot = self.jobs.iter_mut().find(|j| j.id == job.id).ok_or_else(|| Error::invalid("Backup job not found"))?;
        *slot = job;
        self.save()
    }

    pub fn delete(&mut self, id: Uuid) -> Result<()> {
        let before = self.jobs.len();
        self.jobs.retain(|j| j.id != id);
        if self.jobs.len() == before {
            return Err(Error::invalid("Backup job not found"));
        }
        self.save()
    }

    pub fn set_enabled(&mut self, id: Uuid, enabled: bool) -> Result<()> {
        let job = self.jobs.iter_mut().find(|j| j.id == id).ok_or_else(|| Error::invalid("Backup job not found"))?;
        job.enabled = enabled;
        self.save()
    }

    /// Record the outcome of a run (also used for manual "run now").
    pub fn record(&mut self, id: Uuid, at: DateTime<Utc>, status: String) -> Result<()> {
        if let Some(job) = self.jobs.iter_mut().find(|j| j.id == id) {
            job.last_run = Some(at);
            job.last_status = Some(status);
        }
        self.save()
    }

    fn validate(job: &BackupJob) -> Result<()> {
        if job.name.trim().is_empty() {
            return Err(Error::invalid("A backup job needs a name"));
        }
        if job.databases.is_empty() {
            return Err(Error::invalid("Select at least one database to back up"));
        }
        if job.output_dir.as_os_str().is_empty() {
            return Err(Error::invalid("Choose an output folder"));
        }
        job.schedule.validate()
    }
}

/// What happened to one due job.
#[derive(Debug)]
pub struct RunOutcome {
    pub job_id: Uuid,
    pub name: String,
    /// The file the runner produced, or its error message.
    pub result: std::result::Result<PathBuf, String>,
    /// Old backups removed after a successful run.
    pub pruned: Vec<PathBuf>,
}

/// Run every job that is due at `now`.
///
/// For each job `run(job, target)` must perform the dump. `target` is the
/// file name the scheduler would like (`output_dir/<slug>_<time>.sql[.gz]`);
/// the closure returns the path it actually wrote. Afterwards the job's
/// `last_run` / `last_status` are recorded and, on success, backups beyond
/// `keep_last` are deleted. A failed job is not retried until its next
/// scheduled time. Jobs run one after another.
pub async fn run_due<F, Fut>(store: &mut ScheduleStore, now: DateTime<Local>, mut run: F) -> Vec<RunOutcome>
where
    F: FnMut(BackupJob, PathBuf) -> Fut,
    Fut: Future<Output = Result<PathBuf>>,
{
    let due: Vec<BackupJob> = due_jobs(&store.jobs, now).into_iter().cloned().collect();
    let mut outcomes = Vec::new();
    for job in due {
        let target = job.target_path(now);
        let mut pruned = Vec::new();
        let result = match std::fs::create_dir_all(&job.output_dir) {
            Err(e) => Err(format!("Cannot create {}: {e}", job.output_dir.display())),
            Ok(()) => run(job.clone(), target).await.map_err(|e| e.to_string()),
        };
        let status = match &result {
            Ok(path) => {
                match prune_old_backups(&job.output_dir, &job.name, job.keep_last) {
                    Ok(p) => pruned = p,
                    Err(e) => tracing::warn!("pruning backups of {} failed: {e}", job.name),
                }
                let file = path.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
                if pruned.is_empty() {
                    format!("OK: {file}")
                } else {
                    format!("OK: {file} ({} old removed)", pruned.len())
                }
            }
            Err(e) => format!("Failed: {e}"),
        };
        if let Err(e) = store.record(job.id, now.with_timezone(&Utc), status) {
            tracing::warn!("could not save the status of backup job {}: {e}", job.name);
        }
        outcomes.push(RunOutcome { job_id: job.id, name: job.name, result, pruned });
    }
    outcomes
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::FixedOffset;

    fn job(schedule: Schedule) -> BackupJob {
        BackupJob::new("Nightly Shop", Uuid::new_v4(), vec!["shop".into()], PathBuf::from("backups"), schedule)
    }

    fn at(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> DateTime<FixedOffset> {
        FixedOffset::east_opt(5 * 3600 + 1800).unwrap().with_ymd_and_hms(y, mo, d, h, mi, 0).unwrap()
    }

    fn local(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> DateTime<Local> {
        resolve(&Local, NaiveDate::from_ymd_opt(y, mo, d).unwrap().and_hms_opt(h, mi, 0).unwrap())
    }

    #[test]
    fn daily_rolls_over_day_month_and_year() {
        let j = job(Schedule::Daily { hour: 2, minute: 30 });
        assert_eq!(next_run(&j, at(2024, 3, 10, 1, 0)), at(2024, 3, 10, 2, 30));
        assert_eq!(next_run(&j, at(2024, 3, 10, 2, 30)), at(2024, 3, 11, 2, 30), "strictly after");
        assert_eq!(next_run(&j, at(2024, 3, 10, 23, 59)), at(2024, 3, 11, 2, 30));
        assert_eq!(next_run(&j, at(2024, 2, 28, 12, 0)), at(2024, 2, 29, 2, 30), "leap day");
        assert_eq!(next_run(&j, at(2024, 12, 31, 12, 0)), at(2025, 1, 1, 2, 30));
    }

    #[test]
    fn weekly_finds_the_right_weekday() {
        let j = job(Schedule::Weekly { weekday: Weekday::Sun, hour: 3, minute: 0 });
        // 2024-03-10 is a Sunday.
        assert_eq!(next_run(&j, at(2024, 3, 10, 2, 0)), at(2024, 3, 10, 3, 0));
        assert_eq!(next_run(&j, at(2024, 3, 10, 3, 0)), at(2024, 3, 17, 3, 0));
        assert_eq!(next_run(&j, at(2024, 3, 11, 0, 0)), at(2024, 3, 17, 3, 0));
        assert_eq!(next_run(&j, at(2024, 3, 16, 23, 0)), at(2024, 3, 17, 3, 0));
        assert_eq!(next_run(&j, at(2024, 12, 29, 4, 0)), at(2025, 1, 5, 3, 0), "across the year");
        let mon = job(Schedule::Weekly { weekday: Weekday::Mon, hour: 0, minute: 5 });
        assert_eq!(next_run(&mon, at(2024, 3, 10, 12, 0)), at(2024, 3, 11, 0, 5));
    }

    #[test]
    fn hourly_and_interval() {
        let h = job(Schedule::Hourly { minute: 15 });
        assert_eq!(next_run(&h, at(2024, 5, 1, 10, 10)), at(2024, 5, 1, 10, 15));
        assert_eq!(next_run(&h, at(2024, 5, 1, 10, 15)), at(2024, 5, 1, 11, 15));
        assert_eq!(next_run(&h, at(2024, 5, 1, 23, 45)), at(2024, 5, 2, 0, 15));
        let e = job(Schedule::EveryMinutes(90));
        assert_eq!(next_run(&e, at(2024, 5, 1, 23, 0)), at(2024, 5, 2, 0, 30));
        assert_eq!(next_run(&job(Schedule::EveryMinutes(0)), at(2024, 5, 1, 0, 0)), at(2024, 5, 1, 0, 1));
    }

    #[test]
    fn next_run_is_always_in_the_future_for_local_time() {
        let schedules = [
            Schedule::Hourly { minute: 0 },
            Schedule::Daily { hour: 2, minute: 30 },
            Schedule::Daily { hour: 0, minute: 0 },
            Schedule::Weekly { weekday: Weekday::Sun, hour: 2, minute: 30 },
            Schedule::EveryMinutes(15),
        ];
        // Walk through a year in 6 hour steps, which includes every DST change of the host's zone.
        let mut t = local(2024, 1, 1, 0, 0);
        for _ in 0..(366 * 4) {
            for s in &schedules {
                let n = next_scheduled(s, t);
                assert!(n > t, "{s:?} at {t}: {n}");
                assert!(n - t <= Duration::days(8), "{s:?} at {t}: {n}");
                if let Schedule::Daily { hour, minute } = s {
                    // Local wall clock matches except inside a DST gap (then it is later).
                    assert!(n.hour() > *hour || (n.hour() == *hour && n.minute() >= *minute) || n.hour() == *hour);
                }
            }
            t += Duration::hours(6);
        }
    }

    #[test]
    fn dst_gap_resolves_forward() {
        // A FixedOffset has no gaps; check the resolver itself with the host zone by probing
        // every day of the year: resolve never panics and is monotone for increasing inputs.
        let mut prev: Option<DateTime<Local>> = None;
        let mut n = NaiveDate::from_ymd_opt(2024, 1, 1).unwrap().and_hms_opt(0, 0, 0).unwrap();
        for _ in 0..(366 * 24 * 2) {
            let t = resolve(&Local, n);
            if let Some(p) = prev {
                assert!(t >= p - Duration::hours(2), "{n}: {t} vs {p}");
            }
            prev = Some(t);
            n += Duration::minutes(30);
        }
    }

    #[test]
    fn schedule_validation() {
        assert!(Schedule::Daily { hour: 24, minute: 0 }.validate().is_err());
        assert!(Schedule::Daily { hour: 23, minute: 59 }.validate().is_ok());
        assert!(Schedule::Hourly { minute: 60 }.validate().is_err());
        assert!(Schedule::EveryMinutes(0).validate().is_err());
        assert!(Schedule::Weekly { weekday: Weekday::Fri, hour: 5, minute: 60 }.validate().is_err());
        assert_eq!(Schedule::Daily { hour: 2, minute: 5 }.describe(), "Daily at 02:05");
        assert_eq!(Schedule::EveryMinutes(120).describe(), "Every 2 h");
        assert!(Schedule::Weekly { weekday: Weekday::Mon, hour: 1, minute: 0 }.describe().starts_with("Weekly on Mon"));
    }

    #[test]
    fn due_jobs_rules() {
        let now = local(2024, 6, 15, 12, 0);
        let mut never_ran = job(Schedule::Daily { hour: 2, minute: 0 });
        never_ran.created_at = local(2024, 6, 14, 12, 0).with_timezone(&Utc);
        let mut ran_today = job(Schedule::Daily { hour: 2, minute: 0 });
        ran_today.last_run = Some(local(2024, 6, 15, 2, 0).with_timezone(&Utc));
        let mut missed = job(Schedule::Daily { hour: 2, minute: 0 });
        missed.last_run = Some(local(2024, 6, 10, 2, 0).with_timezone(&Utc));
        let mut disabled = missed.clone();
        disabled.enabled = false;
        let mut fresh = job(Schedule::Daily { hour: 23, minute: 0 });
        fresh.created_at = local(2024, 6, 15, 11, 0).with_timezone(&Utc);
        let jobs = vec![never_ran.clone(), ran_today, missed.clone(), disabled, fresh];
        let due: Vec<Uuid> = due_jobs(&jobs, now).iter().map(|j| j.id).collect();
        assert_eq!(due, vec![never_ran.id, missed.id]);
    }

    #[test]
    fn file_names_and_slugs() {
        assert_eq!(job_slug("Nightly Shop!"), "nightly-shop");
        assert_eq!(job_slug("  --  "), "backup");
        assert_eq!(job_slug("a_b c"), "a-b-c");
        let mut j = job(Schedule::Hourly { minute: 0 });
        let now = local(2024, 3, 9, 7, 5);
        assert_eq!(backup_file_name(&j, now), "nightly-shop_20240309_070500.sql");
        j.compress = true;
        assert_eq!(backup_file_name(&j, now), "nightly-shop_20240309_070500.sql.gz");
        assert_eq!(j.target_path(now), PathBuf::from("backups").join("nightly-shop_20240309_070500.sql.gz"));
        assert_eq!(parse_backup_name("nightly-shop_20240309_070500.sql.gz", "nightly-shop"), Some("20240309_070500"));
        assert_eq!(parse_backup_name("nightly-shop-2_20240309_070500.sql", "nightly-shop"), None);
        assert_eq!(parse_backup_name("nightly-shop_20240309_070500.sql.bak", "nightly-shop"), None);
        assert_eq!(parse_backup_name("nightly-shop_2024030_070500.sql", "nightly-shop"), None);
    }

    fn touch(dir: &Path, name: &str) {
        std::fs::write(dir.join(name), b"x").unwrap();
    }

    #[test]
    fn prune_only_touches_matching_files() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        for d in 1..=6 {
            touch(p, &format!("nightly-shop_2024030{d}_020000.sql"));
        }
        touch(p, "nightly-shop_20240307_020000.sql.gz");
        // Files that must never be deleted.
        for other in [
            "nightly-shop-2_20240101_000000.sql", // another job with a longer slug
            "other_20240101_000000.sql",
            "nightly-shop_20240101_000000.txt",
            "nightly-shop_latest.sql",
            "nightly-shop.sql",
            "notes.md",
        ] {
            touch(p, other);
        }
        std::fs::create_dir(p.join("nightly-shop_20230101_000000.sql")).unwrap(); // a directory with a matching name
        let deleted = prune_old_backups(p, "Nightly Shop", 3).unwrap();
        assert_eq!(deleted.len(), 4);
        let mut remaining: Vec<String> =
            std::fs::read_dir(p).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        remaining.sort();
        for keep in ["nightly-shop_20240307_020000.sql.gz", "nightly-shop_20240306_020000.sql", "nightly-shop_20240305_020000.sql"] {
            assert!(remaining.contains(&keep.to_string()), "{keep} missing: {remaining:?}");
        }
        for gone in 1..=4 {
            assert!(!remaining.contains(&format!("nightly-shop_2024030{gone}_020000.sql")));
        }
        for safe in [
            "nightly-shop-2_20240101_000000.sql",
            "other_20240101_000000.sql",
            "nightly-shop_20240101_000000.txt",
            "nightly-shop_latest.sql",
            "nightly-shop.sql",
            "notes.md",
            "nightly-shop_20230101_000000.sql",
        ] {
            assert!(remaining.contains(&safe.to_string()), "{safe} was deleted");
        }
    }

    #[test]
    fn prune_edge_cases() {
        let dir = tempfile::tempdir().unwrap();
        touch(dir.path(), "j_20240101_000000.sql");
        assert!(prune_old_backups(dir.path(), "j", 0).unwrap().is_empty(), "0 keeps everything");
        assert!(prune_old_backups(dir.path(), "j", 5).unwrap().is_empty());
        assert!(prune_old_backups(&dir.path().join("missing"), "j", 1).unwrap().is_empty());
        assert_eq!(prune_old_backups(dir.path(), "j", 1).unwrap().len(), 0);
        touch(dir.path(), "j_20240102_000000.sql");
        assert_eq!(prune_old_backups(dir.path(), "j", 1).unwrap().len(), 1);
        assert!(dir.path().join("j_20240102_000000.sql").exists());
    }

    #[test]
    fn store_roundtrip_and_validation() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = ScheduleStore::load(dir.path()).unwrap();
        assert!(store.jobs.is_empty());
        let j = job(Schedule::Weekly { weekday: Weekday::Sat, hour: 4, minute: 15 });
        let id = store.add(j.clone()).unwrap();
        let loaded = ScheduleStore::load(dir.path()).unwrap();
        assert_eq!(loaded.jobs, vec![j.clone()]);
        store.set_enabled(id, false).unwrap();
        assert!(!ScheduleStore::load(dir.path()).unwrap().jobs[0].enabled);
        let mut edited = store.get(id).unwrap().clone();
        edited.keep_last = 2;
        store.update(edited).unwrap();
        assert_eq!(ScheduleStore::load(dir.path()).unwrap().jobs[0].keep_last, 2);
        store.delete(id).unwrap();
        assert!(store.delete(id).is_err());

        let mut bad = job(Schedule::Daily { hour: 1, minute: 0 });
        bad.databases.clear();
        assert!(store.add(bad).is_err());
        let mut bad = job(Schedule::Daily { hour: 99, minute: 0 });
        assert!(store.add(bad.clone()).is_err());
        bad.schedule = Schedule::Daily { hour: 1, minute: 0 };
        bad.name = " ".into();
        assert!(store.add(bad).is_err());
        assert!(store.update(job(Schedule::Hourly { minute: 0 })).is_err());
    }

    #[tokio::test]
    async fn run_due_records_status_and_prunes() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        let mut store = ScheduleStore::load(dir.path()).unwrap();
        let now = local(2024, 6, 15, 12, 0);
        let mut j = BackupJob::new("Shop", Uuid::new_v4(), vec!["shop".into()], out.clone(), Schedule::Daily { hour: 2, minute: 0 });
        j.created_at = local(2024, 6, 10, 0, 0).with_timezone(&Utc);
        j.keep_last = 2;
        let id = store.add(j.clone()).unwrap();
        // A not-yet-due job and a disabled one must not run.
        let mut later = BackupJob::new("Later", Uuid::new_v4(), vec!["x".into()], out.clone(), Schedule::Daily { hour: 23, minute: 0 });
        later.created_at = local(2024, 6, 15, 11, 0).with_timezone(&Utc);
        store.add(later).unwrap();
        let mut off = BackupJob::new("Off", Uuid::new_v4(), vec!["x".into()], out.clone(), Schedule::EveryMinutes(1));
        off.enabled = false;
        off.created_at = local(2024, 1, 1, 0, 0).with_timezone(&Utc);
        store.add(off).unwrap();

        std::fs::create_dir_all(&out).unwrap();
        for d in ["20240601", "20240602", "20240603"] {
            touch(&out, &format!("shop_{d}_020000.sql"));
        }
        touch(&out, "keep-me.txt");

        let calls = std::cell::RefCell::new(Vec::new());
        let outcomes = run_due(&mut store, now, |job, target| {
            calls.borrow_mut().push(job.name.clone());
            async move {
                std::fs::write(&target, b"-- dump").map_err(Error::from)?;
                Ok(target)
            }
        })
        .await;
        assert_eq!(*calls.borrow(), vec!["Shop"]);
        assert_eq!(outcomes.len(), 1);
        let path = outcomes[0].result.as_ref().unwrap();
        assert_eq!(path.file_name().unwrap().to_string_lossy(), "shop_20240615_120000.sql");
        assert!(path.exists());
        assert_eq!(outcomes[0].pruned.len(), 2, "keep_last=2 keeps the new file and the newest old one");
        assert!(out.join("shop_20240603_020000.sql").exists());
        assert!(!out.join("shop_20240601_020000.sql").exists());
        assert!(out.join("keep-me.txt").exists());

        let saved = ScheduleStore::load(dir.path()).unwrap();
        let rec = saved.get(id).unwrap();
        assert!(rec.last_status.as_deref().unwrap().starts_with("OK: shop_20240615_120000.sql"));
        assert_eq!(rec.last_run, Some(now.with_timezone(&Utc)));
        // Not due again right away.
        let again = run_due(&mut store, now, |_, t| async move { Ok(t) }).await;
        assert!(again.is_empty());
    }

    #[tokio::test]
    async fn run_due_records_failures_without_pruning() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("o");
        let mut store = ScheduleStore::load(dir.path()).unwrap();
        let now = local(2024, 6, 15, 12, 0);
        let mut j = BackupJob::new("Fail", Uuid::new_v4(), vec!["d".into()], out.clone(), Schedule::EveryMinutes(10));
        j.created_at = local(2024, 6, 15, 0, 0).with_timezone(&Utc);
        j.keep_last = 1;
        let id = store.add(j).unwrap();
        std::fs::create_dir_all(&out).unwrap();
        touch(&out, "fail_20240101_000000.sql");
        touch(&out, "fail_20240102_000000.sql");
        let outcomes = run_due(&mut store, now, |_, _| async { Err::<PathBuf, _>(Error::invalid("server went away")) }).await;
        assert_eq!(outcomes.len(), 1);
        assert!(outcomes[0].result.as_ref().unwrap_err().contains("server went away"));
        assert!(outcomes[0].pruned.is_empty());
        assert!(out.join("fail_20240101_000000.sql").exists(), "failed run must not delete backups");
        let status = store.get(id).unwrap().last_status.clone().unwrap();
        assert!(status.starts_with("Failed:") && status.contains("server went away"));
        assert!(store.get(id).unwrap().last_run.is_some(), "no retry storm");
    }
}
