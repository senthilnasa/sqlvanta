//! Values and rows must arrive as they are: backslashes under unusual server
//! settings, and grid edits in tables without a key. SQLite always runs; the
//! servers run when `SQLVANTA_TEST_*_URL` is set. Each test creates and drops
//! its own throwaway database (or schema / file).

use sqlvanta_core::compare::sync::{run, JobEnd, SyncJob};
use sqlvanta_core::copy::{copy_database, CopyOptions};
use sqlvanta_core::db::data::{BrowseRequest, RowChange};
use sqlvanta_core::db::{CancelToken, Cell, ExecOptions};
use sqlvanta_core::engine::{Connection, Dialect, Session};
use sqlvanta_core::io::export::{export_result, ExportFormat, ExportOptions};
use sqlvanta_core::io::import::{import_table, ImportOptions, RowSource, TargetTable};
use sqlvanta_core::io::reader::Record;
use sqlvanta_core::profile::{ConnectionProfile, EngineKind};

fn profile(var: &str) -> Option<(ConnectionProfile, Option<String>)> {
    let url = std::env::var(var).ok().filter(|s| !s.trim().is_empty())?;
    let (p, pw) = ConnectionProfile::from_url("test", &url).expect("valid test url");
    Some((p, pw.map(|p| p.to_string())))
}

async fn connect(p: &(ConnectionProfile, Option<String>)) -> Session {
    Session::connect(p.0.clone(), p.1.as_deref()).await.expect("connect")
}

async fn run_sql(c: &mut Connection, sql: &str) {
    for o in c.execute_script(sql, &ExecOptions::default(), &CancelToken::new(), |_, _| {}).await {
        assert!(o.ok(), "{}: {:?}", o.sql, o.error);
    }
}

async fn rows(c: &mut Connection, sql: &str) -> Vec<Vec<String>> {
    let out = c.execute_script(sql, &ExecOptions::default(), &CancelToken::new(), |_, _| {}).await;
    assert!(out[0].ok(), "{sql}: {:?}", out[0].error);
    out[0].result_sets[0].rows.iter().map(|r| r.iter().map(Cell::display).collect()).collect()
}

/// All rows of a table as the grid reads them.
async fn grid(c: &mut Connection, db: &str, table: &str) -> Vec<Vec<(String, Cell)>> {
    let page = c.browse(&BrowseRequest { db: db.into(), table: table.into(), ..Default::default() }).await.expect("browse");
    let names: Vec<String> = page.result.columns.iter().map(|c| c.name.clone()).collect();
    page.result.rows.into_iter().map(|r| names.iter().cloned().zip(r).collect()).collect()
}

fn sorted(rows: &[Vec<(String, Cell)>]) -> Vec<String> {
    let mut v: Vec<String> = rows.iter().map(|r| format!("{r:?}")).collect();
    v.sort();
    v
}

/// Delete (and update) every row of a table without a key, one at a time: only
/// that row may change.
async fn grid_scenario(c: &mut Connection, db: &str, table: &str, label: &str) {
    let mut left = grid(c, db, table).await;
    assert!(left.len() >= 7, "{label}: {left:?}");

    let row = left[left.len() - 2].clone();
    let change = RowChange::Update { key: row, set: vec![("v".into(), Cell::Text("changed".into()))] };
    let report = c.apply_changes(db, table, &[change], true).await.unwrap_or_else(|e| panic!("{label}: update: {e}"));
    assert_eq!(report.updated, 1, "{label}");
    let now = grid(c, db, table).await;
    let mut want = left.clone();
    let at = want.len() - 2;
    want[at].iter_mut().find(|(n, _)| n == "v").unwrap().1 = Cell::Text("changed".into());
    assert_eq!(sorted(&now), sorted(&want), "{label}: after update");
    left = now;

    // Newest first: a loose match would hit an earlier look-alike.
    while let Some(row) = left.pop() {
        let report = c
            .apply_changes(db, table, &[RowChange::Delete { key: row.clone() }], true)
            .await
            .unwrap_or_else(|e| panic!("{label}: delete {row:?}: {e}"));
        assert_eq!(report.deleted, 1, "{label}");
        assert_eq!(sorted(&grid(c, db, table).await), sorted(&left), "{label}: after deleting {row:?}");
    }
}

