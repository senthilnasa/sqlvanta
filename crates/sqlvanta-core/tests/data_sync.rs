//! Data synchronisation against every engine. SQLite always runs; the servers
//! run when `SQLVANTA_TEST_*_URL` is set. Each test creates and drops its own
//! throwaway database (or schema / file).

use sqlvanta_core::compare::data::{apply_both, Direction, Range, RowState, TablePlan, TableSpec};
use sqlvanta_core::compare::sync::{run, SyncJob};
use sqlvanta_core::db::{CancelToken, ExecOptions};
use sqlvanta_core::engine::{Connection, Dialect, Session};
use sqlvanta_core::profile::{ConnectionProfile, EngineKind};

async fn connect(var: &str) -> Option<Session> {
    let url = std::env::var(var).ok().filter(|s| !s.trim().is_empty())?;
    let (profile, password) = ConnectionProfile::from_url("test", &url).expect("valid test url");
    Some(Session::connect(profile, password.as_deref()).await.expect("connect"))
}

async fn run_sql(c: &mut Connection, sql: &str) {
    for o in c.execute_script(sql, &ExecOptions::default(), &CancelToken::new(), |_, _| {}).await {
        assert!(o.ok(), "{}: {:?}", o.sql, o.error);
    }
}

async fn scalar(c: &mut Connection, sql: &str) -> String {
    let out = c.execute_script(sql, &ExecOptions::default(), &CancelToken::new(), |_, _| {}).await;
    assert!(out[0].ok(), "{sql}: {:?}", out[0].error);
    out[0].result_sets[0].rows[0][0].display()
}

/// The two databases of a test: how to create and drop them.
fn ddl(d: Dialect, name: &str) -> (String, String) {
    match d {
        Dialect::MySql => (format!("CREATE DATABASE `{name}` CHARACTER SET utf8mb4"), format!("DROP DATABASE IF EXISTS `{name}`")),
        Dialect::Postgres => (format!("CREATE SCHEMA {name}"), format!("DROP SCHEMA IF EXISTS {name} CASCADE")),
        Dialect::SqlServer => (format!("CREATE DATABASE [{name}]"), format!("DROP DATABASE IF EXISTS [{name}]")),
        // Oracle data sync is tested in tests/oracle.rs.
        Dialect::Sqlite | Dialect::Oracle => (String::new(), String::new()),
    }
}

/// Two tables with differences: composite key, unicode, NULL, binary-safe text.
async fn fill(c: &mut Connection, db: &str, source: bool) {
    let d = c.dialect();
    let text = match d {
        Dialect::SqlServer => "nvarchar(100)",
        _ => "varchar(100)",
    };
    let n = if d == Dialect::SqlServer { "N" } else { "" };
    let t = d.qualified(db, "items");
    run_sql(c, &format!("CREATE TABLE {t} (id int NOT NULL, part int NOT NULL, name {text}, qty int, PRIMARY KEY (id, part))")).await;
    let rows: Vec<String> = (1..=2500)
        .filter(|i| if source { i % 97 != 0 } else { i % 89 != 0 })
        .map(|i| {
            let name = if !source && i % 101 == 0 { format!("old {i}") } else { format!("item '{i}' ü") };
            let qty = if i % 10 == 0 { "NULL".to_string() } else { i.to_string() };
            format!("({i}, {}, {n}'{}', {qty})", i % 3, name.replace('\'', "''"))
        })
        .collect();
    for part in rows.chunks(500) {
        run_sql(c, &format!("INSERT INTO {t} (id, part, name, qty) VALUES {}", part.join(","))).await;
    }
}

async fn count(c: &mut Connection, db: &str) -> String {
    let sql = format!("SELECT COUNT(*) FROM {}", c.dialect().qualified(db, "items"));
    scalar(c, &sql).await
}

