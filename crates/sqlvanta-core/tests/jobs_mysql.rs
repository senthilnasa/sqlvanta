//! Dump options, copying between servers and saved jobs against real servers
//! (`SQLVANTA_TEST_MYSQL_URL`, `SQLVANTA_TEST_MARIADB_URL`); skipped when
//! unset. Every database is called `sv_j_*` and dropped by its test.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use mysql_async::prelude::*;
use sqlvanta_core::backup::{self, DumpOptions, DumpStats, RestoreOptions, RestoreStats};
use sqlvanta_core::copy::{copy_database, CopyOptions};
use sqlvanta_core::db::{CancelToken, Session};
use sqlvanta_core::engine;
use sqlvanta_core::jobs::run::{run, RunOptions, RunReport};
use sqlvanta_core::jobs::{BackupTask, DataSyncTask, DbSelect, Endpoint, ImportTask, Job, QueryTask, SchemaSyncTask, Task};
use sqlvanta_core::mail::{NotifyWhen, Security};
use sqlvanta_core::profile::ConnectionProfile;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

static COUNTER: AtomicU32 = AtomicU32::new(0);
const SERVERS: [&str; 2] = ["SQLVANTA_TEST_MYSQL_URL", "SQLVANTA_TEST_MARIADB_URL"];

fn unique(tag: &str) -> String {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() % 100_000_000;
    format!("sv_j_{tag}_{t}_{n}_{}", std::process::id() % 1000)
}

fn profile(var: &str) -> Option<(ConnectionProfile, Option<String>)> {
    let url = std::env::var(var).ok().filter(|s| !s.trim().is_empty())?;
    Some(ConnectionProfile::from_url("test", &url).expect("valid test url"))
}

async fn connect(var: &str) -> Option<Session> {
    let (p, pw) = profile(var)?;
    Some(Session::connect(p, pw.as_deref()).await.expect("connect"))
}

/// Run statements on one connection, inside `db` when given.
async fn exec(s: &Session, db: &str, statements: &[&str]) {
    let mut c = s.dedicated().await.unwrap();
    if !db.is_empty() {
        c.query_drop(format!("USE `{db}`")).await.unwrap();
    }
    for sql in statements {
        c.query_drop(*sql).await.unwrap_or_else(|e| panic!("{sql}\n=> {e}"));
    }
    let _ = c.disconnect().await;
}

async fn scalar(s: &Session, sql: &str) -> String {
    let mut c = s.conn().await.unwrap();
    let v: Option<Option<String>> = c.query_first(sql).await.unwrap_or_else(|e| panic!("{sql}\n=> {e}"));
    v.flatten().unwrap_or_default()
}

async fn drop_db(s: &Session, db: &str) {
    exec(s, "", &[&format!("DROP DATABASE IF EXISTS `{db}`")]).await;
}

async fn fixture(s: &Session, db: &str) {
    exec(s, "", &[&format!("CREATE DATABASE `{db}` DEFAULT CHARACTER SET utf8mb4")]).await;
    exec(
        s,
        db,
        &[
            "CREATE TABLE t (id INT NOT NULL AUTO_INCREMENT PRIMARY KEY, name VARCHAR(60), doc JSON, raw BLOB)",
            "CREATE TABLE other (id INT NOT NULL PRIMARY KEY)",
            "INSERT INTO t (name, doc, raw) VALUES ('Ünïcödé 😀', '{\"a\": [1, \"it''s\"]}', UNHEX('00FF0A27')), \
             ('O''Brien \\\\', NULL, NULL), (NULL, '[]', UNHEX(''))",
            "INSERT INTO other VALUES (1), (2)",
            "CREATE VIEW v AS SELECT id, name FROM t",
            "CREATE PROCEDURE p() SELECT COUNT(*) FROM t",
            "CREATE TRIGGER trg BEFORE INSERT ON t FOR EACH ROW SET NEW.name = TRIM(NEW.name)",
        ],
    )
    .await;
}

/// Everything about the rows of `t`, so that two copies can be compared.
async fn rows_of(s: &Session, db: &str) -> String {
    scalar(
        s,
        &format!(
            "SELECT GROUP_CONCAT(CONCAT_WS('|', id, COALESCE(name, '~'), COALESCE(CAST(doc AS CHAR), '~'), \
             COALESCE(HEX(raw), '~')) ORDER BY id SEPARATOR '\\n') FROM `{db}`.t"
        ),
    )
    .await
    .replace(", ", ",")
    .replace(": ", ":")
}

