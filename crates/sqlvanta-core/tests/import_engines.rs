//! Import into new and existing tables on every engine, and copy between
//! connections. SQLite always runs; the servers run when
//! `SQLVANTA_TEST_*_URL` is set. Every test uses its own throwaway database.

use std::sync::Arc;

use sqlvanta_core::db::{CancelToken, Cell, ExecOptions};
use sqlvanta_core::engine::{Connection, Dialect, Session};
use sqlvanta_core::io::import::{
    describe_table, import_table, query_source, run_source_action, select_sql, Detector, Existing, ImportMode, ImportOptions, NewTable,
    RowSource, SourceAction, TargetTable,
};
use sqlvanta_core::io::reader::{self, FileOptions, ImportFormat};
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

async fn rows(c: &mut Connection, sql: &str) -> Vec<Vec<String>> {
    let out = c.execute_script(sql, &ExecOptions::default(), &CancelToken::new(), |_, _| {}).await;
    assert!(out[0].ok(), "{sql}: {:?}", out[0].error);
    out[0].result_sets[0].rows.iter().map(|r| r.iter().map(Cell::display).collect()).collect()
}

const CSV: &str = "id,code,price,day,note\n1,007,1.50,2024-02-29,\"a,'b'\"\n2,010,20.25,2023-12-31,Ünï 日本\n3,100,0,2024-01-01,NULL\n";

/// Create a table from a CSV file and fill it.
async fn new_table_from_file(s: &Session, db: &str, label: &str) {
    let mut c = s.dedicated(0).await.unwrap();
    let d = c.dialect();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("in.csv");
    std::fs::write(&path, CSV).unwrap();
    let file = FileOptions { format: ImportFormat::Csv, ..Default::default() };
    let records = reader::open(&path, &file).unwrap();
    let columns = records.columns.clone();
    let mut detectors = vec![Detector::default(); columns.len()];
    for r in reader::open(&path, &file).unwrap().rows {
        for (det, v) in detectors.iter_mut().zip(&r.unwrap().values) {
            det.add(v);
        }
    }
    let mut table = NewTable::detect(&columns, &detectors, d);
    table.columns[0].primary = true;
    let create = table.create_sql(&c, db, "t").unwrap();
    let job = TargetTable { name: "t".into(), create: create.clone(), ..Default::default() };
    let cancel = CancelToken::new();
    let opts = ImportOptions { transaction: true, ..Default::default() };
    let rep = import_table(&mut c, db, &job, &columns, records.into(), &opts, &cancel, &mut |_| {}).await.unwrap();
    assert!(rep.ok() && rep.created, "{label}: {rep:?} {create:?}");
    assert_eq!(rep.rows_affected, 3, "{label}");
    let t = d.qualified(db, "t");
    let got = rows(&mut c, &format!("SELECT code, note FROM {t} ORDER BY id")).await;
    assert_eq!(got, [["007", "a,'b'"], ["010", "Ünï 日本"], ["100", "NULL"]], "{label}");

    // Only new rows.
    let more = "id,code,price,day,note\n2,xxx,0,2024-01-01,old\n4,044,4,2024-04-04,new\n";
    std::fs::write(&path, more).unwrap();
    let records = reader::open(&path, &file).unwrap();
    let ignore = ImportOptions { mode: ImportMode::InsertIgnore, ..Default::default() };
    let rep = import_table(&mut c, db, &job, &columns, records.into(), &ignore, &cancel, &mut |_| {}).await.unwrap();
    assert!(rep.ok(), "{label}: {rep:?}");
    assert_eq!(rows(&mut c, &format!("SELECT code FROM {t} WHERE id IN (2, 4) ORDER BY id")).await, [["010"], ["044"]], "{label}");

    // A bad row is reported with its line; the good ones arrive.
    std::fs::write(&path, "id,code,price,day,note\n5,a,1,2024-01-01,x\n5,b,1,2024-01-01,dup\n6,c,1,2024-01-01,y\n").unwrap();
    let records = reader::open(&path, &file).unwrap();
    let go_on = ImportOptions { stop_on_error: false, ..Default::default() };
    let rep = import_table(&mut c, db, &job, &columns, records.into(), &go_on, &cancel, &mut |_| {}).await.unwrap();
    assert_eq!((rep.rows_failed, rep.errors[0].line), (1, 3), "{label}: {rep:?}");
    assert_eq!(rows(&mut c, &format!("SELECT COUNT(*) FROM {t}")).await, [["6"]], "{label}");
    // The same in a transaction keeps nothing, also on PostgreSQL.
    let records = reader::open(&path, &file).unwrap();
    let rep = import_table(&mut c, db, &job, &columns, records.into(), &opts, &cancel, &mut |_| {}).await.unwrap();
    assert!(rep.rolled_back && rep.rows_failed > 0, "{label}: {rep:?}");

    // Truncate and reload; drop and recreate.
    for existing in [Existing::Truncate, Existing::Drop] {
        std::fs::write(&path, CSV).unwrap();
        let records = reader::open(&path, &file).unwrap();
        let job = TargetTable { existing, ..job.clone() };
        let rep = import_table(&mut c, db, &job, &columns, records.into(), &opts, &cancel, &mut |_| {}).await.unwrap();
        assert!(rep.ok(), "{label} {existing:?}: {rep:?}");
        assert_eq!(rows(&mut c, &format!("SELECT COUNT(*) FROM {t}")).await, [["3"]], "{label}");
    }
}

