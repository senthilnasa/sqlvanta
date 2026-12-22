//! Data search against real servers. Uses `SQLVANTA_TEST_{MYSQL,MARIADB,POSTGRES,MSSQL}_URL`
//! (skipped when unset) and a temporary SQLite file. Every test creates its
//! own `sv_s_*` database or schema and drops it.

use sqlvanta_core::db::{CancelToken, ExecOptions};
use sqlvanta_core::engine::{Connection, Dialect, Session};
use sqlvanta_core::profile::{ConnectionProfile, EngineKind};
use sqlvanta_core::search::{plan, search_table, Pattern, Scope, TypeGroup, PER_TABLE};

fn unique() -> String {
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos() % 1_000_000_000;
    format!("sv_s_{}_{t}", std::process::id())
}

async fn exec(c: &mut Connection, sql: &str) {
    let out = c.execute_script(sql, &ExecOptions::default(), &CancelToken::new(), |_, _| {}).await;
    if let Some(e) = out.iter().find_map(|o| o.error.clone()) {
        panic!("{sql}\n=> {e}");
    }
}

/// Ids of the matching rows of `people`.
async fn ids(c: &mut Connection, db: &str, input: &str, regex: bool) -> Vec<String> {
    let scope = Scope { databases: vec![db.into()], ..Default::default() };
    let targets = plan(c, &scope).await.expect("plan");
    let t = targets.iter().find(|t| t.table == "people" || t.table.ends_with(".people")).expect("people");
    let p = Pattern::new(input, regex).unwrap();
    let hits = search_table(c, t, &p, PER_TABLE, &CancelToken::new()).await.unwrap_or_else(|e| panic!("{input}: {e}"));
    // The condition must also work on its own (the result grid uses it).
    if let Some(w) = &hits.where_sql {
        let d = c.dialect();
        exec(c, &format!("SELECT * FROM {} WHERE {w}", d.qualified(&t.database, &t.table))).await;
    }
    let mut v: Vec<String> = hits.rows.iter().map(|r| r.values[0].display()).collect();
    v.sort();
    v
}

