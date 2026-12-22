//! Server tests for the SQL editor: grid saves inside a transaction, warnings,
//! LOAD DATA LOCAL, the profiler and routine parameters.
//!
//! Uses `SQLVANTA_TEST_MYSQL_URL`, `SQLVANTA_TEST_MARIADB_URL` and
//! `SQLVANTA_TEST_POSTGRES_URL`; tests are skipped when unset. Databases and
//! tables are named `sv_t_*` and dropped afterwards.

use sqlvanta_core::complete::routine_params_sql;
use sqlvanta_core::db::data::RowChange;
use sqlvanta_core::db::query::{profile_finish, profile_start};
use sqlvanta_core::db::{Cell, ExecOptions, StatementOutcome};
use sqlvanta_core::engine::{Connection, Session};
use sqlvanta_core::profile::ConnectionProfile;
use sqlvanta_core::sql::txn::TxnState;

fn unique(tag: &str) -> String {
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() % 100_000_000;
    format!("sv_t_{tag}_{t}_{}", std::process::id() % 10000)
}

async fn connect(var: &str) -> Option<Session> {
    let url = std::env::var(var).ok().filter(|s| !s.trim().is_empty())?;
    let (profile, password) = ConnectionProfile::from_url("test", &url).expect("valid test url");
    Some(Session::connect_with_ssh(profile, password.as_deref(), None).await.expect("connect"))
}

async fn run(c: &mut Connection, sql: &str) -> Vec<StatementOutcome> {
    let out = c.execute_script(sql, &ExecOptions { row_limit: 100, ..Default::default() }, &Default::default(), |_, _| {}).await;
    for o in &out {
        assert!(o.error.is_none(), "{}: {:?}", o.sql, o.error);
    }
    out
}

async fn count(c: &mut Connection, table: &str) -> String {
    run(c, &format!("SELECT COUNT(*) FROM {table}")).await[0].result_sets[0].rows[0][0].display()
}

fn insert(id: i64) -> Vec<RowChange> {
    vec![RowChange::Insert { values: vec![("id".into(), Cell::Int(id))] }]
}

async fn mysql_family(var: &str) {
    let Some(s) = connect(var).await else { return };
    let dialect = s.dialect();
    let db = unique("editor");
    let mut c = s.dedicated(30).await.expect("session");
    run(&mut c, &format!("CREATE DATABASE `{db}`")).await;
    let table = format!("`{db}`.t");
    run(&mut c, &format!("CREATE TABLE {table} (id INT PRIMARY KEY) ENGINE=InnoDB")).await;

    // A grid save inside a transaction stays part of it.
    let mut state = TxnState::default();
    for sql in ["START TRANSACTION", &format!("INSERT INTO {table} VALUES (1)")] {
        run(&mut c, sql).await;
        state.apply(sql, dialect, None);
    }
    c.apply_changes_nested(&db, "t", &insert(2), false).await.expect("nested save");
    // A failing save leaves the earlier work alone.
    assert!(c.apply_changes_nested(&db, "t", &insert(1), false).await.is_err());
    assert_eq!(count(&mut c, &table).await, "2");
    assert!(state.open);
    run(&mut c, "ROLLBACK").await;
    assert_eq!(count(&mut c, &table).await, "0");

    // With autocommit off the save waits for COMMIT.
    run(&mut c, "SET autocommit = 0").await;
    c.apply_changes_nested(&db, "t", &insert(3), false).await.expect("save with autocommit off");
    run(&mut c, "ROLLBACK").await;
    assert_eq!(count(&mut c, &table).await, "0");
    run(&mut c, "SET autocommit = 1").await;

    let out = run(&mut c, "SELECT CAST('abc' AS UNSIGNED)").await;
    assert!(!out[0].warning_list.is_empty(), "warnings are fetched");

    // LOAD DATA LOCAL reads the file the statement names, if the server lets it.
    let file = std::env::temp_dir().join(format!("{db}.csv"));
    std::fs::write(&file, "10\n11\n").unwrap();
    let path = file.to_string_lossy().replace('\\', "/");
    let load = format!("LOAD DATA LOCAL INFILE '{path}' INTO TABLE {table}");
    let out = c.execute_script(&load, &Default::default(), &Default::default(), |_, _| {}).await;
    std::fs::remove_file(&file).ok();
    match &out[0].error {
        None => assert_eq!(out[0].affected_rows, 2),
        Some(e) => {
            let e = e.to_lowercase();
            assert!(e.contains("local") || e.contains("not allowed") || e.contains("disabled"), "{e}");
        }
    }

    let select = format!("SELECT * FROM {table} WHERE id > 0");
    if let Connection::MySql(m) = &mut c {
        let start = profile_start(m).await;
        sqlvanta_core::db::query::explain(m, "SELECT 1").await.expect("explain");
        let _ = c.execute_script(&select, &Default::default(), &Default::default(), |_, _| {}).await;
        let Connection::MySql(m) = &mut c else { unreachable!() };
        let sections = profile_finish(m, &select, start).await;
        let titles: Vec<&str> = sections.iter().map(|s| s.title.as_str()).collect();
        assert_eq!(titles.len(), 4, "{titles:?}");
        assert!(!sections[0].table.rows.is_empty(), "EXPLAIN has rows");
        assert!(!sections[2].table.rows.is_empty(), "status counters changed");
    }

    run(&mut c, &format!("CREATE PROCEDURE `{db}`.p(IN a INT, OUT b VARCHAR(10)) SET b = a")).await;
    let out = run(&mut c, &routine_params_sql(dialect, &db).unwrap()).await;
    let rows = &out[0].result_sets[0].rows;
    assert_eq!(rows.len(), 2);
    assert!(rows[0][1].display().starts_with("IN a int"), "{}", rows[0][1].display());

    run(&mut c, &format!("DROP DATABASE `{db}`")).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn mysql_editor() {
    mysql_family("SQLVANTA_TEST_MYSQL_URL").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn mariadb_editor() {
    mysql_family("SQLVANTA_TEST_MARIADB_URL").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn postgres_editor() {
    let Some(s) = connect("SQLVANTA_TEST_POSTGRES_URL").await else { return };
    let table = unique("editor");
    let mut c = s.dedicated(30).await.expect("session");
    run(&mut c, &format!("CREATE TABLE public.{table} (id INT PRIMARY KEY)")).await;
    run(&mut c, "BEGIN").await;
    c.apply_changes_nested("public", &table, &insert(1), false).await.expect("nested save");
    assert!(c.apply_changes_nested("public", &table, &insert(1), false).await.is_err());
    assert_eq!(count(&mut c, &table).await, "1");
    run(&mut c, "ROLLBACK").await;
    assert_eq!(count(&mut c, &table).await, "0");

    let sql = routine_params_sql(s.dialect(), "public").unwrap();
    run(&mut c, &sql).await;
    run(&mut c, &format!("DROP TABLE public.{table}")).await;
}