/// Copy a table of one connection into a new table of another, with its
/// indexes, a WHERE condition and an action on the source rows.
async fn copy_between(source: &Arc<Session>, sdb: &str, target: &Session, tdb: &str, label: &str) {
    let mut s = source.dedicated(0).await.unwrap();
    let mut t = target.dedicated(0).await.unwrap();
    let d = s.dialect();
    let name = d.qualified(sdb, "src");
    let text = if d == Dialect::Sqlite { "TEXT" } else { "varchar(40)" };
    // A moment with an offset, where the engine has a type for it.
    let (moment, value) = match d {
        Dialect::Postgres => ("timestamptz", "2026-01-02 03:04:05.5+02"),
        Dialect::SqlServer => ("datetimeoffset", "2026-01-02 03:04:05.5 +02:00"),
        _ => ("datetime", "2026-01-02 01:04:05"),
    };
    let columns = format!("id int NOT NULL PRIMARY KEY, name {text} NOT NULL, qty int NULL, happened {moment} NULL");
    run_sql(&mut s, &format!("CREATE TABLE {name} ({columns})")).await;
    let values = format!("(1,'a',1,'{value}'),(2,'it''s',NULL,NULL),(3,'c',3,NULL),(4,'d',4,NULL)");
    run_sql(&mut s, &format!("INSERT INTO {name} (id, name, qty, happened) VALUES {values}")).await;
    let index = format!(
        "CREATE INDEX ix_src_name ON {} (name)",
        match d {
            Dialect::Sqlite => d.quote_ident("src"),
            _ => name.clone(),
        }
    );
    run_sql(&mut s, &index).await;

    let table = describe_table(&mut s, sdb, "src", t.dialect()).await.unwrap();
    assert!(table.columns[0].primary, "{label}");
    assert_eq!(table.indexes.len(), 1, "{label}: {:?}", table.indexes);
    let create = table.create_sql(&t, tdb, "copy").unwrap();
    let job = TargetTable { name: "copy".into(), create, keep: vec![0], ..Default::default() };
    let sql = select_sql(d, sdb, "src", &[], "id < 4");
    let (columns, rows_in): (Vec<String>, RowSource) = query_source(source.clone(), String::new(), sql).await.unwrap();
    let rep = import_table(&mut t, tdb, &job, &columns, rows_in, &Default::default(), &CancelToken::new(), &mut |_| {}).await.unwrap();
    assert!(rep.ok(), "{label}: {rep:?}");
    assert_eq!((rep.rows_affected, rep.keys.len()), (3, 3), "{label}");
    let copy = t.dialect().qualified(tdb, "copy");
    assert_eq!(rows(&mut t, &format!("SELECT name FROM {copy} WHERE id = 2")).await, [["it's"]], "{label}");
    let happened = rows(&mut t, &format!("SELECT happened FROM {copy} WHERE id = 1")).await[0][0].clone();
    if matches!(d, Dialect::Postgres | Dialect::SqlServer) && !matches!(t.dialect(), Dialect::Sqlite) && t.dialect() != d {
        assert!(happened.starts_with("2026-01-02 01:04:05.5"), "{label}: {happened}");
    }

    // Delete exactly the imported rows from the source.
    let n = run_source_action(source, sdb, "src", &SourceAction::Delete, &["id".into()], &rep.keys).await.unwrap();
    assert_eq!(n, 3, "{label}");
    assert_eq!(rows(&mut s, &format!("SELECT id FROM {name}")).await, [["4"]], "{label}");
}

async fn on_server(var: &str) {
    let Some(s) = connect(var).await else {
        println!("{var} not set: skipping");
        return;
    };
    let s = Arc::new(s);
    let engine = var.trim_start_matches("SQLVANTA_TEST_").trim_end_matches("_URL").to_lowercase();
    let mut c = s.dedicated(0).await.unwrap();
    let d = c.dialect();
    let names = [format!("sv_imp_{engine}_{}_a", std::process::id()), format!("sv_imp_{engine}_{}_b", std::process::id())];
    let (create, drop) = create_drop(d);
    for n in &names {
        run_sql(&mut c, &drop.replace("{}", n)).await;
        run_sql(&mut c, &create.replace("{}", n)).await;
    }
    let result = {
        use futures_util::FutureExt;
        std::panic::AssertUnwindSafe(async {
            new_table_from_file(&s, &names[0], var).await;
            copy_between(&s, &names[0], &s, &names[1], var).await;
        })
        .catch_unwind()
        .await
    };
    for n in &names {
        run_sql(&mut c, &drop.replace("{}", n)).await;
    }
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
}

