//! Registering a job with Windows Task Scheduler or cron. Building the
//! command is separate from running it, so that it can be shown first.

use std::path::Path;
use std::process::{Command, Stdio};

use chrono::Weekday;

use crate::schedule::{job_slug, Schedule};
use crate::{Error, Result};

/// Name of a job's task in Windows Task Scheduler.
pub fn task_name(job: &str) -> String {
    format!("SQLvanta\\{}", job_slug(job))
}

/// The arguments the scheduler passes to `sqlvanta-cli`.
fn run_args(job_file: &Path, log: &Path) -> [String; 5] {
    ["job".into(), "run".into(), job_file.display().to_string(), "-l".into(), log.display().to_string()]
}

/// `schtasks` arguments creating (or replacing) the task of a job.
pub fn schtasks_create(job: &str, cli: &Path, job_file: &Path, log: &Path, schedule: &Schedule) -> Result<Vec<String>> {
    let [a, b, file, l, log] = run_args(job_file, log);
    for p in [&cli.display().to_string(), &file, &log] {
        if p.contains('"') {
            return Err(Error::invalid("Paths with a double quote cannot be scheduled"));
        }
    }
    let run = format!("\"{}\" {a} {b} \"{file}\" {l} \"{log}\"", cli.display());
    if run.chars().count() > 261 {
        return Err(Error::invalid("Windows Task Scheduler takes at most 261 characters: save the job and its log in a shorter path"));
    }
    let mut args: Vec<String> = ["/Create", "/F", "/TN"].map(String::from).into();
    args.extend([task_name(job), "/TR".into(), run, "/SC".into()]);
    let day = |w: Weekday| w.to_string().to_uppercase();
    let when: Vec<String> = match *schedule {
        Schedule::Hourly { minute } => vec!["HOURLY".into(), "/ST".into(), format!("00:{minute:02}")],
        Schedule::Daily { hour, minute } => vec!["DAILY".into(), "/ST".into(), format!("{hour:02}:{minute:02}")],
        Schedule::Weekly { weekday, hour, minute } => {
            vec!["WEEKLY".into(), "/D".into(), day(weekday), "/ST".into(), format!("{hour:02}:{minute:02}")]
        }
        Schedule::EveryMinutes(n @ 1..=1439) => vec!["MINUTE".into(), "/MO".into(), n.to_string()],
        Schedule::EveryMinutes(n) if n % 1440 == 0 && n / 1440 <= 365 => vec!["DAILY".into(), "/MO".into(), (n / 1440).to_string()],
        Schedule::EveryMinutes(_) => return Err(Error::invalid("Task Scheduler cannot repeat at this interval")),
    };
    args.extend(when);
    Ok(args)
}

pub fn schtasks_delete(job: &str) -> Vec<String> {
    vec!["/Delete".into(), "/F".into(), "/TN".into(), task_name(job)]
}

/// The command as typed in a Windows command prompt.
pub fn windows_command_line(program: &str, args: &[String]) -> String {
    let mut out = program.to_string();
    for a in args {
        out.push(' ');
        if a.is_empty() || a.contains([' ', '"', '&', '|', '^', '<', '>']) {
            out.push_str(&format!("\"{}\"", a.replace('"', "\\\"")));
        } else {
            out.push_str(a);
        }
    }
    out
}

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Comment that marks a job's line in the crontab.
pub fn cron_marker(job: &str) -> String {
    format!("# sqlvanta:{}", job_slug(job))
}

/// The crontab line of a job.
pub fn cron_line(job: &str, cli: &Path, job_file: &Path, log: &Path, schedule: &Schedule) -> Result<String> {
    let when = match *schedule {
        Schedule::Hourly { minute } => format!("{minute} * * * *"),
        Schedule::Daily { hour, minute } => format!("{minute} {hour} * * *"),
        Schedule::Weekly { weekday, hour, minute } => format!("{minute} {hour} * * {}", weekday.num_days_from_sunday()),
        Schedule::EveryMinutes(n @ 1..=59) if 60 % n == 0 => format!("*/{n} * * * *"),
        Schedule::EveryMinutes(60) => "0 * * * *".into(),
        Schedule::EveryMinutes(n) if n % 60 == 0 && n < 1440 && 24 % (n / 60) == 0 => format!("0 */{} * * *", n / 60),
        Schedule::EveryMinutes(1440) => "0 0 * * *".into(),
        Schedule::EveryMinutes(_) => {
            return Err(Error::invalid("cron cannot repeat evenly at this interval: use one that divides an hour or a day"))
        }
    };
    let [a, b, file, l, log] = run_args(job_file, log);
    let command = format!("{} {a} {b} {} {l} {}", sh_quote(&cli.display().to_string()), sh_quote(&file), sh_quote(&log));
    if command.contains('\n') {
        return Err(Error::invalid("Paths with a line break cannot be scheduled"));
    }
    // cron reads an unescaped % as a line break.
    Ok(format!("{when} {} {}", command.replace('%', "\\%"), cron_marker(job)))
}