async fn dump(s: &Session, o: &DumpOptions, path: &Path) -> DumpStats {
    backup::dump_to_file(s, o, path, &mut |_| {}, &CancelToken::new()).await.expect("dump")
}

async fn restore(s: &Session, path: &Path, opts: RestoreOptions) -> RestoreStats {
    backup::restore_file(s, path, opts, &mut |_| {}, &CancelToken::new()).await.expect("restore")
}

#[tokio::test]
async fn dump_options_round_trip() {
    for var in SERVERS {
        let Some(s) = connect(var).await else { continue };
        let (src, dst) = (unique("src"), unique("dst"));
        fixture(&s, &src).await;
        let original = rows_of(&s, &src).await;
        let dir = tempfile::tempdir().unwrap();
        let into = |db: &str| RestoreOptions { target_database: Some(db.into()), ..Default::default() };

        // zip, one row per INSERT, table locks, lock and disable keys around data.
        let o = DumpOptions {
            zip: true,
            bulk_insert: false,
            single_transaction: false,
            lock_tables: true,
            lock_inserts: true,
            disable_keys: true,
            flush_logs: false,
            ..DumpOptions::for_database(&src)
        };
        let file = dir.path().join("a.zip");
        dump(&s, &o, &file).await;
        let r = restore(&s, &file, into(&dst)).await;
        assert!(r.ok(), "{var} zip: {:?}", r.failed);
        assert_eq!(rows_of(&s, &dst).await, original, "{var} zip");
        drop_db(&s, &dst).await;

        // One file per object, in a folder with a time stamp; restore its zip form.
        let o = DumpOptions { file_per_object: true, timestamp: true, ..DumpOptions::for_database(&src) };
        let stats = dump(&s, &o, &dir.path().join("split.sql")).await;
        assert!(stats.path.is_dir(), "{}", stats.path.display());
        assert!(std::fs::read_dir(&stats.path).unwrap().count() >= 5, "{var}: a file per object");
        let o = DumpOptions { file_per_object: true, zip: true, ..DumpOptions::for_database(&src) };
        let file = dir.path().join("split.zip");
        dump(&s, &o, &file).await;
        let r = restore(&s, &file, into(&dst)).await;
        assert!(r.ok(), "{var} split zip: {:?}", r.failed);
        assert_eq!(rows_of(&s, &dst).await, original, "{var} split zip");
        drop_db(&s, &dst).await;

        // Only chosen objects.
        let mut o = DumpOptions::for_database(&src);
        o.objects = Some(vec![backup::DumpObject { kind: sqlvanta_core::db::meta::ObjectKind::Table, name: "other".into() }]);
        let file = dir.path().join("one.sql");
        let stats = dump(&s, &o, &file).await;
        assert_eq!((stats.tables, stats.views, stats.routines), (1, 0, 0), "{var}");

        // Dropping the database is off unless asked for, and then it works.
        let plain = dir.path().join("plain.sql");
        dump(&s, &DumpOptions::for_database(&src), &plain).await;
        assert!(!std::fs::read_to_string(&plain).unwrap().contains("DROP DATABASE"), "{var}");
        let dropping = dir.path().join("drop.sql");
        dump(&s, &DumpOptions { drop_database: true, ..DumpOptions::for_database(&src) }, &dropping).await;
        assert!(std::fs::read_to_string(&dropping).unwrap().contains("DROP DATABASE IF EXISTS"), "{var}");
        exec(&s, &src, &["CREATE TABLE added_later (id INT)"]).await;
        let r = restore(&s, &dropping, RestoreOptions::default()).await;
        assert!(r.ok(), "{var} drop database: {:?}", r.failed);
        let left = format!("SELECT COUNT(*) FROM information_schema.tables WHERE table_schema='{src}' AND table_name='added_later'");
        assert_eq!(scalar(&s, &left).await, "0", "{var}: the database was dropped and rebuilt");

        // Append keeps what is in the file.
        let file = dir.path().join("append.sql");
        let o = DumpOptions { append: true, data: false, ..DumpOptions::for_database(&src) };
        dump(&s, &o, &file).await;
        let first = std::fs::metadata(&file).unwrap().len();
        dump(&s, &o, &file).await;
        assert!(std::fs::metadata(&file).unwrap().len() > first, "{var}");

        // Failing statements go to the error log, and the rest still runs.
        let script = dir.path().join("bad.sql");
        std::fs::write(&script, "SELECT 1;\nSELECT * FROM sv_no_such_table;\nSELECT 2;\n").unwrap();
        let log = dir.path().join("bad.errors.log");
        let opts = RestoreOptions { continue_on_error: true, error_log: Some(log.clone()), ..into(&src) };
        let r = restore(&s, &script, opts).await;
        assert_eq!(r.error_count, 1, "{var}");
        assert!(std::fs::read_to_string(&log).unwrap().contains("sv_no_such_table"), "{var}");

        drop_db(&s, &src).await;
    }
}

