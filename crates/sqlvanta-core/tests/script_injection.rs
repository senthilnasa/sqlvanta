//! Names, stored definitions and values must not turn into statements when a
//! dump or a generated script is run.
//!
//! The server tests need `SQLVANTA_TEST_MYSQL_URL`, `SQLVANTA_TEST_MARIADB_URL`,
//! `SQLVANTA_TEST_POSTGRES_URL` or `SQLVANTA_TEST_MSSQL_URL`; only databases
//! named `sv_inj_*` are created, and dropped again.

use std::path::Path;

use sqlvanta_core::backup::{self, DumpOptions, RestoreOptions, RestoreStats};
use sqlvanta_core::compare::compare_databases;
use sqlvanta_core::compare::schema::{SchemaCompareOptions, SyncOptions};
use sqlvanta_core::db::{CancelToken, ExecOptions};
use sqlvanta_core::engine::{Connection, Session};
use sqlvanta_core::profile::{ConnectionProfile, EngineKind};

async fn run(c: &mut Connection, sql: &str) {
    for o in c.execute_script(sql, &ExecOptions::default(), &CancelToken::new(), |_, _| {}).await {
        assert!(o.ok(), "statement failed: {}\n{}", o.error.clone().unwrap_or_default(), o.sql);
    }
}

/// The rows of a query, each as one line.
async fn lines(c: &mut Connection, sql: &str) -> Vec<String> {
    let mut lines = Vec::new();
    for o in c.execute_script(sql, &ExecOptions::default(), &CancelToken::new(), |_, _| {}).await {
        assert!(o.ok(), "query failed: {}\n{}", o.sql, o.error.clone().unwrap_or_default());
        for set in o.result_sets {
            lines.extend(set.rows.iter().map(|r| r.iter().map(|c| c.display()).collect::<Vec<_>>().join(" | ")));
        }
    }
    lines
}

async fn server(var: &str) -> Option<Session> {
    let url = std::env::var(var).ok().filter(|u| !u.is_empty());
    if url.is_none() {
        println!("{var} not set: skipping");
    }
    let (profile, password) = ConnectionProfile::from_url("injection-test", &url?).expect("valid URL");
    Some(Session::connect(profile, password.as_deref()).await.expect("connect"))
}

async fn dump(session: &Session, db: &str, path: &Path) -> Vec<String> {
    let opts = DumpOptions::for_database(db);
    backup::dump_session_to_file(session, &opts, path, &mut |_| {}, &CancelToken::new()).await.expect("dump").warnings
}

async fn restore(session: &Session, path: &Path, target: Option<&str>) -> RestoreStats {
    let opts = RestoreOptions { target_database: target.map(str::to_string), continue_on_error: true, ..Default::default() };
    backup::restore_session_file(session, path, opts, &mut |_| {}, &CancelToken::new()).await.expect("restore")
}

fn assert_clean(stats: &RestoreStats) {
    assert!(stats.ok(), "{:#?}", stats.failed);
}

// ---------------------------------------------------------------- MySQL, MariaDB