fn create_drop(d: Dialect) -> (&'static str, &'static str) {
    match d {
        Dialect::Postgres => ("CREATE SCHEMA {}", "DROP SCHEMA IF EXISTS {} CASCADE"),
        _ => ("CREATE DATABASE {}", "DROP DATABASE IF EXISTS {}"),
    }
}

/// Every server into every other one.
#[tokio::test]
async fn between_different_servers() {
    use futures_util::FutureExt;
    let mut servers = Vec::new();
    for (label, var) in [
        ("mysql", "SQLVANTA_TEST_MYSQL_URL"),
        ("mariadb", "SQLVANTA_TEST_MARIADB_URL"),
        ("postgres", "SQLVANTA_TEST_POSTGRES_URL"),
        ("mssql", "SQLVANTA_TEST_MSSQL_URL"),
    ] {
        if let Some(s) = connect(var).await {
            servers.push((label, Arc::new(s)));
        }
    }
    for (from, source) in &servers {
        for (to, target) in servers.iter().filter(|(to, _)| to != from) {
            let mut s = source.dedicated(0).await.unwrap();
            let mut t = target.dedicated(0).await.unwrap();
            let (sdb, tdb) = (format!("sv_x_{from}_{to}_{}_s", std::process::id()), format!("sv_x_{from}_{to}_{}_t", std::process::id()));
            let ((sc, sd), (tc, td)) = (create_drop(s.dialect()), create_drop(t.dialect()));
            run_sql(&mut s, &sc.replace("{}", &sdb)).await;
            run_sql(&mut t, &tc.replace("{}", &tdb)).await;
            let label = format!("{from} to {to}");
            let result = std::panic::AssertUnwindSafe(copy_between(source, &sdb, target, &tdb, &label)).catch_unwind().await;
            run_sql(&mut s, &sd.replace("{}", &sdb)).await;
            run_sql(&mut t, &td.replace("{}", &tdb)).await;
            if let Err(e) = result {
                std::panic::resume_unwind(e);
            }
        }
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
    let open = |n: &str| ConnectionProfile {
        engine: EngineKind::Sqlite,
        host: dir.path().join(n).to_string_lossy().into_owned(),
        ..Default::default()
    };
    let a = Arc::new(Session::connect(open("a.db"), None).await.unwrap());
    let b = Session::connect(open("b.db"), None).await.unwrap();
    new_table_from_file(&a, "main", "sqlite").await;
    copy_between(&a, "main", &b, "main", "sqlite").await;
}

/// The ODBC reader against SQL Server, with the driver Windows ships.
#[cfg(windows)]
#[tokio::test]
async fn odbc_sql_server() {
    use sqlvanta_core::io::odbc;
    let Some(url) = std::env::var("SQLVANTA_TEST_MSSQL_URL").ok() else { return };
    let (p, password) = ConnectionProfile::from_url("test", &url).unwrap();
    let base = format!("Driver={{SQL Server}};Server={},{};Database=tempdb", p.host, p.port);
    let conn = odbc::connection_string(&base, &p.username, &password.unwrap_or_default());
    let name = format!("sv_odbc_{}", std::process::id());
    odbc::execute(
        &conn,
        &[
            format!("CREATE TABLE {name} (id int NOT NULL PRIMARY KEY, n nvarchar(20) NULL, b varbinary(8) NULL)"),
            format!("INSERT INTO {name} VALUES (1, N'Ünï 日本', 0x00FF), (2, NULL, NULL)"),
        ],
    )
    .unwrap();
    let source = odbc::open(&conn).unwrap();
    let table = source.tables.iter().find(|t| t.name == name).expect("table listed").clone();
    let described = odbc::describe(&conn, &source, &table, Dialect::Sqlite).unwrap();
    let (columns, preview) = odbc::preview(&conn, &format!("SELECT * FROM {}", source.table_sql(&table)), 10).unwrap();
    let (_, mut stream) = odbc::stream(conn.clone(), format!("SELECT id FROM {name}")).await.unwrap();
    let mut streamed = 0;
    while let Some(r) = stream.next().await {
        r.unwrap();
        streamed += 1;
    }
    odbc::execute(&conn, &[format!("DROP TABLE {name}")]).unwrap();
    assert_eq!(columns, ["id", "n", "b"]);
    assert_eq!(preview[0].values[1], Cell::Text("Ünï 日本".into()));
    assert_eq!(preview[0].values[2], Cell::Bytes(vec![0, 255]));
    assert_eq!(preview[1].values[1], Cell::Null);
    assert_eq!(streamed, 2);
    assert!(described.columns[0].primary && described.columns[0].not_null, "{described:?}");
    // A wrong password must not echo the connection string.
    let bad = odbc::open(&odbc::connection_string(&base, &p.username, "wrong-password-x")).unwrap_err();
    assert!(!bad.to_string().contains("wrong-password-x"), "{bad}");
}