#[tokio::test]
async fn copies_between_mysql_and_mariadb_in_both_directions() {
    let (Some(my), Some(maria)) = (connect(SERVERS[0]).await, connect(SERVERS[1]).await) else { return };
    for (from, to, label) in [(&my, &maria, "MySQL to MariaDB"), (&maria, &my, "MariaDB to MySQL"), (&my, &my, "same server")] {
        let (src, dst) = (unique("csrc"), unique("cdst"));
        fixture(from, &src).await;
        let go = |opts: CopyOptions| {
            let (src, dst) = (src.clone(), dst.clone());
            async move { copy_database(from, &src, to, &dst, &opts, &mut |_| {}, &CancelToken::new()).await }
        };
        let stats = go(CopyOptions::default()).await.unwrap_or_else(|e| panic!("{label}: {e}"));
        assert!(stats.ok(), "{label}: {:?}", stats.failed);
        assert_eq!((stats.tables, stats.views, stats.routines, stats.triggers), (2, 1, 1, 1), "{label}");
        assert_eq!(rows_of(to, &dst).await, rows_of(from, &src).await, "{label}");

        // Existing objects are not overwritten without "drop if exists".
        let refused = go(CopyOptions::default()).await.expect_err(label);
        assert!(refused.to_string().contains("already"), "{label}: {refused}");
        let again = go(CopyOptions { drop_if_exists: true, data: false, ..Default::default() }).await.expect(label);
        assert!(again.ok(), "{label}: {:?}", again.failed);
        assert_eq!(scalar(to, &format!("SELECT COUNT(*) FROM `{dst}`.t")).await, "0", "{label}: structure only");

        // A database is never copied onto itself.
        assert!(copy_database(from, &src, from, &src, &CopyOptions::default(), &mut |_| {}, &CancelToken::new()).await.is_err());
        drop_db(from, &src).await;
        drop_db(to, &dst).await;
    }
}

