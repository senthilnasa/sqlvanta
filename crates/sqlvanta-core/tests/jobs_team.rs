//! Unattended jobs on team connections, and mail only when a query returns
//! rows. Mail goes to a listener on 127.0.0.1. The part that needs a password
//! uses `SQLVANTA_TEST_MYSQL_URL` and is skipped when unset.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use sqlvanta_core::jobs::run::{run, RunOptions, RunReport};
use sqlvanta_core::jobs::{check_unattended, resolve, Endpoint, Job, QueryTask, Task};
use sqlvanta_core::mail::{NotifyWhen, Security};
use sqlvanta_core::profile::{ConnectionProfile, EngineKind};
use sqlvanta_core::schedule::Schedule;
use sqlvanta_core::shared::{self, Attachment, Attachments};
use sqlvanta_core::vault::{Cost, TeamKey, Vault};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use zeroize::Zeroizing;

const CHEAP: Cost = Cost { m_cost_kib: 256, t_cost: 1, p_cost: 1 };

/// A local SMTP server that counts the mails it is given.
async fn fake_smtp() -> (u16, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let mails = Arc::new(AtomicUsize::new(0));
    let count = mails.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let count = count.clone();
            tokio::spawn(async move {
                let (read, mut write) = stream.into_split();
                let mut lines = BufReader::new(read).lines();
                let mut in_data = false;
                let _ = write.write_all(b"220 test ESMTP\r\n").await;
                while let Ok(Some(line)) = lines.next_line().await {
                    let reply: &str = if in_data {
                        if line != "." {
                            continue;
                        }
                        in_data = false;
                        count.fetch_add(1, Ordering::SeqCst);
                        "250 queued"
                    } else if line == "DATA" {
                        in_data = true;
                        "354 go on"
                    } else if line == "QUIT" {
                        "221 bye"
                    } else {
                        "250 ok"
                    };
                    if write.write_all(format!("{reply}\r\n").as_bytes()).await.is_err() {
                        break;
                    }
                }
            });
        }
    });
    (port, mails)
}

/// Attach a new team file holding `connection` to the data folder `dir`.
fn attach(dir: &Path, connection: &ConnectionProfile, secret: Option<&str>, accept: bool) -> Attachment {
    let path = dir.join("team.json");
    shared::create(&path).unwrap();
    let mut sealed = BTreeMap::new();
    if let Some(secret) = secret {
        let (key, seal) = TeamKey::create("team passphrase", CHEAP).unwrap();
        shared::set_team(&path, &seal).unwrap();
        let secrets = BTreeMap::from([(String::new(), Zeroizing::new(secret.to_string()))]);
        sealed = shared::seal_secrets(&key, connection, &secrets).unwrap();
    }
    shared::put(&path, connection, None, &sealed).unwrap();
    let mut a = Attachment::new("Team", &path, false);
    if accept {
        a.overlays.entry(connection.id).or_default().accepted = shared::fingerprint(connection);
    }
    Attachments { files: vec![a.clone()] }.save(dir).unwrap();
    a
}

fn report_job(sql: &str, port: u16) -> Job {
    let task = QueryTask { source: Endpoint::new("Team DB", ""), sql: sql.into(), ..Default::default() };
    let mut job = Job::new("alert", Task::Query(Box::new(task)));
    job.schedule = Some(Schedule::Daily { hour: 2, minute: 0 });
    let m = &mut job.mail;
    (m.when, m.host, m.port, m.security) = (NotifyWhen::OnRows, "127.0.0.1".into(), port, Security::None);
    (m.from_email, m.to) = ("from@example.test".into(), "to@example.test".into());
    job
}

async fn run_in(job: &Job, data_dir: &Path) -> RunReport {
    run(job, data_dir, RunOptions::default()).await
}

#[tokio::test]
async fn a_team_job_mails_only_when_rows_come_back() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("shop.db");
    std::fs::File::create(&db).unwrap();
    let team =
        ConnectionProfile { name: "Team DB".into(), engine: EngineKind::Sqlite, host: db.display().to_string(), ..Default::default() };
    let (port, mails) = fake_smtp().await;

    attach(dir.path(), &team, None, false);
    let refused = run_in(&report_job("SELECT 1", port), dir.path()).await;
    assert!(!refused.ok && refused.summary.contains("review it"), "{}", refused.summary);
    assert!(check_unattended(dir.path(), &report_job("SELECT 1", port)).is_err());
    assert_eq!(mails.load(Ordering::SeqCst), 1, "a failure is mailed");

    std::fs::remove_file(dir.path().join("team.json")).unwrap();
    attach(dir.path(), &team, None, true);
    check_unattended(dir.path(), &report_job("SELECT 1", port)).unwrap();

    let empty = run_in(&report_job("SELECT 1 WHERE 1 = 0", port), dir.path()).await;
    assert!(empty.ok, "{}", empty.summary);
    assert_eq!(mails.load(Ordering::SeqCst), 1, "no rows, no mail");
    assert!(empty.lines.iter().any(|l| l.ends_with("No rows: no mail sent")));

    let found = run_in(&report_job("SELECT 1", port), dir.path()).await;
    assert!(found.ok && found.rows == 1, "{}", found.summary);
    assert_eq!(mails.load(Ordering::SeqCst), 2);

    let failed = run_in(&report_job("SELECT * FROM missing", port), dir.path()).await;
    assert!(!failed.ok, "{}", failed.summary);
    assert_eq!(mails.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn a_team_password_must_be_there_without_anyone() {
    let Some(url) = std::env::var("SQLVANTA_TEST_MYSQL_URL").ok().filter(|u| !u.is_empty()) else { return };
    let (mut team, password) = ConnectionProfile::from_url("Team DB", &url).unwrap();
    team.id = uuid::Uuid::new_v4();
    let dir = tempfile::tempdir().unwrap();
    let a = attach(dir.path(), &shared::strip(&team, true), password.as_deref(), true);
    let mut vault = Vault::create(dir.path(), "master password", CHEAP).unwrap();
    vault.set(&a.passphrase_key(), "team passphrase").unwrap();
    let job = report_job("SELECT 1", fake_smtp().await.0);

    std::env::remove_var("SQLVANTA_MASTER_PASSWORD");
    std::env::remove_var("SQLVANTA_PASSWORD");
    let refusal = check_unattended(dir.path(), &job).unwrap_err().to_string();
    assert!(refusal.contains("Unattended passwords"), "{refusal}");
    let manual = Job { schedule: None, ..job.clone() };
    check_unattended(dir.path(), &manual).unwrap();

    // With the vault open, the team's shared password is found.
    std::env::set_var("SQLVANTA_MASTER_PASSWORD", "master password");
    let found = resolve(dir.path(), &job.task.endpoints()[0].clone()).unwrap();
    assert!(found.password.is_some());
    check_unattended(dir.path(), &job).unwrap();
    let done = run_in(&job, dir.path()).await;
    std::env::remove_var("SQLVANTA_MASTER_PASSWORD");
    assert!(done.ok, "{}", done.summary);
}