/// `current` with the job's line replaced by `line` (or removed).
pub fn merge_crontab(current: &str, job: &str, line: Option<&str>) -> String {
    let marker = cron_marker(job);
    let mut out: String = current.lines().filter(|l| !l.trim_end().ends_with(&marker)).map(|l| format!("{l}\n")).collect();
    if let Some(line) = line {
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// Run `program`, returning its output or its error text.
fn output(program: &str, args: &[String], stdin: Option<&str>) -> Result<String> {
    use std::io::Write;
    let mut cmd = Command::new(program);
    cmd.args(args).stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() }).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let mut child = cmd.spawn().map_err(|e| Error::invalid(format!("Cannot run {program}: {e}")))?;
    if let (Some(text), Some(mut pipe)) = (stdin, child.stdin.take()) {
        pipe.write_all(text.as_bytes())?;
    }
    let out = child.wait_with_output()?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(Error::invalid(format!("{program}: {}", String::from_utf8_lossy(&out.stderr).trim())))
    }
}

/// What registering a job will do on this computer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Registration {
    job: String,
    /// Shown to the user before anything runs.
    pub shown: String,
    /// `schtasks` arguments, or the crontab line.
    args: Vec<String>,
}

/// Prepare the registration (or, with `remove`, the removal) of a job.
pub fn registration(job: &str, cli: &Path, job_file: &Path, log: &Path, schedule: &Schedule, remove: bool) -> Result<Registration> {
    if cfg!(windows) {
        let args = if remove { schtasks_delete(job) } else { schtasks_create(job, cli, job_file, log, schedule)? };
        Ok(Registration { job: job.into(), shown: windows_command_line("schtasks", &args), args })
    } else if remove {
        Ok(Registration {
            job: job.into(),
            shown: format!("crontab: remove the line ending in \"{}\"", cron_marker(job)),
            args: Vec::new(),
        })
    } else {
        let line = cron_line(job, cli, job_file, log, schedule)?;
        Ok(Registration { job: job.into(), shown: format!("crontab: add the line\n{line}"), args: vec![line] })
    }
}

impl Registration {
    /// Change Task Scheduler or the crontab. Only call when the user asked.
    pub fn apply(&self) -> Result<()> {
        if cfg!(windows) {
            output("schtasks", &self.args, None).map(drop)
        } else {
            // "no crontab for user" is an error for -l: start from nothing.
            let current = match output("crontab", &["-l".into()], None) {
                Ok(t) => t,
                Err(e) if e.to_string().contains("no crontab") => String::new(),
                Err(e) => return Err(e),
            };
            let new = merge_crontab(&current, &self.job, self.args.first().map(String::as_str));
            output("crontab", &["-".into()], Some(&new)).map(drop)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schtasks_command() {
        let args = schtasks_create(
            "Nightly Shop",
            Path::new(r"C:\Program Files\SQLvanta\sqlvanta-cli.exe"),
            Path::new(r"C:\jobs\nightly shop.sqljob"),
            Path::new(r"C:\logs\n.log"),
            &Schedule::Weekly { weekday: Weekday::Fri, hour: 2, minute: 5 },
        )
        .unwrap();
        assert_eq!(
            windows_command_line("schtasks", &args),
            r#"schtasks /Create /F /TN SQLvanta\nightly-shop /TR "\"C:\Program Files\SQLvanta\sqlvanta-cli.exe\" job run \"C:\jobs\nightly shop.sqljob\" -l \"C:\logs\n.log\"" /SC WEEKLY /D FRI /ST 02:05"#
        );
        let every = |n| schtasks_create("x", Path::new("c"), Path::new("j"), Path::new("l"), &Schedule::EveryMinutes(n));
        assert!(every(15).unwrap().ends_with(&["MINUTE".into(), "/MO".into(), "15".into()]));
        assert!(every(2880).unwrap().ends_with(&["DAILY".into(), "/MO".into(), "2".into()]));
        assert!(every(1500).is_err());
        let long = "x".repeat(300);
        assert!(schtasks_create("x", Path::new(&long), Path::new("j"), Path::new("l"), &Schedule::Hourly { minute: 1 }).is_err());
    }

    #[test]
    fn crontab_lines() {
        let line = cron_line(
            "My job",
            Path::new("/opt/sqlvanta-cli"),
            Path::new("/home/a/it's 100%.sqljob"),
            Path::new("/var/log/j.log"),
            &Schedule::Weekly { weekday: Weekday::Sun, hour: 3, minute: 30 },
        )
        .unwrap();
        assert_eq!(line, r"30 3 * * 0 '/opt/sqlvanta-cli' job run '/home/a/it'\''s 100\%.sqljob' -l '/var/log/j.log' # sqlvanta:my-job");
        assert!(cron_line("x", Path::new("c"), Path::new("j"), Path::new("l"), &Schedule::EveryMinutes(7)).is_err());
        let merged =
            merge_crontab("MAILTO=a\n0 0 * * * old # sqlvanta:my-job\n1 1 * * * keep # sqlvanta:my-job-2\n", "My job", Some(&line));
        assert_eq!(merged, format!("MAILTO=a\n1 1 * * * keep # sqlvanta:my-job-2\n{line}\n"));
        assert_eq!(merge_crontab(&merged, "My job", None), "MAILTO=a\n1 1 * * * keep # sqlvanta:my-job-2\n");
    }
}
