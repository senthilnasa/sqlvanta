//! Upsert, server variables, the statement timeout and the data comparison of
//! the command line, per engine. SQLite always runs; the servers run when
//! `SQLVANTA_TEST_*_URL` is set. Each test creates and drops its own database.

use std::time::{Duration, Instant};

use sqlvanta_core::compare::data::{apply_both, chunk_inserts, compare_table_any, DataCompareOptions};
use sqlvanta_core::db::{CancelToken, ExecOptions, StatementOutcome};
use sqlvanta_core::engine::{Connection, Dialect, Session};
use sqlvanta_core::io::import::{import_table, ImportMode, ImportOptions, Record, RowSource, TargetTable};
use sqlvanta_core::profile::{ConnectionProfile, EngineKind};

async fn connect(var: &str) -> Option<Session> {
    let url = std::env::var(var).ok().filter(|s| !s.trim().is_empty())?;
    let (profile, password) = ConnectionProfile::from_url("test", &url).expect("valid test url");
    Some(Session::connect(profile, password.as_deref()).await.expect("connect"))
}

async fn sqlite(dir: &std::path::Path, file: &str) -> Session {
    let profile = ConnectionProfile {
        name: "test".into(),
        engine: EngineKind::Sqlite,
        host: dir.join(file).display().to_string(),
        ..Default::default()
    };
    Session::connect(profile, None).await.expect("open")
}

async fn outcomes(c: &mut Connection, sql: &str) -> Vec<StatementOutcome> {
    c.execute_script(sql, &ExecOptions::default(), &CancelToken::new(), |_, _| {}).await
}

async fn run_sql(c: &mut Connection, sql: &str) {
    for o in outcomes(c, sql).await {
        assert!(o.ok(), "{}: {:?}", o.sql, o.error);
    }
}

async fn rows(c: &mut Connection, sql: &str) -> Vec<Vec<String>> {
    let out = outcomes(c, sql).await;
    assert!(out[0].ok(), "{sql}: {:?}", out[0].error);
    out[0].result_sets[0].rows.iter().map(|r| r.iter().map(|c| c.display()).collect()).collect()
}

fn unique(what: &str) -> String {
    format!("sv_eng_{what}_{}", std::process::id())
}

fn records(data: &[&[&str]]) -> RowSource {
    use sqlvanta_core::db::Cell;
    let rows: Vec<_> = data
        .iter()
        .enumerate()
        .map(|(i, r)| {
            let values = r.iter().map(|v| if *v == "NULL" { Cell::Null } else { Cell::Text((*v).into()) }).collect();
            Ok(Record { line: i as u64 + 1, values })
        })
        .collect();
    RowSource::Iter(Box::new(rows.into_iter()))
}

// ----------------------------------------------------------------- upsert

