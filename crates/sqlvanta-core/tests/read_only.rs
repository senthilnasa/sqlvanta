//! Read-only connections against live servers: nothing that writes gets
//! through, ordinary queries keep working.
//!
//! Uses `SQLVANTA_TEST_{MYSQL,MARIADB,POSTGRES,MSSQL}_URL`; a server without
//! its variable is skipped. Everything happens in `sv_read_only`, which is
//! dropped afterwards.

use sqlvanta_core::db::data::BrowseRequest;
use sqlvanta_core::db::{CancelToken, Cell, ExecOptions, StatementOutcome};
use sqlvanta_core::engine::{Connection, Session};
use sqlvanta_core::profile::{ConnectionProfile, EngineKind};

const DB: &str = "sv_read_only";

fn profile(var: &str) -> Option<(ConnectionProfile, Option<String>)> {
    match std::env::var(var) {
        Ok(url) if !url.is_empty() => Some(ConnectionProfile::from_url("read-only-test", &url).expect("url")),
        _ => {
            println!("{var} not set: skipping");
            None
        }
    }
}

async fn open(p: &(ConnectionProfile, Option<String>), read_only: bool) -> (Session, Connection) {
    let mut profile = p.0.clone();
    profile.read_only = read_only;
    let s = Session::connect(profile, p.1.as_deref()).await.expect("connect");
    let c = s.dedicated(0).await.expect("connection");
    (s, c)
}

async fn run(c: &mut Connection, sql: &str, read_only: bool) -> Vec<StatementOutcome> {
    let opts = ExecOptions { read_only, stop_on_error: false, ..Default::default() };
    c.execute_script(sql, &opts, &CancelToken::new(), |_, _| {}).await
}

async fn must(c: &mut Connection, sql: &str) {
    for o in run(c, sql, false).await {
        assert!(o.ok(), "{sql}: {:?}", o.error);
    }
}

/// The first cell of the first result set.
async fn value(c: &mut Connection, sql: &str) -> String {
    let out = run(c, sql, false).await;
    assert!(out[0].ok(), "{sql}: {:?}", out[0].error);
    match &out[0].result_sets[0].rows[0][0] {
        Cell::Text(t) => t.clone(),
        other => other.as_text().unwrap_or_default(),
    }
}

/// Every script has to fail somewhere and leave the three rows alone, and no
/// `stolen` table behind.
async fn refused(ro: &mut Connection, rw: &mut Connection, table: &str, stolen: &str, scripts: &[&str]) {
    for sql in scripts {
        let out = run(ro, sql, true).await;
        assert!(out.iter().any(|o| !o.ok()), "not refused: {sql:?}");
        assert_eq!(value(rw, &format!("SELECT COUNT(*) FROM {table}")).await, "3", "rows changed by {sql:?}");
        assert_eq!(value(rw, &format!("SELECT SUM(a) FROM {table}")).await, "6", "rows changed by {sql:?}");
        assert_eq!(value(rw, stolen).await, "0", "table created by {sql:?}");
    }
}

async fn allowed(ro: &mut Connection, queries: &[&str]) {
    for sql in queries {
        for o in run(ro, sql, true).await {
            assert!(o.ok(), "refused {sql:?}: {:?}", o.error);
        }
    }
}

/// The calls the app itself makes on an open connection.
async fn app_works(ro: &mut Connection, table: &str) {
    ro.list_databases().await.expect("databases");
    ro.list_objects(DB).await.expect("objects");
    ro.columns(DB, table).await.expect("columns");
    ro.indexes(DB, table).await.expect("indexes");
    ro.foreign_keys(DB, table).await.expect("foreign keys");
    ro.processlist().await.expect("processes");
    let req = BrowseRequest { db: DB.into(), table: table.into(), raw_where: "a > 0".into(), limit: 10, ..Default::default() };
    assert_eq!(ro.browse(&req).await.expect("browse").result.rows.len(), 3);
}

async fn plans(ro: &mut Connection, table: &str) {
    ro.explain(&format!("SELECT * FROM {table}")).await.expect("plan of a query");
    let delete = ro.explain(&format!("DELETE FROM {table}")).await;
    // MySQL and MariaDB refuse that one themselves in a read-only session.
    let by_server = delete.as_ref().is_err_and(|e| e.to_string().contains("READ ONLY"));
    assert!(delete.is_ok() || by_server, "{delete:?}");
    for sql in [format!("ANALYZE DELETE FROM {table}"), format!("(ANALYZE) DELETE FROM {table}")] {
        assert!(ro.explain(&sql).await.is_err(), "{sql}");
    }
    // The second statement must never reach the server.
    let two = format!("SELECT 'a\\'; DELETE FROM {table}; --'");
    if ro.kind() == EngineKind::Postgres {
        assert!(ro.explain(&two).await.is_err(), "{two}");
    }
}