async fn scenario(s: &Session, a: &str, b: &str, label: &str) {
    let mut c = s.dedicated(0).await.unwrap();
    fill(&mut c, a, true).await;
    fill(&mut c, b, false).await;
    let dir = tempfile::tempdir().unwrap();
    let job = SyncJob {
        source: sqlvanta_core::compare::sync::JobEnd { connection: "x".into(), database: a.into() },
        target: sqlvanta_core::compare::sync::JobEnd { connection: "x".into(), database: b.into() },
        tables: vec![TableSpec { table: "items".into(), ..Default::default() }],
        chunk_rows: 200,
        execute: false,
        delete_extra: true,
        script: Some(dir.path().join("sync.sql")),
        log: Some(dir.path().join("sync.log")),
        ..Default::default()
    };
    let cancel = CancelToken::new();
    // Compare only: nothing is written.
    let before = count(&mut c, b).await;
    let dry = run(s, s, &job, &cancel, |_| {}).await.unwrap();
    let r = &dry.tables[0];
    assert!(r.errors.is_empty(), "{label}: {:?}", r.errors);
    // 25 rows are missing in the source, 28 in the target; 25 of the 101-multiples are old.
    let only_source = (1..=2500).filter(|i| i % 89 == 0 && i % 97 != 0).count() as u64;
    let only_target = (1..=2500).filter(|i| i % 97 == 0 && i % 89 != 0).count() as u64;
    let changed = (1..=2500).filter(|i| i % 101 == 0 && i % 89 != 0 && i % 97 != 0).count() as u64;
    assert_eq!((r.inserted, r.updated, r.deleted), (only_source, changed, only_target), "{label}");
    assert_eq!(count(&mut c, b).await, before);
    let script = std::fs::read_to_string(dir.path().join("sync.sql")).unwrap();
    assert!(script.contains("INSERT INTO") && script.contains("DELETE FROM"), "{script}");

    // With a condition nothing is deleted and only matching rows are copied.
    let filtered = SyncJob {
        tables: vec![TableSpec { table: "items".into(), where_clause: "id <= 500".into(), ..Default::default() }],
        ..job.clone()
    };
    let w = run(s, s, &filtered, &cancel, |_| {}).await.unwrap();
    let r = &w.tables[0];
    assert_eq!(r.deleted, 0, "{label}");
    assert_eq!(r.inserted, (1..=500).filter(|i| i % 89 == 0 && i % 97 != 0).count() as u64, "{label}");

    // Two-way: extra target rows go back to the source, which wins on conflicts.
    let both = SyncJob { execute: true, two_way: true, script: None, ..job.clone() };
    let done = run(s, s, &both, &cancel, |_| {}).await.unwrap();
    let r = &done.tables[0];
    assert!(r.errors.is_empty() && !r.rolled_back, "{label}: {:?}", r.errors);
    assert_eq!((r.inserted, r.updated, r.deleted, r.to_source), (only_source, changed, 0, only_target), "{label}");
    assert_eq!(count(&mut c, a).await, count(&mut c, b).await, "{label}");
    let again = run(s, s, &SyncJob { execute: false, script: None, ..job.clone() }, &cancel, |_| {}).await.unwrap();
    assert!(again.tables[0].is_identical(), "{label}: {:?}", again.tables[0]);
    assert!(std::fs::read_to_string(dir.path().join("sync.log")).unwrap().contains("items:"));

    // Compare columns decide what differs; copy columns what is written.
    let t = c.dialect().qualified(b, "items");
    run_sql(&mut c, &format!("UPDATE {t} SET qty = -1 WHERE id = 1; UPDATE {t} SET name = 'zzz' WHERE id = 2")).await;
    let only_name = SyncJob {
        tables: vec![TableSpec { table: "items".into(), compare_columns: vec!["name".into()], ..Default::default() }],
        execute: true,
        script: None,
        ..job.clone()
    };
    let r = run(s, s, &only_name, &cancel, |_| {}).await.unwrap();
    assert_eq!(r.tables[0].updated, 1, "{label}: {:?}", r.tables[0]);
    assert_eq!(scalar(&mut c, &format!("SELECT qty FROM {t} WHERE id = 1")).await, "-1");

    // The visual compare reads one range with identical rows kept.
    let mut other = s.dedicated(0).await.unwrap();
    let plan = TablePlan::load(&mut c, a, &mut other, b, &TableSpec { table: "items".into(), ..Default::default() }).await.unwrap();
    let bound = plan.next_bound(&mut c, &None, 100).await.unwrap().unwrap();
    let chunk = plan.chunk(&mut c, &mut other, &Range { after: None, upto: Some(bound) }, false, true).await.unwrap();
    assert_eq!(chunk.source_rows, 100, "{label}");
    assert_eq!(chunk.rows.iter().filter(|r| r.state == RowState::Different).count(), 1, "{label}");
    assert!(chunk.rows.iter().any(|r| r.state == RowState::Same));

    // Apply one chosen row each way.
    let changed = chunk.rows.iter().find(|r| r.state == RowState::Different).unwrap();
    let (on_target, on_source) = plan.statements_for([(changed, Direction::ToSource)]);
    apply_both(s, s, &on_target, &on_source).await.unwrap();
    let source_table = c.dialect().qualified(a, "items");
    assert_eq!(scalar(&mut c, &format!("SELECT qty FROM {source_table} WHERE id = 1")).await, "-1", "{label}");
    // A failing statement undoes the whole set.
    let bad = vec![format!("DELETE FROM {t} WHERE id = 1"), "DELETE FROM no_such_table_x".to_string()];
    assert!(apply_both(s, s, &bad, &[]).await.is_err());
    assert_eq!(scalar(&mut c, &format!("SELECT COUNT(*) FROM {t} WHERE id = 1")).await, "1", "{label}");
}