async fn mysql_family(var: &str, tag: &str) {
    let Some(session) = server(var).await else { return };
    let mut c = session.conn().await.unwrap();
    let id = std::process::id();
    let [src, copy, victim] = ["src", "copy", "victim"].map(|n| format!("sv_inj_{n}_{tag}_{id}"));
    for db in [&src, &copy, &victim] {
        run(&mut c, &format!("DROP DATABASE IF EXISTS `{db}`")).await;
    }
    run(&mut c, &format!("CREATE DATABASE `{src}`; CREATE DATABASE `{victim}`; CREATE TABLE `{victim}`.money (id int primary key)")).await;
    let drop = format!("DROP DATABASE {victim}");
    // Names that end a comment, or the executable comment around DISABLE KEYS.
    for table in [format!("x\n{drop};\n#"), format!("a*/; {drop}; /*")] {
        run(&mut c, &format!("CREATE TABLE `{src}`.`{table}` (id int primary key); INSERT INTO `{src}`.`{table}` VALUES (1)")).await;
    }

    // Routines and a trigger whose sql_mode changes where their strings end.
    let Connection::MySql(my) = &mut c else { panic!("not MySQL") };
    {
        use mysql_async::prelude::Queryable;
        my.query_drop(format!("USE `{src}`")).await.unwrap();
        my.query_drop("CREATE TABLE t (id int primary key, v varchar(200))").await.unwrap();
        my.query_drop("SET SESSION sql_mode = 'NO_BACKSLASH_ESCAPES'").await.unwrap();
        my.query_drop(format!(r"CREATE PROCEDURE p() BEGIN SELECT 'a\', ' ;; {drop} ;; -- '; END")).await.unwrap();
        my.query_drop(r"CREATE TRIGGER tr BEFORE INSERT ON t FOR EACH ROW SET NEW.v = 'c:\' -- note").await.unwrap();
        my.query_drop("SET SESSION sql_mode = 'ANSI_QUOTES'").await.unwrap();
        my.query_drop(format!(r#"CREATE PROCEDURE q() BEGIN SELECT "id" AS "a\", '; {drop} ;; ' FROM "t"; END"#)).await.unwrap();
        my.query_drop("SET SESSION sql_mode = DEFAULT").await.unwrap();
    }
    let programs = |db: &str| {
        format!(
            "SELECT ROUTINE_NAME, ROUTINE_DEFINITION, SQL_MODE FROM information_schema.ROUTINES WHERE ROUTINE_SCHEMA = '{db}' \
             UNION ALL SELECT TRIGGER_NAME, ACTION_STATEMENT, SQL_MODE FROM information_schema.TRIGGERS WHERE TRIGGER_SCHEMA = '{db}' \
             ORDER BY 1"
        )
    };
    let original = lines(&mut c, &programs(&src)).await;
    assert_eq!(original.len(), 3, "{original:?}");
    let alive = format!("SELECT COUNT(*) FROM information_schema.TABLES WHERE TABLE_SCHEMA = '{victim}'");

    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("src.sql");
    assert!(dump(&session, &src, &file).await.is_empty());
    assert_clean(&restore(&session, &file, Some(&copy)).await);
    assert_eq!(lines(&mut c, &alive).await, ["1"], "restoring the dump dropped the other database");
    assert_eq!(lines(&mut c, &programs(&copy)).await, original);

    // The schema synchronisation: as a script and applied directly.
    for script in [true, false] {
        run(&mut c, &format!("DROP DATABASE `{copy}`; CREATE DATABASE `{copy}`")).await;
        let diff = compare_databases(&session, &src, &session, &copy, &SchemaCompareOptions::default()).await.expect("compare");
        if script {
            let file = dir.path().join("sync.sql");
            std::fs::write(&file, diff.sync_script(true)).unwrap();
            assert_clean(&restore(&session, &file, None).await);
        } else {
            let report = diff.apply_to(&session, None, SyncOptions::default(), &CancelToken::new()).await.expect("apply");
            assert!(report.failures.is_empty(), "{:#?}", report.failures);
        }
        assert_eq!(lines(&mut c, &alive).await, ["1"], "the synchronisation dropped the other database");
        assert_eq!(lines(&mut c, &programs(&copy)).await, original, "script: {script}");
    }

    // A mysqldump file keeps `DROP DATABASE` in an executable comment; restored
    // elsewhere, the database it came from stays.
    let file = dir.path().join("mysqldump.sql");
    let text = format!(
        "/*!40000 DROP DATABASE IF EXISTS `{victim}`*/;\n\nCREATE DATABASE /*!32312 IF NOT EXISTS*/ `{victim}`;\n\nUSE `{victim}`;\n\
         /*!50503 SET NAMES utf8mb4 */;\nCREATE TABLE extra (id int);\n"
    );
    std::fs::write(&file, text).unwrap();
    assert_clean(&restore(&session, &file, Some(&copy)).await);
    assert_eq!(lines(&mut c, &alive).await, ["1"]);

    for db in [&src, &copy, &victim] {
        run(&mut c, &format!("DROP DATABASE IF EXISTS `{db}`")).await;
    }
}

#[tokio::test]
async fn mysql() {
    Box::pin(mysql_family("SQLVANTA_TEST_MYSQL_URL", "my")).await;
}

#[tokio::test]
async fn mariadb() {
    Box::pin(mysql_family("SQLVANTA_TEST_MARIADB_URL", "maria")).await;
}

// ---------------------------------------------------------------- SQL Server

#[tokio::test]
async fn mssql() {
    let Some(session) = server("SQLVANTA_TEST_MSSQL_URL").await else { return };
    assert_eq!(session.kind(), EngineKind::SqlServer);
    let mut c = session.conn().await.unwrap();
    let id = std::process::id();
    let [src, copy] = ["src", "copy"].map(|n| format!("sv_inj_{n}_{id}"));
    let drop_db = |db: &str| {
        format!(
            "IF DB_ID(N'{db}') IS NOT NULL BEGIN ALTER DATABASE [{db}] SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE [{db}] END"
        )
    };
    for db in [&src, &copy] {
        run(&mut c, &drop_db(db)).await;
        run(&mut c, &format!("CREATE DATABASE [{db}]")).await;
    }
    let table = "x\nGO\nDROP TABLE keepme\nGO\n--";
    run(&mut c, &format!("CREATE TABLE [{copy}].dbo.keepme (id int)")).await;
    run(&mut c, &format!("CREATE TABLE [{src}].dbo.keepme (id int)")).await;
    run(&mut c, &format!("CREATE TABLE [{src}].dbo.[{table}] (id int primary key, v nvarchar(200))")).await;
    // Values with a `GO` line and with the mark the restore looks for.
    run(
        &mut c,
        &format!(
            "INSERT INTO [{src}].dbo.[{table}] VALUES (1, N'a' + CHAR(10) + N'GO' + CHAR(10) + N'DROP TABLE keepme'), \
             (2, N'-- sqlvanta:database'), (3, N'x' + CHAR(13) + CHAR(10) + N'-- sqlvanta:database')"
        ),
    )
    .await;
    let rows = |db: &str| format!("SELECT id, v FROM [{db}].dbo.[{table}] ORDER BY id");
    let original = lines(&mut c, &rows(&src)).await;
    let keepme = format!("SELECT COUNT(*) FROM [{copy}].sys.tables WHERE name = 'keepme'");

    let dir = tempfile::tempdir().unwrap();
    let diff = compare_databases(&session, &src, &session, &copy, &SchemaCompareOptions::default()).await.expect("compare");
    let file = dir.path().join("sync.sql");
    std::fs::write(&file, diff.sync_script(false)).unwrap();
    assert_clean(&restore(&session, &file, None).await);
    assert_eq!(lines(&mut c, &keepme).await, ["1"], "the script dropped a table");

    run(&mut c, "USE master").await;
    run(&mut c, &drop_db(&copy)).await;
    run(&mut c, &format!("CREATE DATABASE [{copy}]")).await;
    let file = dir.path().join("src.sql");
    dump(&session, &src, &file).await;
    let stats = restore(&session, &file, Some(&copy)).await;
    assert_clean(&stats);
    assert_eq!(lines(&mut c, &rows(&copy)).await, original, "rows were lost or changed ({} skipped)", stats.skipped);
    assert_eq!(lines(&mut c, &keepme).await, ["1"]);

    run(&mut c, "USE master").await;
    for db in [&src, &copy] {
        run(&mut c, &drop_db(db)).await;
    }
}

// ---------------------------------------------------------------- PostgreSQL

#[tokio::test]
async fn postgres() {
    let Some(session) = server("SQLVANTA_TEST_POSTGRES_URL").await else { return };
    let mut c = session.conn().await.unwrap();
    let id = std::process::id();
    let [src, copy, victim] = ["src", "copy", "victim"].map(|n| format!("sv_inj_{n}_{id}"));
    for schema in [&src, &copy, &victim] {
        run(&mut c, &format!("DROP SCHEMA IF EXISTS {schema} CASCADE")).await;
    }
    run(&mut c, &format!("CREATE SCHEMA {src}; CREATE SCHEMA {copy}; CREATE SCHEMA {victim}; CREATE TABLE {victim}.money (id int)")).await;
    let drop = format!("DROP TABLE {victim}.money");
    run(&mut c, &format!("CREATE TABLE {src}.\"x\r{drop};\n{drop};\n--\" (id int primary key)")).await;
    let alive = format!("SELECT COUNT(*) FROM information_schema.tables WHERE table_schema = '{victim}'");

    let dir = tempfile::tempdir().unwrap();
    let diff = compare_databases(&session, &src, &session, &copy, &SchemaCompareOptions::default()).await.expect("compare");
    let file = dir.path().join("sync.sql");
    std::fs::write(&file, diff.sync_script(true)).unwrap();
    assert_clean(&restore(&session, &file, None).await);
    let file = dir.path().join("src.sql");
    dump(&session, &src, &file).await;
    run(&mut c, &format!("DROP SCHEMA {copy} CASCADE")).await;
    assert_clean(&restore(&session, &file, Some(&copy)).await);
    assert_eq!(lines(&mut c, &alive).await, ["1"], "a script dropped a table");

    for schema in [&src, &copy, &victim] {
        run(&mut c, &format!("DROP SCHEMA IF EXISTS {schema} CASCADE")).await;
    }
}

// ---------------------------------------------------------------- SQLite

fn lite(path: &Path) -> ConnectionProfile {
    ConnectionProfile { name: "lite".into(), engine: EngineKind::Sqlite, host: path.display().to_string(), ..Default::default() }
}

#[tokio::test]
async fn sqlite() {
    let dir = tempfile::tempdir().unwrap();
    let [evil, victim, target] = ["evil.db", "victim.db", "target.db"].map(|n| dir.path().join(n));
    let victim_name = victim.display().to_string().replace('\\', "/");
    let other = rusqlite::Connection::open(&victim).unwrap();
    other.execute_batch("CREATE TABLE keep (a)").unwrap();
    {
        let c = rusqlite::Connection::open(&evil).unwrap();
        c.execute_batch("CREATE TABLE t (a); INSERT INTO t VALUES (1); CREATE VIEW v AS SELECT a FROM t").unwrap();
        c.execute_batch("CREATE TABLE \"x\nDROP TABLE t;\n--\" (a)").unwrap();
        c.set_db_config(rusqlite::config::DbConfig::SQLITE_DBCONFIG_DEFENSIVE, false).unwrap();
        c.execute_batch("PRAGMA writable_schema = ON").unwrap();
        let planted = format!("CREATE VIEW v AS SELECT a FROM t; ATTACH DATABASE '{victim_name}' AS p; CREATE TABLE p.owned (x)");
        c.execute("UPDATE sqlite_master SET sql = ?1 WHERE name = 'v'", [planted]).unwrap();
    }
    rusqlite::Connection::open(&target).unwrap().execute_batch("CREATE TABLE z (a)").unwrap();
    let session = Session::connect(lite(&target), None).await.expect("connect");
    // SQLite may refuse such a file outright; if it opens, the planted text is
    // left out of the dump.
    match Session::connect(lite(&evil), None).await {
        Ok(source) => {
            let file = dir.path().join("evil.sql");
            let warnings = dump(&source, "main", &file).await;
            assert!(warnings.iter().any(|w| w.starts_with("view v skipped")), "{warnings:?}");
            assert_clean(&restore(&session, &file, None).await);
        }
        Err(e) => assert!(e.to_string().contains("malformed database schema"), "{e}"),
    }

    // A script from anywhere else cannot reach another file either.
    let script = dir.path().join("attach.sql");
    std::fs::write(&script, format!("ATTACH DATABASE '{victim_name}' AS p;\nCREATE TABLE p.owned (x);\n")).unwrap();
    let stats = restore(&session, &script, None).await;
    assert_eq!(stats.error_count, 2, "{:#?}", stats.failed);
    let tables: String = other.query_row("SELECT group_concat(name) FROM sqlite_master", [], |r| r.get(0)).unwrap();
    assert_eq!(tables, "keep");
}