#[tokio::test]
async fn sql_server_upsert() {
    let Some(s) = connect("SQLVANTA_TEST_MSSQL_URL").await else { return };
    let db = unique("upsert");
    let mut admin = s.dedicated(0).await.unwrap();
    run_sql(&mut admin, &format!("CREATE DATABASE [{db}]")).await;
    let t = Dialect::SqlServer.qualified(&db, "t");
    let k = Dialect::SqlServer.qualified(&db, "k");
    run_sql(
        &mut admin,
        &format!(
            "CREATE TABLE {t} (id int IDENTITY(1,1) PRIMARY KEY, name nvarchar(20) NOT NULL, d date, b varbinary(8));\n\
             CREATE TABLE {k} (code nvarchar(10) PRIMARY KEY, seq int IDENTITY(1,1), note nvarchar(20))"
        ),
    )
    .await;
    let opts = ImportOptions { mode: ImportMode::Upsert, transaction: true, ..Default::default() };
    let columns: Vec<String> = ["id", "name", "d", "b"].map(String::from).to_vec();
    let job = TargetTable { name: "t".into(), ..Default::default() };
    let cancel = CancelToken::new();
    let first: &[&[&str]] = &[&["1", "a", "NULL", "NULL"], &["2", "b", "NULL", "NULL"]];
    let r = import_table(&mut admin, &db, &job, &columns, records(first), &opts, &cancel, &mut |_| {}).await.unwrap();
    assert!(r.ok(), "{:?}", r.errors);
    // One update, one insert with its own identity value, and a key twice.
    let second: &[&[&str]] = &[&["2", "B's", "2026-01-31", "NULL"], &["7", "g", "NULL", "NULL"], &["7", "h", "NULL", "NULL"]];
    let r = import_table(&mut admin, &db, &job, &columns, records(second), &opts, &cancel, &mut |_| {}).await.unwrap();
    assert!(r.ok() && r.errors.is_empty(), "{:?}", r.errors);
    assert_eq!(r.rows_affected, 3);
    let got = rows(&mut admin, &format!("SELECT id, name, d FROM {t} ORDER BY id")).await;
    assert_eq!(got.iter().map(|r| format!("{}{}", r[0], r[1])).collect::<Vec<_>>(), ["1a", "2B's", "7h"]);
    assert_eq!(got[1][2], "2026-01-31");

    // An identity column that is not the key is never updated.
    let job = TargetTable { name: "k".into(), ..Default::default() };
    let columns: Vec<String> = ["code", "seq", "note"].map(String::from).to_vec();
    for (note, seq) in [("old", "5"), ("new", "9")] {
        let data: &[&[&str]] = &[&["x", seq, note]];
        let r = import_table(&mut admin, &db, &job, &columns, records(data), &opts, &cancel, &mut |_| {}).await.unwrap();
        assert!(r.ok(), "{:?}", r.errors);
    }
    assert_eq!(rows(&mut admin, &format!("SELECT seq, note FROM {k}")).await, [["5", "new"]]);
    // Every mode counts its rows, with identity values given as well.
    let job_t = TargetTable { name: "t".into(), ..Default::default() };
    let all: Vec<String> = ["id", "name"].map(String::from).to_vec();
    let data: &[&[&str]] = &[&["20", "x"], &["21", "y"], &["22", "z"]];
    for (mode, expected) in [(ImportMode::Insert, 3), (ImportMode::InsertIgnore, 0), (ImportMode::Upsert, 3)] {
        let opts = ImportOptions { mode, ..Default::default() };
        let r = import_table(&mut admin, &db, &job_t, &all, records(data), &opts, &cancel, &mut |_| {}).await.unwrap();
        assert!(r.ok(), "{mode:?}: {:?}", r.errors);
        assert_eq!(r.rows_affected, expected, "{mode:?}");
    }
    let data: &[&[&str]] = &[&["22", "z"], &["23", "a"], &["24", "b"], &["20", "x"]];
    let ignore = ImportOptions { mode: ImportMode::InsertIgnore, ..Default::default() };
    let r = import_table(&mut admin, &db, &job_t, &all, records(data), &ignore, &cancel, &mut |_| {}).await.unwrap();
    assert_eq!(r.rows_affected, 2, "{:?}", r.errors);

    // Without the key among the columns there is nothing to match on.
    let data: &[&[&str]] = &[&["1"]];
    let only = vec!["note".to_string()];
    assert!(import_table(&mut admin, &db, &job, &only, records(data), &opts, &cancel, &mut |_| {}).await.is_err());

    // Writers of the same keys at once neither fail nor duplicate.
    let columns: Vec<String> = ["code", "note"].map(String::from).to_vec();
    let writer = |n: usize| {
        let (s, db, job, columns) = (&s, &db, &job, &columns);
        async move {
            let mut c = s.dedicated(0).await.unwrap();
            let keys: Vec<String> = (0..60).map(|i| format!("k{i}")).collect();
            let note = n.to_string();
            let data: Vec<[&str; 2]> = keys.iter().map(|k| [k.as_str(), note.as_str()]).collect();
            let data: Vec<&[&str]> = data.iter().map(|r| r.as_slice()).collect();
            let opts = ImportOptions { mode: ImportMode::Upsert, ..Default::default() };
            let r = import_table(&mut c, db, job, columns, records(&data), &opts, &CancelToken::new(), &mut |_| {}).await.unwrap();
            assert!(r.ok() && r.errors.is_empty(), "{:?}", r.errors);
        }
    };
    tokio::join!(writer(1), writer(2), writer(3));
    assert_eq!(rows(&mut admin, &format!("SELECT COUNT(*) FROM {k} WHERE code LIKE 'k%'")).await, [["60"]]);
    run_sql(&mut admin, &format!("ALTER DATABASE [{db}] SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE [{db}]")).await;
}

