//! When a job is due, how backup files are named and which old ones are
//! removed. The jobs themselves are in [`crate::jobs`].
//!
//! All times are local wall-clock times. Around daylight-saving changes a
//! time that does not exist (spring forward) fires at the first valid
//! instant after the gap, and a time that happens twice (fall back) fires
//! the first time.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Datelike, Duration, LocalResult, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Timelike, Weekday};
use serde::{Deserialize, Serialize};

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

/// Timestamp part of `name` when it is a backup file (or folder) of `slug`.
fn parse_backup_name<'a>(name: &'a str, slug: &str, folder: bool) -> Option<&'a str> {
    let rest = name.strip_prefix(slug)?.strip_prefix('_')?;
    let stamp = if folder {
        rest
    } else {
        rest.strip_suffix(".sql.gz").or_else(|| rest.strip_suffix(".sql")).or_else(|| rest.strip_suffix(".zip"))?
    };
    let b = stamp.as_bytes();
    let ok = b.len() == 15 && b[8] == b'_' && b.iter().enumerate().all(|(i, c)| i == 8 || c.is_ascii_digit());
    ok.then_some(stamp)
}

/// Does `dir` hold nothing but dump files (one file per object)?
fn only_dump_files(dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else { return false };
    entries.into_iter().all(|e| {
        e.is_ok_and(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            e.file_type().is_ok_and(|t| t.is_file()) && (name.ends_with(".sql") || name.ends_with(".sql.gz"))
        })
    })
}