/// A local SMTP server that accepts one login and collects the mails.
async fn fake_smtp() -> (u16, Arc<Mutex<Vec<String>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let log = log.clone();
            tokio::spawn(async move {
                let (read, mut write) = stream.into_split();
                let mut lines = BufReader::new(read).lines();
                let mut in_data = false;
                let _ = write.write_all(b"220 test ESMTP\r\n").await;
                while let Ok(Some(line)) = lines.next_line().await {
                    log.lock().unwrap().push(line.clone());
                    let reply: &str = if in_data {
                        if line != "." {
                            continue;
                        }
                        in_data = false;
                        "250 queued"
                    } else if line.starts_with("EHLO") {
                        "250-test\r\n250 AUTH PLAIN LOGIN"
                    } else if line.starts_with("AUTH") {
                        "235 ok"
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
    (port, seen)
}

async fn run_job(job: &Job, data_dir: &Path, sessions: &HashMap<String, Arc<engine::Session>>) -> RunReport {
    let report = run(job, data_dir, RunOptions { sessions: sessions.clone(), ..Default::default() }).await;
    assert!(report.ok, "{}: {}\n{}", job.name, report.summary, report.lines.join("\n"));
    assert!(std::fs::read_to_string(&report.log_file).unwrap().contains("finished: OK"));
    report
}

#[tokio::test]
async fn every_job_type_runs() {
    let Some(s) = connect(SERVERS[0]).await else { return };
    let (p, pw) = profile(SERVERS[0]).unwrap();
    let open = engine::Session::connect_with_ssh(p, pw.as_deref(), None).await.expect("connect");
    let sessions = HashMap::from([("here".to_string(), Arc::new(open))]);
    let (src, dst) = (unique("jsrc"), unique("jdst"));
    fixture(&s, &src).await;
    exec(&s, "", &[&format!("CREATE DATABASE `{dst}`")]).await;
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    let at = |db: &str| Endpoint::new("here", db);

    // Schema sync builds the target, data sync fills it.
    let script = data.join("schema.sql");
    let task =
        SchemaSyncTask { source: at(&src), target: at(&dst), apply: true, script_file: script.display().to_string(), ..Default::default() };
    run_job(&Job::new("schema", Task::SchemaSync(Box::new(task))), data, &sessions).await;
    assert!(std::fs::read_to_string(&script).unwrap().contains("CREATE TABLE"));
    let task = DataSyncTask { source: at(&src), target: at(&dst), chunk_rows: 2, ..Default::default() };
    run_job(&Job::new("data", Task::DataSync(Box::new(task))), data, &sessions).await;
    assert_eq!(rows_of(&s, &dst).await, rows_of(&s, &src).await);

    let csv: PathBuf = data.join("other.csv");
    std::fs::write(&csv, "id\n10\n11\n").unwrap();
    let task = ImportTask { target: at(&dst), table: "other".into(), file: csv.display().to_string(), ..Default::default() };
    run_job(&Job::new("import", Task::Import(Box::new(task))), data, &sessions).await;
    assert_eq!(scalar(&s, &format!("SELECT COUNT(*) FROM `{dst}`.other")).await, "4");

    let out = data.join("out");
    let task = BackupTask {
        source: at(""),
        databases: DbSelect::Named(vec![src.clone(), dst.clone()]),
        output_dir: out.clone(),
        keep_last: 1,
        options: DumpOptions { timestamp: true, gzip: true, ..Default::default() },
    };
    let job = Job::new("nightly", Task::Backup(Box::new(task)));
    let first = run_job(&job, data, &sessions).await;
    assert!(first.files[0].to_string_lossy().ends_with(".sql.gz"));
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    run_job(&job, data, &sessions).await;
    assert_eq!(std::fs::read_dir(&out).unwrap().count(), 1, "only the newest backup is kept");

    // A report, mailed through the fake server with login and attachment.
    let (port, seen) = fake_smtp().await;
    let task = QueryTask {
        source: at(&src),
        sql: "SELECT id, name FROM t ORDER BY id; SELECT COUNT(*) AS n FROM other".into(),
        html: true,
        csv: true,
        include_query: true,
        ..Default::default()
    };
    let mut job = Job::new("report", Task::Query(Box::new(task)));
    let m = &mut job.mail;
    (m.when, m.host, m.port, m.security) = (NotifyWhen::Always, "127.0.0.1".into(), port, Security::None);
    (m.user, m.password_env) = ("reporter".into(), "CARGO_PKG_NAME".into());
    (m.from_name, m.from_email, m.reply_to) = ("Reports".into(), "from@example.test".into(), "reply@example.test".into());
    (m.to, m.cc, m.bcc) = ("a@example.test; b@example.test".into(), "c@example.test".into(), "d@example.test".into());
    m.subject = "Numbers".into();
    let report = run_job(&job, data, &sessions).await;
    assert!(report.html.contains("<table") && !report.attachments.is_empty());
    let mail = seen.lock().unwrap().join("\n");
    assert!(mail.contains("AUTH PLAIN"), "{mail}");
    for who in ["a", "b", "c", "d"] {
        assert!(mail.contains(&format!("RCPT TO:<{who}@example.test>")), "{who}: {mail}");
    }
    for part in ["Subject: Numbers", "Reply-To: reply@example.test", "Content-Disposition: attachment", "text/html"] {
        assert!(mail.contains(part), "{part} missing in:\n{mail}");
    }
    assert!(!mail.contains("Bcc:"), "blind copies stay blind");

    // A failing query: the job fails, aborts and says so.
    let task = QueryTask { source: at(&src), sql: "SELECT * FROM sv_missing; SELECT 1".into(), ..Default::default() };
    let failed = run(&Job::new("bad", Task::Query(Box::new(task))), data, RunOptions { sessions, ..Default::default() }).await;
    assert!(!failed.ok && failed.summary.starts_with("Failed"), "{}", failed.summary);

    drop_db(&s, &src).await;
    drop_db(&s, &dst).await;
}