#[test]
fn replace_only_where_the_engine_has_it() {
    for d in [Dialect::MySql, Dialect::Postgres, Dialect::SqlServer, Dialect::Sqlite, Dialect::Oracle] {
        assert!(ImportMode::Upsert.supported(d));
        assert_eq!(ImportMode::Replace.supported(d), matches!(d, Dialect::MySql | Dialect::Sqlite));
    }
    assert!(ImportMode::Replace.limit_note().is_some() && ImportMode::Upsert.limit_note().is_none());
}

// ----------------------------------------------------------------- variables

async fn has_variables(s: &Session, expected: &[&str]) {
    let mut c = s.conn().await.unwrap();
    let vars = c.variables(true).await.unwrap();
    for name in expected {
        assert!(vars.iter().any(|(k, v)| k == name && !v.is_empty()), "{name} missing in {} variables", vars.len());
    }
}

#[tokio::test]
async fn variables_of_every_engine() {
    let dir = tempfile::tempdir().unwrap();
    has_variables(&sqlite(dir.path(), "v.db").await, &["page_size", "journal_mode", "foreign_keys"]).await;
    for (var, names) in [
        ("SQLVANTA_TEST_MYSQL_URL", ["max_connections", "version"]),
        ("SQLVANTA_TEST_MARIADB_URL", ["max_connections", "version"]),
        ("SQLVANTA_TEST_POSTGRES_URL", ["max_connections", "server_version"]),
        ("SQLVANTA_TEST_MSSQL_URL", ["Edition", "max degree of parallelism"]),
    ] {
        if let Some(s) = connect(var).await {
            has_variables(&s, &names).await;
        }
    }
}

// ----------------------------------------------------------------- timeout

const ENDLESS: &str = "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n) SELECT COUNT(*) FROM n";

#[tokio::test]
async fn sqlite_statement_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let s = sqlite(dir.path(), "t.db").await;
    let mut c = s.dedicated(1).await.unwrap();
    run_sql(&mut c, "CREATE TABLE t (i int)").await;
    let started = Instant::now();
    let out = outcomes(&mut c, ENDLESS).await;
    let error = out[0].error.clone().expect("stopped");
    assert!(error.contains("timed out after 1 s"), "{error}");
    assert!(started.elapsed() < Duration::from_secs(20));
    // Nothing of it affects the next statement.
    run_sql(&mut c, "INSERT INTO t VALUES (1)").await;
    assert_eq!(rows(&mut c, "SELECT COUNT(*) FROM t").await, [["1"]]);
    // A write inside a transaction takes the transaction with it.
    let out = outcomes(&mut c, &format!("BEGIN; INSERT INTO t VALUES (2); INSERT INTO t {}", ENDLESS.replace("COUNT(*)", "i"))).await;
    let error = out[2].error.clone().expect("stopped");
    assert!(error.contains("timed out") && error.contains("rolled back"), "{error}");
    assert_eq!(rows(&mut c, "SELECT COUNT(*) FROM t").await, [["1"]]);
}

/// Statements that change data are stopped too, and the session goes on.
async fn server_timeout(var: &str) {
    let Some(s) = connect(var).await else { return };
    let db = unique(if var.contains("MARIA") { "timeout_maria" } else { "timeout" });
    let mut c = s.dedicated(1).await.unwrap();
    let t = format!("`{db}`.`t`");
    run_sql(&mut c, &format!("CREATE DATABASE `{db}`; CREATE TABLE {t} (i int); INSERT INTO {t} VALUES (1),(2),(3),(4)")).await;
    for sql in [format!("UPDATE {t} SET i = i + SLEEP(2)"), format!("DELETE FROM {t} WHERE SLEEP(2) = 0")] {
        let started = Instant::now();
        let out = outcomes(&mut c, &sql).await;
        let error = out[0].error.clone().unwrap_or_else(|| panic!("{var}: {sql} was not stopped"));
        assert!(error.contains("timed out") || error.contains("max_statement_time"), "{var}: {error}");
        assert!(started.elapsed() < Duration::from_secs(6), "{var}: {:?}", started.elapsed());
    }
    assert_eq!(rows(&mut c, &format!("SELECT SUM(i), COUNT(*) FROM {t}")).await, [["10", "4"]]);
    run_sql(&mut c, &format!("DROP DATABASE `{db}`")).await;
}

