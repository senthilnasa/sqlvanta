//! `sqlvanta-cli job run` with the application closed: it connects by itself,
//! takes the password from the environment and writes the log. Needs
//! `SQLVANTA_TEST_MYSQL_URL`; skipped when unset.

use std::process::{Command, Output};

use sqlvanta_core::jobs::{self, Endpoint, Job, QueryTask, Task};
use sqlvanta_core::profile::ConnectionProfile;

#[test]
fn runs_a_job_file() {
    let Ok(url) = std::env::var("SQLVANTA_TEST_MYSQL_URL") else { return };
    let (p, password) = ConnectionProfile::from_url("test", &url).expect("valid test url");
    let dir = tempfile::tempdir().unwrap();
    let run = |file: &std::path::Path, log: &std::path::Path| -> Output {
        Command::new(env!("CARGO_BIN_EXE_sqlvanta-cli"))
            .args(["job", "run"])
            .arg(file)
            .arg("-l")
            .arg(log)
            .env("SQLVANTA_DATA_DIR", dir.path())
            .env("SQLVANTA_CONNECTIONS", format!("job test=mysql://{}@{}:{}", p.username, p.host, p.port))
            .env("SQLVANTA_JOB_TEST_PW", password.clone().unwrap_or_default())
            .output()
            .expect("run the CLI")
    };
    let save = |name: &str, sql: &str| {
        let source = Endpoint { connection: "job test".into(), database: String::new(), password_env: "SQLVANTA_JOB_TEST_PW".into() };
        let task = QueryTask { source, sql: sql.into(), ..Default::default() };
        let file = dir.path().join(format!("{name}.{}", jobs::EXTENSION));
        jobs::save(&file, &Job::new(name, Task::Query(Box::new(task)))).unwrap();
        if let Some(pw) = password.as_deref().filter(|p| p.len() > 3) {
            assert!(!std::fs::read_to_string(&file).unwrap().contains(pw), "a job file holds no password");
        }
        file
    };

    let log = dir.path().join("ok.log");
    let out = run(&save("ok", "SELECT 1"), &log);
    let text = std::fs::read_to_string(&log).unwrap_or_default();
    assert!(out.status.success(), "{}\n{text}", String::from_utf8_lossy(&out.stderr));
    assert!(text.contains("Connected to") && text.contains("finished: OK"), "{text}");

    let log = dir.path().join("bad.log");
    let out = run(&save("bad", "SELECT * FROM sv_no_such.table_here"), &log);
    assert!(!out.status.success(), "a failed job must set the exit code");
    assert!(std::fs::read_to_string(&log).unwrap().contains("ERROR"));
}