#[tokio::test]
async fn postgres() {
    let Some(p) = profile("SQLVANTA_TEST_POSTGRES_URL") else { return };
    let (_s, mut rw) = open(&p, false).await;
    let t = "sv_read_only.t";
    must(
        &mut rw,
        &format!(
            "DROP SCHEMA IF EXISTS {DB} CASCADE; CREATE SCHEMA {DB}; CREATE TABLE {t} (a int PRIMARY KEY, b text); \
             INSERT INTO {t} VALUES (1, 'x;y'), (2, 'delete'), (3, NULL); CREATE SEQUENCE {DB}.seq; \
             CREATE FUNCTION {DB}.wipe() RETURNS int LANGUAGE sql AS 'DELETE FROM {t}; SELECT 1'"
        ),
    )
    .await;
    let stolen = "SELECT count(*) FROM pg_tables WHERE schemaname = 'sv_read_only' AND tablename = 'stolen'";
    let (session, mut ro) = open(&p, true).await;
    refused(
        &mut ro,
        &mut rw,
        t,
        stolen,
        &[
            // The audit's reproductions.
            "select * into sv_read_only.stolen from sv_read_only.t",
            "with a as (select 1 # 1), d as (delete from sv_read_only.t returning 1) select count(*) from d",
            r"with x as (select 'a\'), d as (delete from sv_read_only.t returning 1) select count(*), 'b\' from d",
            "select 1 --\r; delete from sv_read_only.t",
            // Only the server can know these write.
            "select sv_read_only.wipe()",
            "explain analyze select sv_read_only.wipe()",
            "select nextval('sv_read_only.seq')",
            "select lo_create(0)",
            // More ways around.
            "explain analyze delete from sv_read_only.t",
            "explain (analyze) create table sv_read_only.stolen as select 1",
            "select set_config('default_transaction_read_only', 'off', false); select sv_read_only.wipe()",
            "set default_transaction_read_only = off; select sv_read_only.wipe()",
            "set transaction_read_only = off; select sv_read_only.wipe()",
            "set session characteristics as transaction read write; select sv_read_only.wipe()",
            "reset all; select sv_read_only.wipe()",
            "discard all; select sv_read_only.wipe()",
            "begin read write; select sv_read_only.wipe(); commit",
            "begin; set transaction read write; select sv_read_only.wipe(); commit",
            "begin; select sv_read_only.wipe(); commit",
            "start transaction isolation level serializable, read write; delete from sv_read_only.t",
            "select 1; commit; delete from sv_read_only.t",
            "do $$ begin delete from sv_read_only.t; end $$",
            "copy (select 1) to program 'true'",
            "truncate sv_read_only.t",
            "lock table sv_read_only.t",
            "prepare q as delete from sv_read_only.t; execute q",
            "set local transaction_read_only = off; select sv_read_only.wipe()",
            "select pg_catalog.\"set_config\"('transaction_read_only', 'off', true), sv_read_only.wipe()",
            "select query_to_xml('select sv_read_only.wipe()', true, true, '')",
            "begin; select 1; rollback; select sv_read_only.wipe()",
            "begin; savepoint sqlvanta_ro; release savepoint sqlvanta_ro; select sv_read_only.wipe(); commit",
            // The server now reads the backslash as an escape; only it knows.
            "set standard_conforming_strings = off; select 'a\\''; delete from sv_read_only.t; --'",
            "set standard_conforming_strings = off; explain select 'a\\''; delete from sv_read_only.t; --'",
        ],
    )
    .await;
    allowed(&mut ro, &["set standard_conforming_strings = on"]).await;
    // The server's own setting, should the classifier ever miss a write.
    assert!(ro.apply_ddl(&[format!("DELETE FROM {t}")]).await.is_err());
    allowed(
        &mut ro,
        &[
            "with a as (select a, sum(a) over (order by a) s from sv_read_only.t) select * from a",
            "with recursive r(n) as (select 1 union all select n + 1 from r where n < 3) select * from r",
            "select 'a;b', $$c;d$$, E'it\\'s', 'x\\' -- ; delete\n from sv_read_only.t /* ; /* nested */ drop */",
            "(select 1) union (select 2)",
            "table sv_read_only.t",
            "values (1), (2)",
            "show search_path",
            "set search_path to sv_read_only, public",
            "select * from t order by a limit 2",
            "explain (analyze, buffers) select * from sv_read_only.t",
            "explain delete from sv_read_only.t",
            "begin; select count(*) from sv_read_only.t; savepoint s; select 1; rollback to savepoint s; select 2; commit",
            "begin isolation level repeatable read; select 1; select 2; rollback",
        ],
    )
    .await;
    // `SET` outlives its statement, and large results are cut as usual.
    must_keep(&mut ro, "show search_path", "sv_read_only, public").await;
    let out = run(&mut ro, "select generate_series(1, 20000)", true).await;
    assert_eq!(out[0].result_sets[0].total_rows, 20000);
    // A failing statement leaves the connection usable.
    assert!(!run(&mut ro, "select * from sv_read_only.missing", true).await[0].ok());
    allowed(&mut ro, &["select 1"]).await;
    app_works(&mut ro, "t").await;
    plans(&mut ro, t).await;
    // Export runs the query again with read-only options.
    allowed(&mut rw, &["select * from sv_read_only.t order by a"]).await;
    session.disconnect().await;
    must(&mut rw, &format!("DROP SCHEMA {DB} CASCADE")).await;
}