#[tokio::test]
async fn mysql_statement_timeout_stops_changes() {
    server_timeout("SQLVANTA_TEST_MYSQL_URL").await;
}

#[tokio::test]
async fn mariadb_statement_timeout_stops_changes() {
    server_timeout("SQLVANTA_TEST_MARIADB_URL").await;
}

// ----------------------------------------------------------------- data diff

/// What the CLI does: compare, batch the inserts, apply.
async fn diff_and_apply(s: &Session, a: &str, b: &str, label: &str) {
    let d = s.dialect();
    let mut c = s.dedicated(0).await.unwrap();
    let id = if d == Dialect::SqlServer { "id int IDENTITY(1,1) PRIMARY KEY" } else { "id int PRIMARY KEY" };
    for db in [a, b] {
        run_sql(&mut c, &format!("CREATE TABLE {} ({id}, name varchar(20))", d.qualified(db, "t"))).await;
    }
    let fill = |db: &str, values: &str| {
        let t = d.qualified(db, "t");
        let insert = format!("INSERT INTO {t} (id, name) VALUES {values}");
        match d {
            Dialect::SqlServer => format!("SET IDENTITY_INSERT {t} ON; {insert}; SET IDENTITY_INSERT {t} OFF"),
            _ => insert,
        }
    };
    run_sql(&mut c, &fill(a, "(1,'one'),(2,'two'),(3,'th;ree'),(4,') VALUES (')")).await;
    run_sql(&mut c, &fill(b, "(1,'uno'),(9,'nine')")).await;
    let opts = DataCompareOptions::default();
    let cancel = CancelToken::new();
    let mut diff = compare_table_any(s, a, s, b, "t", &opts, &cancel).await.unwrap();
    assert_eq!((diff.inserts, diff.updates, diff.deletes), (3, 1, 1), "{label}");
    diff.statements = chunk_inserts(std::mem::take(&mut diff.statements), 2);
    let script = diff.script();
    assert!(script.starts_with(&format!("-- Data synchronisation for {}", d.qualified(b, "t"))), "{script}");
    let mut statements: Vec<_> = diff.statements.clone();
    statements.sort_by_key(|s| s.op);
    let statements: Vec<String> = statements.into_iter().map(|s| s.sql).collect();
    apply_both(s, s, &statements, &[]).await.unwrap_or_else(|e| panic!("{label}: {e}\n{script}"));
    let again = compare_table_any(s, a, s, b, "t", &opts, &cancel).await.unwrap();
    assert!(again.is_identical(), "{label}: {again:?}");
}

#[tokio::test]
async fn data_diff_sqlite() {
    let dir = tempfile::tempdir().unwrap();
    let s = sqlite(dir.path(), "d.db").await;
    let mut c = s.dedicated(0).await.unwrap();
    let other = dir.path().join("other.db").display().to_string();
    run_sql(&mut c, &format!("ATTACH DATABASE '{other}' AS other")).await;
    diff_and_apply(&s, "main", "other", "sqlite").await;
}

#[tokio::test]
async fn data_diff_postgres_and_sql_server() {
    for var in ["SQLVANTA_TEST_POSTGRES_URL", "SQLVANTA_TEST_MSSQL_URL"] {
        let Some(s) = connect(var).await else { continue };
        let (a, b) = (unique("diff_a"), unique("diff_b"));
        let mut c = s.dedicated(0).await.unwrap();
        let d = s.dialect();
        for db in [&a, &b] {
            let what = if d == Dialect::Postgres { "SCHEMA" } else { "DATABASE" };
            run_sql(&mut c, &format!("CREATE {what} {}", d.quote_ident(db))).await;
        }
        diff_and_apply(&s, &a, &b, var).await;
        for db in [&a, &b] {
            let sql = match d {
                Dialect::Postgres => format!("DROP SCHEMA {} CASCADE", d.quote_ident(db)),
                Dialect::SqlServer => {
                    format!("ALTER DATABASE {0} SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE {0}", d.quote_ident(db))
                }
                _ => format!("DROP DATABASE {}", d.quote_ident(db)),
            };
            run_sql(&mut c, &sql).await;
        }
    }
}