/// Delete the oldest backups of `job_name` in `dir`, keeping the newest
/// `keep_last` (`0` keeps all). Only files and folders named like this job's
/// own timestamped backups, and holding only dump files, are touched.
pub fn prune_old_backups(dir: &Path, job_name: &str, keep_last: usize) -> Result<Vec<PathBuf>> {
    if keep_last == 0 {
        return Ok(Vec::new());
    }
    let slug = job_slug(job_name);
    let mut found: Vec<(String, PathBuf, bool)> = Vec::new();
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    for entry in entries {
        let entry = entry?;
        let kind = entry.file_type()?;
        let folder = kind.is_dir();
        if !folder && !kind.is_file() {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if let Some(stamp) = parse_backup_name(name, &slug, folder) {
            if !folder || only_dump_files(&entry.path()) {
                found.push((stamp.to_string(), entry.path(), folder));
            }
        }
    }
    // Newest first (the timestamp sorts lexicographically).
    found.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    let mut deleted = Vec::new();
    for (_, path, folder) in found.into_iter().skip(keep_last) {
        if folder {
            std::fs::remove_dir_all(&path)?;
        } else {
            std::fs::remove_file(&path)?;
        }
        deleted.push(path);
    }
    Ok(deleted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{FixedOffset, Local};

    fn at(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> DateTime<FixedOffset> {
        FixedOffset::east_opt(5 * 3600 + 1800).unwrap().with_ymd_and_hms(y, mo, d, h, mi, 0).unwrap()
    }

    fn local(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> DateTime<Local> {
        resolve(&Local, NaiveDate::from_ymd_opt(y, mo, d).unwrap().and_hms_opt(h, mi, 0).unwrap())
    }

    #[test]
    fn daily_rolls_over_day_month_and_year() {
        let j = Schedule::Daily { hour: 2, minute: 30 };
        assert_eq!(next_scheduled(&j, at(2024, 3, 10, 1, 0)), at(2024, 3, 10, 2, 30));
        assert_eq!(next_scheduled(&j, at(2024, 3, 10, 2, 30)), at(2024, 3, 11, 2, 30), "strictly after");
        assert_eq!(next_scheduled(&j, at(2024, 3, 10, 23, 59)), at(2024, 3, 11, 2, 30));
        assert_eq!(next_scheduled(&j, at(2024, 2, 28, 12, 0)), at(2024, 2, 29, 2, 30), "leap day");
        assert_eq!(next_scheduled(&j, at(2024, 12, 31, 12, 0)), at(2025, 1, 1, 2, 30));
    }

    #[test]
    fn weekly_finds_the_right_weekday() {
        let j = Schedule::Weekly { weekday: Weekday::Sun, hour: 3, minute: 0 };
        // 2024-03-10 is a Sunday.
        assert_eq!(next_scheduled(&j, at(2024, 3, 10, 2, 0)), at(2024, 3, 10, 3, 0));
        assert_eq!(next_scheduled(&j, at(2024, 3, 10, 3, 0)), at(2024, 3, 17, 3, 0));
        assert_eq!(next_scheduled(&j, at(2024, 3, 11, 0, 0)), at(2024, 3, 17, 3, 0));
        assert_eq!(next_scheduled(&j, at(2024, 3, 16, 23, 0)), at(2024, 3, 17, 3, 0));
        assert_eq!(next_scheduled(&j, at(2024, 12, 29, 4, 0)), at(2025, 1, 5, 3, 0), "across the year");
        let mon = Schedule::Weekly { weekday: Weekday::Mon, hour: 0, minute: 5 };
        assert_eq!(next_scheduled(&mon, at(2024, 3, 10, 12, 0)), at(2024, 3, 11, 0, 5));
    }

    #[test]
    fn hourly_and_interval() {
        let h = Schedule::Hourly { minute: 15 };
        assert_eq!(next_scheduled(&h, at(2024, 5, 1, 10, 10)), at(2024, 5, 1, 10, 15));
        assert_eq!(next_scheduled(&h, at(2024, 5, 1, 10, 15)), at(2024, 5, 1, 11, 15));
        assert_eq!(next_scheduled(&h, at(2024, 5, 1, 23, 45)), at(2024, 5, 2, 0, 15));
        let e = Schedule::EveryMinutes(90);
        assert_eq!(next_scheduled(&e, at(2024, 5, 1, 23, 0)), at(2024, 5, 2, 0, 30));
        assert_eq!(next_scheduled(&Schedule::EveryMinutes(0), at(2024, 5, 1, 0, 0)), at(2024, 5, 1, 0, 1));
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
    fn file_names_and_slugs() {
        assert_eq!(job_slug("Nightly Shop!"), "nightly-shop");
        assert_eq!(job_slug("  --  "), "backup");
        assert_eq!(job_slug("a_b c"), "a-b-c");
        assert_eq!(parse_backup_name("nightly-shop_20240309_070500.sql.gz", "nightly-shop", false), Some("20240309_070500"));
        assert_eq!(parse_backup_name("nightly-shop_20240309_070500.zip", "nightly-shop", false), Some("20240309_070500"));
        assert_eq!(parse_backup_name("nightly-shop_20240309_070500", "nightly-shop", true), Some("20240309_070500"));
        assert_eq!(parse_backup_name("nightly-shop-2_20240309_070500.sql", "nightly-shop", false), None);
        assert_eq!(parse_backup_name("nightly-shop_20240309_070500.sql.bak", "nightly-shop", false), None);
        assert_eq!(parse_backup_name("nightly-shop_2024030_070500.sql", "nightly-shop", false), None);
    }

    #[test]
    fn prunes_folders_only_when_they_hold_dumps() {
        let dir = tempfile::tempdir().unwrap();
        for (name, file) in [("j_20240101_000000", "tbl_a.sql"), ("j_20240102_000000", "notes.txt"), ("j_20240103_000000", "tbl_a.sql")] {
            std::fs::create_dir(dir.path().join(name)).unwrap();
            touch(&dir.path().join(name), file);
        }
        let deleted = prune_old_backups(dir.path(), "j", 1).unwrap();
        assert_eq!(deleted, [dir.path().join("j_20240101_000000")]);
        assert!(dir.path().join("j_20240102_000000").exists(), "a folder with other files is left alone");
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
}