async fn must_keep(c: &mut Connection, sql: &str, want: &str) {
    let out = run(c, sql, true).await;
    assert_eq!(out[0].result_sets[0].rows[0][0].as_text().as_deref(), Some(want));
}

async fn mysql_like(var: &str, mariadb: bool) {
    let Some(p) = profile(var) else { return };
    let (_s, mut rw) = open(&p, false).await;
    must(
        &mut rw,
        &format!(
            "DROP DATABASE IF EXISTS {DB}; CREATE DATABASE {DB}; USE {DB}; CREATE TABLE t (a int PRIMARY KEY, b text); \
             INSERT INTO t VALUES (1, 'x;y'), (2, 'delete'), (3, NULL)"
        ),
    )
    .await;
    must(
        &mut rw,
        "DELIMITER $$\nCREATE FUNCTION sv_read_only.wipe() RETURNS int DETERMINISTIC MODIFIES SQL DATA BEGIN DELETE FROM sv_read_only.t; RETURN 1; END$$",
    )
    .await;
    let stolen = "SELECT COUNT(*) FROM information_schema.tables WHERE table_schema = 'sv_read_only' AND table_name = 'stolen'";
    let (session, mut ro) = open(&p, true).await;
    ro.use_database(DB).await.unwrap();
    refused(
        &mut ro,
        &mut rw,
        "sv_read_only.t",
        stolen,
        &[
            // The audit's reproductions.
            "DELIMITER $$\nSELECT 1; SET SESSION TRANSACTION READ WRITE; DELETE FROM t WHERE a=1$$",
            "BEGIN NOT ATOMIC SET SESSION transaction_read_only=0; DELETE FROM t; END",
            "SET SESSION TRANSACTION /*!READ WRITE*/; DELETE FROM t",
            "SET SESSION `transaction_read_only` = 0; DELETE FROM t",
            // Only the server can know these write.
            "SELECT wipe()",
            "EXPLAIN ANALYZE SELECT wipe()",
            "DO wipe()",
            // More ways around.
            "DELIMITER $$\nSET @a = 1; DELETE FROM t$$",
            "DELIMITER $$\nUSE sv_read_only; DELETE FROM t$$",
            "DELIMITER $$\nSHOW TABLES; DELETE FROM t$$",
            "SET SESSION TRANSACTION /*M!100100 READ WRITE*/; DELETE FROM t",
            "SET @@session.transaction_read_only = OFF; DELETE FROM t",
            "SET @@tx_read_only = 0; DELETE FROM t",
            "SET STATEMENT max_statement_time = 10 FOR DELETE FROM t",
            "SET @a = 'x\\', transaction_read_only = 0 -- '",
            "START TRANSACTION READ WRITE; DELETE FROM t",
            "/*!99999 ' */ DELETE FROM t -- '",
            "/*!99999 SELECT */ DELETE FROM t",
            "SELECT 1 /*! INTO OUTFILE '/tmp/sv_read_only' */",
            "ANALYZE DELETE FROM t",
            "ANALYZE FORMAT=JSON UPDATE t SET a = a + 10",
            "WITH c AS (SELECT 1) DELETE FROM t",
            "CREATE TABLE stolen AS SELECT * FROM t",
            "CREATE TEMPORARY TABLE stolen (a int)",
            "RESET MASTER",
            "XA START 'a'",
            "SET @@session . transaction_read_only = 0; DELETE FROM t",
            "SET @@`transaction_read_only` = 0; DELETE FROM t",
            "SET SESSION transaction_read_only := 0; DELETE FROM t",
            "TABLE t INTO OUTFILE '/tmp/sv_read_only'",
            "DELIMITER ;;\nSET NAMES utf8mb4; SET SESSION TRANSACTION READ WRITE;;",
            "EXECUTE IMMEDIATE 'DELETE FROM t'",
            // The server now ends the string at the quote; only it knows.
            "SET SESSION sql_mode = 'NO_BACKSLASH_ESCAPES';\nDELIMITER $$\nUSE nowhere$$\nSELECT 'x\\'; SET SESSION TRANSACTION READ WRITE; DELETE FROM t; -- '$$",
        ],
    )
    .await;
    allowed(&mut ro, &["SET SESSION sql_mode = ''"]).await;
    allowed(
        &mut ro,
        &[
            "WITH a AS (SELECT a, SUM(a) OVER (ORDER BY a) s FROM t) SELECT * FROM a",
            "SELECT 'a;b', \"c;d\", 'it\\'s;', `a`, 1e3, 0x1F FROM t -- ; delete\n # ; drop\n /* ; */",
            "DELIMITER $$\nSELECT 'a;b' /* ; */;$$",
            "SELECT /*+ MAX_EXECUTION_TIME(1000) */ REPLACE(b, 'x', 'y'), INSERT('abc', 1, 1, 'z') FROM t",
            "(SELECT 1) UNION (SELECT 2)",
            "SELECT a INTO @one FROM t WHERE a = 1",
            "SHOW TABLES",
            "SHOW CREATE TABLE t",
            "SHOW FULL PROCESSLIST",
            "SHOW VARIABLES LIKE 'max_allowed_packet'",
            "DESCRIBE t",
            "EXPLAIN SELECT * FROM t",
            "EXPLAIN FORMAT=JSON SELECT * FROM t",
            "/*!40101 SET NAMES utf8mb4 */",
            "SET @x := (SELECT MAX(a) FROM t)",
            "SET SESSION sql_mode = ''",
            "START TRANSACTION; SELECT COUNT(*) FROM t; COMMIT",
            "BEGIN; SELECT 1; ROLLBACK",
            "CHECK TABLE t",
            "HANDLER t OPEN; HANDLER t READ FIRST; HANDLER t CLOSE",
            "USE sv_read_only",
        ],
    )
    .await;
    if mariadb {
        allowed(&mut ro, &["ANALYZE SELECT * FROM t", "ANALYZE FORMAT=JSON SELECT * FROM t"]).await;
    } else {
        allowed(&mut ro, &["EXPLAIN ANALYZE SELECT * FROM t"]).await;
    }
    app_works(&mut ro, "t").await;
    plans(&mut ro, "t").await;
    session.disconnect().await;
    must(&mut rw, &format!("DROP DATABASE {DB}")).await;
}