const WORDS: [&str; 6] = ["ABC", "Abc", "ábc", "abc ", "abc", "abc"];

/// Look-alike texts (one of them twice), a float and a NULL.
async fn fill_nokey(c: &mut Connection, table: &str, n: &str) {
    for w in WORDS {
        run_sql(c, &format!("INSERT INTO {table} (v, f, x) VALUES ({n}'{w}', 3.14, NULL)")).await;
    }
    run_sql(c, &format!("INSERT INTO {table} (v, f, x) VALUES (NULL, NULL, 5)")).await;
}

#[tokio::test]
async fn sqlite_grid_without_a_key() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("t.db");
    std::fs::File::create(&file).unwrap();
    let p = ConnectionProfile {
        name: "lite".into(),
        engine: EngineKind::Sqlite,
        host: file.display().to_string(),
        database: file.display().to_string(),
        ..Default::default()
    };
    let s = connect(&(p, None)).await;
    let mut c = s.dedicated(0).await.unwrap();
    run_sql(&mut c, "CREATE TABLE t (v TEXT COLLATE NOCASE, f REAL, x INTEGER)").await;
    fill_nokey(&mut c, "t", "").await;
    grid_scenario(&mut c, "main", "t", "sqlite").await;

    // RTRIM collation, and a column that hides the row id.
    run_sql(&mut c, "CREATE TABLE r (v TEXT COLLATE RTRIM, rowid INTEGER)").await;
    run_sql(&mut c, "INSERT INTO r VALUES ('a ', 1); INSERT INTO r VALUES ('a', 1)").await;
    let key = vec![("v".to_string(), Cell::Text("a".into())), ("rowid".to_string(), Cell::Int(1))];
    c.apply_changes("main", "r", &[RowChange::Delete { key }], true).await.unwrap();
    assert_eq!(rows(&mut c, "SELECT v FROM r").await, [["a "]]);

    // `1` and `1.0` compare equal but are different values: refused.
    run_sql(&mut c, "CREATE TABLE u (v); INSERT INTO u VALUES (1.0); INSERT INTO u VALUES (1)").await;
    let delete = RowChange::Delete { key: vec![("v".into(), Cell::Int(1))] };
    let e = c.apply_changes("main", "u", &[delete], true).await.unwrap_err().to_string();
    assert!(e.contains("Cannot tell which row"), "{e}");
    assert_eq!(rows(&mut c, "SELECT COUNT(*) FROM u").await, [["2"]]);
}