async fn run_cases(c: &mut Connection, db: &str, table: &str) {
    let d = c.dialect();
    let (bin, bin_lit) = match d {
        Dialect::MySql => ("VARBINARY(20)", ["X'414243'", "X'00FF'"]),
        Dialect::Postgres => ("BYTEA", ["'\\x414243'", "'\\x00ff'"]),
        Dialect::SqlServer => ("VARBINARY(20)", ["0x414243", "0x00FF"]),
        Dialect::Sqlite => ("BLOB", ["X'414243'", "X'00FF'"]),
        // The Oracle cases are in tests/oracle.rs.
        Dialect::Oracle => ("RAW(20)", ["HEXTORAW('414243')", "HEXTORAW('00FF')"]),
    };
    let text = if d == Dialect::SqlServer { "NVARCHAR(100)" } else { "VARCHAR(100)" };
    exec(c, &format!("CREATE TABLE {table} (id INT NOT NULL PRIMARY KEY, name {text}, note {text}, age INT, data {bin})")).await;
    let odd = d.quote_literal("O'Brien \\ \"x\"");
    for (id, name, note, age, data) in [
        (1, "'Snow Leopard'", "'big cat'", "7", bin_lit[0]),
        (2, "'leopard in snow'", "NULL", "12", bin_lit[1]),
        (3, "'mysql'", "'100% sure'", "3", "NULL"),
        (4, "'mysql server'", "'under_score'", "4", "NULL"),
        (5, odd.as_str(), "'[a]!'", "5", "NULL"),
    ] {
        exec(c, &format!("INSERT INTO {table} VALUES ({id}, {name}, {note}, {age}, {data})")).await;
    }
    let cases: &[(&str, &[&str])] = &[
        ("snow leopard", &["1", "2"]),
        ("\"snow leopard\"", &["1"]),
        ("snow AND leopard", &["1", "2"]),
        ("cat OR sure", &["1", "3"]),
        ("cat | server", &["1", "4"]),
        ("+mysql", &["3"]),
        ("mysql", &["3", "4"]),
        ("%", &["3"]),
        ("_", &["4"]),
        ("[a]!", &["5"]),
        ("O'Brien", &["5"]),
        ("\\", &["5"]),
        ("12", &["2"]),
        ("x'414243'", &["1"]),
        ("x'00ff'", &["2"]),
        ("'; DROP TABLE people; --", &[]),
    ];
    for (input, want) in cases {
        assert_eq!(ids(c, db, input, false).await, *want, "{d:?}: {input}");
    }
    assert!(ids(c, db, "NULL", false).await.contains(&"2".to_string()), "{d:?}");
    // A row is found when any searched column is not NULL.
    assert_eq!(ids(c, db, "-NULL", false).await.len(), 5, "{d:?}");
    assert_eq!(ids(c, db, "^mysql$|^big", true).await, ["1", "3"], "{d:?} regex");

    // Filters: data types and columns.
    let scope = Scope { databases: vec![db.into()], skip_types: vec![TypeGroup::Number], ..Default::default() };
    let t = plan(c, &scope).await.unwrap().remove(0);
    let p = Pattern::new("12", false).unwrap();
    assert!(search_table(c, &t, &p, PER_TABLE, &CancelToken::new()).await.unwrap().rows.is_empty(), "{d:?}");
    let scope = Scope { databases: vec![db.into()], columns: vec!["note".into()], ..Default::default() };
    let t = plan(c, &scope).await.unwrap().remove(0);
    let p = Pattern::new("leopard", false).unwrap();
    assert!(search_table(c, &t, &p, PER_TABLE, &CancelToken::new()).await.unwrap().rows.is_empty(), "{d:?}");
    // The row limit is reported.
    let t = plan(c, &Scope { databases: vec![db.into()], ..Default::default() }).await.unwrap().remove(0);
    let h = search_table(c, &t, &Pattern::new("-NULL", false).unwrap(), 2, &CancelToken::new()).await.unwrap();
    assert!(h.truncated && h.rows.len() == 2, "{d:?}");
}

async fn server(var: &str) -> Option<(Session, Connection)> {
    let url = std::env::var(var).ok().filter(|s| !s.is_empty())?;
    let (p, pw) = ConnectionProfile::from_url("search-test", &url).expect("url");
    let s = Session::connect(p, pw.as_deref()).await.expect("connect");
    let c = s.dedicated(0).await.expect("connection");
    Some((s, c))
}

/// Run the cases in a fresh database/schema, dropping it even on failure.
async fn on_server(var: &str) {
    let Some((session, mut c)) = server(var).await else { return };
    let db = unique();
    let (create, table, drop) = match session.dialect() {
        Dialect::MySql => (format!("CREATE DATABASE {db}"), format!("{db}.people"), format!("DROP DATABASE {db}")),
        Dialect::Postgres => (format!("CREATE SCHEMA {db}"), format!("{db}.people"), format!("DROP SCHEMA {db} CASCADE")),
        _ => (
            format!("CREATE DATABASE {db}"),
            format!("{db}.dbo.people"),
            format!("USE master; ALTER DATABASE {db} SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE {db}"),
        ),
    };
    exec(&mut c, &create).await;
    let (s2, d2, t2) = (session, db.clone(), table);
    let r = tokio::spawn(async move {
        let mut c = s2.dedicated(0).await.expect("connection");
        run_cases(&mut c, &d2, &t2).await;
    })
    .await;
    exec(&mut c, &drop).await;
    r.expect("search cases");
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
    let file = dir.path().join("s.db");
    std::fs::File::create(&file).unwrap();
    let p = ConnectionProfile { engine: EngineKind::Sqlite, host: file.to_string_lossy().into_owned(), ..Default::default() };
    let session = Session::connect(p, None).await.expect("open");
    let mut c = session.conn().await.unwrap();
    run_cases(&mut c, "main", "people").await;
}