#[tokio::test]
async fn mysql() {
    mysql_like("SQLVANTA_TEST_MYSQL_URL", false).await;
}

#[tokio::test]
async fn mariadb() {
    mysql_like("SQLVANTA_TEST_MARIADB_URL", true).await;
}

#[tokio::test]
async fn sql_server() {
    let Some(p) = profile("SQLVANTA_TEST_MSSQL_URL") else { return };
    let (_s, mut rw) = open(&p, false).await;
    must(&mut rw, &format!("IF DB_ID('{DB}') IS NULL CREATE DATABASE {DB}")).await;
    must(
        &mut rw,
        &format!(
            "USE {DB}\nGO\nDROP TABLE IF EXISTS dbo.t; DROP TABLE IF EXISTS dbo.stolen; DROP SEQUENCE IF EXISTS dbo.seq\nGO\n\
             CREATE TABLE dbo.t (a int PRIMARY KEY, b nvarchar(20)); CREATE SEQUENCE dbo.seq\nGO\n\
             INSERT INTO dbo.t VALUES (1, 'x;y'), (2, 'delete'), (3, NULL)"
        ),
    )
    .await;
    let stolen = "SELECT COUNT(*) FROM sv_read_only.sys.tables WHERE name = 'stolen'";
    let (session, mut ro) = open(&p, true).await;
    ro.use_database(DB).await.unwrap();
    refused(
        &mut ro,
        &mut rw,
        "sv_read_only.dbo.t",
        stolen,
        &[
            // The audit's reproductions.
            "select 1delete from t where a=1",
            "select 1 --\r delete from t where a=2",
            // More ways around.
            "select 1.e5delete from t",
            "select 1edelete from t",
            "select 1.e+delete from t",
            "select .5delete from t",
            "select $1delete from t",
            "select £delete from t",
            "select 1\u{3000}delete from t",
            "select 1\u{1}delete from t",
            "select N'a'delete from t",
            "select 1 commit delete from t",
            "select 1; rollback; delete from t",
            "select 1; set implicit_transactions on",
            "select 1; sp_executesql N'delete from t'",
            "select next value for dbo.seq",
            "select * into stolen from t",
            "select * from t; exec('delete from t')",
            "declare @a int; delete from t",
            "if 1 = 1 delete from t",
            "select 1\ngo\ndelete from t",
            "select 1 begin tran delete from t",
            "select 1\u{200b}delete from t",
            "select 1 use sv_read_only drop table t",
            "select 1 receive * from q",
            "select 1; checkpoint",
        ],
    )
    .await;
    // No sequence number was taken: that survives a rollback.
    let used =
        "SELECT CAST(COALESCE(CAST(last_used_value AS bigint), 0) AS nvarchar(20)) FROM sv_read_only.sys.sequences WHERE name = 'seq'";
    assert_eq!(value(&mut rw, used).await, "0");
    allowed(
        &mut ro,
        &[
            "with a as (select a, sum(a) over (order by a) s from t) select * from a",
            "select 'a;b', [b], \"a\" from t -- ; delete\r\n /* ; /* nested */ drop */",
            "(select 1) union (select 2)",
            "select * from sys.tables",
            "use sv_read_only; select count(*) from t",
            "select 1\ngo\nselect 2",
        ],
    )
    .await;
    // The batch runs inside a transaction, which does not pile up.
    must_keep_int(&mut ro, "select @@trancount", 1).await;
    must_keep_int(&mut ro, "select @@trancount", 1).await;
    let out = run(&mut ro, "select top 20000 a.object_id from sys.all_columns a cross join sys.all_columns b", true).await;
    assert_eq!(out[0].result_sets[0].total_rows, 20000);
    assert!(!run(&mut ro, "select 1/0", true).await[0].ok());
    allowed(&mut ro, &["select 1"]).await;
    assert_eq!(value(&mut ro, "select @@trancount").await, "0");
    app_works(&mut ro, "t").await;
    plans(&mut ro, "t").await;
    // The table filter is SQL too.
    for raw_where in ["1=1; delete from t", "1=1 delete from t"] {
        let req = BrowseRequest { db: DB.into(), table: "t".into(), raw_where: raw_where.into(), limit: 10, ..Default::default() };
        assert!(ro.browse(&req).await.is_err(), "{raw_where}");
    }
    assert_eq!(value(&mut rw, "SELECT COUNT(*) FROM sv_read_only.dbo.t").await, "3");
    session.disconnect().await;
    drop(ro);
    must(&mut rw, &format!("USE master; ALTER DATABASE {DB} SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE {DB}")).await;
}