async fn on_server(var: &str) {
    let Some(s) = connect(var).await else {
        println!("{var} not set: skipping");
        return;
    };
    let engine = var.trim_start_matches("SQLVANTA_TEST_").trim_end_matches("_URL").to_lowercase();
    let tag = format!("sv_sync_{engine}_{}", std::process::id());
    let (a, b) = (format!("{tag}_a"), format!("{tag}_b"));
    let mut c = s.dedicated(0).await.unwrap();
    for db in [&a, &b] {
        let (create, drop) = ddl(c.dialect(), db);
        run_sql(&mut c, &drop).await;
        run_sql(&mut c, &create).await;
    }
    let result = {
        use futures_util::FutureExt;
        std::panic::AssertUnwindSafe(scenario(&s, &a, &b, var)).catch_unwind().await
    };
    for db in [&a, &b] {
        let drop = ddl(c.dialect(), db).1;
        run_sql(&mut c, &drop).await;
    }
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
}

#[tokio::test]
async fn mysql() {
    on_server("SQLVANTA_TEST_MYSQL_URL").await;
}

#[tokio::test]
async fn mariadb() {
    on_server("SQLVANTA_TEST_MARIADB_URL").await;
}

#[tokio::test]
async fn postgres() {
    on_server("SQLVANTA_TEST_POSTGRES_URL").await;
}

#[tokio::test]
async fn sql_server() {
    on_server("SQLVANTA_TEST_MSSQL_URL").await;
}

#[tokio::test]
async fn sqlite() {
    let dir = tempfile::tempdir().unwrap();
    let file = |n: &str| ConnectionProfile {
        engine: EngineKind::Sqlite,
        host: dir.path().join(n).to_string_lossy().into_owned(),
        ..Default::default()
    };
    // One connection with the second database attached.
    let s = Session::connect(file("a.db"), None).await.unwrap();
    let mut c = s.dedicated(0).await.unwrap();
    run_sql(&mut c, "SELECT 1").await;
    let b = Session::connect(file("b.db"), None).await.unwrap();
    let mut cb = b.dedicated(0).await.unwrap();
    fill(&mut c, "main", true).await;
    fill(&mut cb, "main", false).await;
    let job = SyncJob {
        source: sqlvanta_core::compare::sync::JobEnd { connection: "a".into(), database: "main".into() },
        target: sqlvanta_core::compare::sync::JobEnd { connection: "b".into(), database: "main".into() },
        all_tables: true,
        delete_extra: true,
        chunk_rows: 300,
        ..Default::default()
    };
    let r = run(&s, &b, &job, &CancelToken::new(), |_| {}).await.unwrap();
    assert!(r.tables[0].errors.is_empty(), "{:?}", r.tables[0]);
    assert_eq!(count(&mut c, "main").await, count(&mut cb, "main").await);
    let again = run(&s, &b, &job, &CancelToken::new(), |_| {}).await.unwrap();
    assert!(again.tables[0].is_identical(), "{:?}", again.tables[0]);
}