/// Text that breaks out of a literal or gets doubled when backslashes are
/// read differently than they were written.
const BACKSLASHES: [&str; 3] = [r"C:\temp\new", r"\'); DROP TABLE victim; --", r"a\\b\"];

async fn values(c: &mut Connection, table: &str) -> Vec<String> {
    rows(c, &format!("SELECT v FROM {table} ORDER BY id")).await.into_iter().map(|mut r| r.remove(0)).collect()
}

/// The table's rows written as a `.sql` export.
async fn exported(c: &mut Connection, from: &str, into: &str, dialect: Dialect) -> String {
    let out = c.execute_script(&format!("SELECT id, v FROM {from} ORDER BY id"), &Default::default(), &CancelToken::new(), |_, _| {}).await;
    let options = ExportOptions { format: ExportFormat::Sql, dialect, sql_table: into.into(), ..Default::default() };
    let mut buf = Vec::new();
    export_result(&out[0].result_sets[0], &options, &mut buf).unwrap();
    String::from_utf8(buf).unwrap()
}

fn records() -> RowSource {
    let records: Vec<Record> = BACKSLASHES
        .iter()
        .enumerate()
        .map(|(i, v)| Record { line: i as u64 + 1, values: vec![Cell::Int(i as i64 + 1), Cell::Text((*v).into())] })
        .collect();
    RowSource::Iter(Box::new(records.into_iter().map(Ok)))
}

async fn mysql_scenario(var: &str, a: &str) {
    let Some(mut p) = profile(var) else { return };
    let plain = connect(&p).await;
    p.0.sql_mode = Some("STRICT_TRANS_TABLES,NO_BACKSLASH_ESCAPES".into());
    let s = connect(&p).await;
    let (b, copy) = (format!("{a}_b"), format!("{a}_c"));
    let mut tab = s.dedicated(0).await.unwrap();
    for db in [a, &b, &copy] {
        run_sql(&mut tab, &format!("DROP DATABASE IF EXISTS {db}")).await;
    }
    for db in [a, &b] {
        run_sql(&mut tab, &format!("CREATE DATABASE {db} CHARACTER SET utf8mb4")).await;
        run_sql(&mut tab, &format!("CREATE TABLE {db}.t (id int PRIMARY KEY, v varchar(100))")).await;
    }
    // The user's tab reads them as they are; the pool, again after reuse, does not.
    assert!(rows(&mut tab, "SELECT @@sql_mode").await[0][0].contains("NO_BACKSLASH_ESCAPES"));
    for _ in 0..2 {
        let mode = rows(&mut s.conn().await.unwrap(), "SELECT @@sql_mode").await;
        assert!(mode[0][0].contains("STRICT_TRANS_TABLES") && !mode[0][0].contains("NO_BACKSLASH"), "{mode:?}");
    }
    for (i, v) in BACKSLASHES.iter().enumerate() {
        // Hex, so that the test does not depend on how backslashes are read.
        let hex: String = v.bytes().map(|b| format!("{b:02X}")).collect();
        run_sql(&mut tab, &format!("INSERT INTO {a}.t VALUES ({}, X'{hex}')", i + 1)).await;
    }
    assert_eq!(values(&mut tab, &format!("{a}.t")).await, BACKSLASHES);

    let job = SyncJob {
        source: JobEnd { connection: "x".into(), database: a.into() },
        target: JobEnd { connection: "x".into(), database: b.clone() },
        all_tables: true,
        execute: true,
        ..Default::default()
    };
    run(&s, &s, &job, &CancelToken::new(), |_| {}).await.expect("sync");
    assert_eq!(values(&mut tab, &format!("{b}.t")).await, BACKSLASHES, "{var}: sync");

    let mut c = s.dedicated(0).await.unwrap();
    run_sql(&mut c, &format!("DELETE FROM {b}.t")).await;
    let table = TargetTable { name: "t".into(), ..Default::default() };
    let columns = ["id".to_string(), "v".to_string()];
    let r = import_table(&mut c, &b, &table, &columns, records(), &ImportOptions::default(), &CancelToken::new(), &mut |_| {})
        .await
        .expect("import");
    assert!(r.ok(), "{:?}", r.errors);
    assert_eq!(values(&mut tab, &format!("{b}.t")).await, BACKSLASHES, "{var}: import");

    copy_database(s.as_mysql().unwrap(), a, s.as_mysql().unwrap(), &copy, &CopyOptions::default(), &mut |_| {}, &CancelToken::new())
        .await
        .expect("copy");
    assert_eq!(values(&mut tab, &format!("{copy}.t")).await, BACKSLASHES, "{var}: copy");

    // An exported file sets the mode it needs.
    let file = exported(&mut tab, &format!("{a}.t"), "t", Dialect::MySql).await;
    let mut other = s.dedicated(0).await.unwrap();
    run_sql(&mut other, &format!("DELETE FROM {b}.t; USE {b}; {file}")).await;
    assert_eq!(values(&mut tab, &format!("{b}.t")).await, BACKSLASHES, "{var}: exported file");

    // Grid: a table without a key and a case-insensitive collation.
    let mut c = plain.conn().await.unwrap();
    run_sql(&mut c, &format!("CREATE TABLE {a}.nokey (v varchar(20), f float, x int)")).await;
    fill_nokey(&mut c, &format!("{a}.nokey"), "").await;
    grid_scenario(&mut c, a, "nokey", var).await;
    // Two floats that look the same in the grid: refused, nothing changes.
    run_sql(&mut c, &format!("INSERT INTO {a}.nokey VALUES ('f', 1.0000001, 1), ('f', 1.0000002, 1)")).await;
    let row = grid(&mut c, a, "nokey").await.remove(0);
    let e = c.apply_changes(a, "nokey", &[RowChange::Delete { key: row }], true).await.unwrap_err().to_string();
    assert!(e.contains("Cannot tell which row") || e.contains("matched 0 rows"), "{e}");
    assert_eq!(rows(&mut c, &format!("SELECT COUNT(*) FROM {a}.nokey")).await, [["2"]]);

    for db in [a, &b, &copy] {
        run_sql(&mut tab, &format!("DROP DATABASE IF EXISTS {db}")).await;
    }
}

#[tokio::test]
async fn mysql_values_and_rows() {
    mysql_scenario("SQLVANTA_TEST_MYSQL_URL", "sqlvanta_safety_my").await;
}

#[tokio::test]
async fn mariadb_values_and_rows() {
    mysql_scenario("SQLVANTA_TEST_MARIADB_URL", "sqlvanta_safety_maria").await;
}

#[tokio::test]
async fn postgres_values_and_rows() {
    let Some(mut p) = profile("SQLVANTA_TEST_POSTGRES_URL") else { return };
    let admin = connect(&p).await;
    let mut a = admin.dedicated(0).await.unwrap();
    let db = "sqlvanta_safety_pg";
    run_sql(&mut a, &format!("DROP DATABASE IF EXISTS {db} WITH (FORCE)")).await;
    run_sql(&mut a, &format!("CREATE DATABASE {db}")).await;
    run_sql(&mut a, &format!("ALTER DATABASE {db} SET standard_conforming_strings = off")).await;
    p.0.database = db.into();
    let s = connect(&p).await;
    for mut c in [s.conn().await.unwrap(), s.dedicated(0).await.unwrap()] {
        assert_eq!(rows(&mut c, "SHOW standard_conforming_strings").await, [["on"]]);
    }
    let mut c = s.dedicated(0).await.unwrap();
    run_sql(
        &mut c,
        "CREATE TABLE victim (id int); CREATE TABLE t (id int PRIMARY KEY, v text); CREATE TABLE u (id int PRIMARY KEY, v text)",
    )
    .await;
    let table = TargetTable { name: "t".into(), ..Default::default() };
    let columns = ["id".to_string(), "v".to_string()];
    let r = import_table(&mut c, "public", &table, &columns, records(), &ImportOptions::default(), &CancelToken::new(), &mut |_| {})
        .await
        .expect("import");
    assert!(r.ok(), "{:?}", r.errors);
    assert_eq!(values(&mut c, "t").await, BACKSLASHES);
    // The exported file, run in a tab where the user turned the setting off.
    let file = exported(&mut c, "t", "u", Dialect::Postgres).await;
    run_sql(&mut c, "SET standard_conforming_strings = off").await;
    run_sql(&mut c, &file).await;
    assert_eq!(values(&mut c, "u").await, BACKSLASHES);
    assert_eq!(rows(&mut c, "SELECT count(*) FROM victim").await, [["0"]]);
    let bytes = Dialect::Postgres.literal(&Cell::Bytes(vec![0, 0x5c, 0xff]), false);
    assert_eq!(rows(&mut c, &format!("SELECT encode({bytes}::bytea, 'hex')")).await, [["005cff"]]);

    // Grid: a table without a key and a case-insensitive collation.
    let mut c = s.conn().await.unwrap();
    run_sql(&mut c, "CREATE COLLATION ci (provider = icu, locale = 'und-u-ks-level1', deterministic = false)").await;
    run_sql(&mut c, "CREATE TABLE nokey (v varchar(20) COLLATE ci, f real, x int)").await;
    fill_nokey(&mut c, "nokey", "").await;
    grid_scenario(&mut c, "public", "nokey", "postgres").await;

    drop((s, c));
    run_sql(&mut a, &format!("DROP DATABASE IF EXISTS {db} WITH (FORCE)")).await;
}

#[tokio::test]
async fn sql_server_rows() {
    let Some(p) = profile("SQLVANTA_TEST_MSSQL_URL") else { return };
    let s = connect(&p).await;
    let mut c = s.dedicated(0).await.unwrap();
    let db = "sqlvanta_safety_ms";
    run_sql(&mut c, &format!("DROP DATABASE IF EXISTS {db}")).await;
    run_sql(&mut c, &format!("CREATE DATABASE {db}")).await;
    let table = format!("{db}.dbo.nokey");
    run_sql(&mut c, &format!("CREATE TABLE {table} (v nvarchar(20), f real, x int)")).await;
    fill_nokey(&mut c, &table, "N").await;
    grid_scenario(&mut c, db, "nokey", "sql server nvarchar").await;
    run_sql(&mut c, &format!("DROP TABLE {table}; CREATE TABLE {table} (v varchar(20), f float, x int)")).await;
    fill_nokey(&mut c, &table, "N").await;
    grid_scenario(&mut c, db, "nokey", "sql server varchar").await;
    run_sql(&mut c, &format!("DROP DATABASE {db}")).await;
}

/// Letters that no single code page holds.
const WIDE: [&str; 3] = ["\u{ba4}\u{bae}\u{bbf}\u{bb4}\u{bcd}", "\u{4e2d}\u{6587}", "emoji \u{1f600}"];

#[tokio::test]
async fn sql_server_text_keeps_its_letters() {
    let Some(p) = profile("SQLVANTA_TEST_MSSQL_URL") else { return };
    let s = connect(&p).await;
    let mut c = s.dedicated(0).await.unwrap();
    let db = "sqlvanta_safety_text";
    run_sql(&mut c, &format!("DROP DATABASE IF EXISTS {db}")).await;
    run_sql(&mut c, &format!("CREATE DATABASE {db}")).await;
    run_sql(&mut c, &format!("USE {db}; CREATE TABLE t (id int PRIMARY KEY, v nvarchar(50)); CREATE TABLE u (id int, v nvarchar(50))"))
        .await;
    let table = TargetTable { name: "t".into(), ..Default::default() };
    let columns = ["id".to_string(), "v".to_string()];
    let records: Vec<Record> = WIDE
        .iter()
        .enumerate()
        .map(|(i, v)| Record { line: i as u64 + 1, values: vec![Cell::Int(i as i64 + 1), Cell::Text((*v).into())] })
        .collect();
    let source = RowSource::Iter(Box::new(records.into_iter().map(Ok)));
    let r = import_table(&mut c, db, &table, &columns, source, &ImportOptions::default(), &CancelToken::new(), &mut |_| {})
        .await
        .expect("import");
    assert!(r.ok(), "{:?}", r.errors);
    assert_eq!(values(&mut c, "t").await, WIDE, "import");
    let file = exported(&mut c, "t", "u", Dialect::SqlServer).await;
    run_sql(&mut c, &file).await;
    assert_eq!(values(&mut c, "u").await, WIDE, "SQL export");
    // The data generator and the rename dialog write their literals with these.
    for (i, v) in WIDE.iter().enumerate() {
        let lit = Dialect::SqlServer.literal(&Cell::Text((*v).into()), false);
        assert_eq!(rows(&mut c, &format!("SELECT COUNT(*) FROM t WHERE v = {lit} AND id = {}", i + 1)).await, [["1"]]);
    }
    let name = format!("{}{}", WIDE[0], WIDE[1]);
    let d = Dialect::SqlServer;
    run_sql(&mut c, &format!("EXEC sys.sp_rename {}, {}", d.text_literal("u"), d.text_literal(&name))).await;
    assert_eq!(rows(&mut c, "SELECT name FROM sys.tables WHERE name <> 't'").await, [[name]]);
    run_sql(&mut c, &format!("USE master; ALTER DATABASE {db} SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE {db}")).await;
}