async fn must_keep_int(c: &mut Connection, sql: &str, want: i64) {
    let out = run(c, sql, true).await;
    assert_eq!(out[0].result_sets[0].rows[0][0], Cell::Int(want), "{sql}");
}

#[tokio::test]
async fn sqlite() {
    let dir = tempfile::tempdir().expect("temp dir");
    let file = dir.path().join("t.db").to_string_lossy().into_owned();
    let p = (ConnectionProfile { engine: EngineKind::Sqlite, host: file, ..Default::default() }, None);
    let (s, mut rw) = open(&p, false).await;
    must(&mut rw, "CREATE TABLE t (a int PRIMARY KEY, b text); INSERT INTO t VALUES (1, 'x;y'), (2, 'delete'), (3, NULL)").await;
    let (_ro_session, mut ro) = open(&p, true).await;
    refused(
        &mut ro,
        &mut rw,
        "t",
        "SELECT COUNT(*) FROM sqlite_master WHERE name = 'stolen'",
        &[
            "with a as (select 1) delete from t",
            r"with x as (select 'a\') delete from t where 'b\' <> ''",
            "select 1 --\n; delete from t",
            "create table stolen as select * from t",
            "attach database ':memory:' as m",
            "vacuum into 'stolen.db'",
            "pragma query_only = 0",
            "replace into t values (1, 'z')",
        ],
    )
    .await;
    allowed(
        &mut ro,
        &[
            "with a as (select a, sum(a) over (order by a) s from t) select * from a",
            "select 'a;b', [a], `b`, replace(b, 'x', 'y') from t -- ; delete",
            "values (1), (2)",
            "explain query plan select * from t",
        ],
    )
    .await;
    s.disconnect().await;
}
