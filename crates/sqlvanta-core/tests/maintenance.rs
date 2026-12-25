//! Table maintenance and renaming views and triggers on PostgreSQL, SQL
//! Server and SQLite.
//!
//! Set `SQLVANTA_TEST_POSTGRES_URL` and/or `SQLVANTA_TEST_MSSQL_URL`; those
//! tests are skipped when unset. SQLite always runs, on a temporary file. Each
//! test works on its own `sv_m_*` objects and drops them.

use sqlvanta_core::db::maintenance::{self, Maintenance, Report};
use sqlvanta_core::db::meta::ObjectKind;
use sqlvanta_core::db::rename::rename;
use sqlvanta_core::db::{CancelToken, ExecOptions};
use sqlvanta_core::engine::{Connection, Dialect, Session};
use sqlvanta_core::profile::{ConnectionProfile, EngineKind};

fn unique(tag: &str) -> String {
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() % 100_000_000;
    format!("sv_m_{tag}_{t}_{}", std::process::id() % 1000)
}

async fn connect(var: &str) -> Option<Session> {
    let url = std::env::var(var).ok().filter(|s| !s.trim().is_empty())?;
    let (profile, password) = ConnectionProfile::from_url("test", &url).expect("valid test url");
    Some(Session::connect(profile, password.as_deref()).await.expect("connect"))
}

async fn script(c: &mut Connection, sql: &str) -> Result<Vec<String>, String> {
    let mut first_column = Vec::new();
    for o in c.execute_script(sql, &ExecOptions::default(), &CancelToken::new(), |_, _| {}).await {
        if let Some(e) = o.error {
            return Err(e);
        }
        for set in o.result_sets {
            first_column.extend(set.rows.iter().map(|r| r[0].as_text().unwrap_or_default()));
        }
    }
    Ok(first_column)
}

async fn run(c: &mut Connection, sql: &str) -> Vec<String> {
    script(c, sql).await.unwrap_or_else(|e| panic!("{sql}\n=> {e}"))
}

/// Every operation of the engine works on `table` and reports success.
async fn all_operations(c: &mut Connection, dialect: Dialect, db: &str, table: &str) {
    for &op in Maintenance::for_dialect(dialect) {
        let out = maintenance::run(c, op, db, &[table.to_string()], false).await.unwrap();
        assert!(out.len() == 1 && out[0].ok, "{op:?}: {out:?}");
        assert!(!out[0].text.is_empty(), "{op:?}");
    }
}

/// A missing table fails on its own; the others still run.
async fn one_bad_table(c: &mut Connection, op: Maintenance, db: &str, table: &str) {
    let tables = ["sv_m_missing".to_string(), table.to_string()];
    let out: Vec<Report> = maintenance::run(c, op, db, &tables, false).await.unwrap();
    assert!(!out[0].ok && out[1].ok, "{out:?}");
}

#[tokio::test]
async fn sqlite() {
    let dir = tempfile::tempdir().unwrap();
    let profile = ConnectionProfile {
        engine: EngineKind::Sqlite,
        host: dir.path().join("m.db").to_string_lossy().into_owned(),
        ..Default::default()
    };
    let session = Session::connect(profile, None).await.unwrap();
    let mut c = session.conn().await.unwrap();
    run(
        &mut c,
        "CREATE TABLE p (id INTEGER PRIMARY KEY); CREATE TABLE t (id INTEGER PRIMARY KEY, p INT REFERENCES p(id), n TEXT);\
         CREATE INDEX t_n ON t (n); CREATE TABLE log (x); INSERT INTO p VALUES (1); INSERT INTO t VALUES (1, 1, 'a')",
    )
    .await;
    all_operations(&mut c, Dialect::Sqlite, "main", "t").await;
    one_bad_table(&mut c, Maintenance::LiteAnalyze, "main", "t").await;

    run(&mut c, "PRAGMA foreign_keys = OFF; INSERT INTO t VALUES (2, 9, 'b')").await;
    let t = ["t".to_string()];
    let out = maintenance::run(&mut c, Maintenance::LiteForeignKeyCheck, "main", &t, true).await.unwrap();
    assert!(!out[0].ok && out[0].text.contains("Row 2"), "{out:?}");
    let out = maintenance::run(&mut c, Maintenance::LiteIntegrityCheck, "main", &t, true).await.unwrap();
    assert_eq!(out[0].text, "ok");
    assert!(maintenance::run(&mut c, Maintenance::LiteVacuum, "main", &t, true).await.is_err());

    run(
        &mut c,
        "CREATE VIEW v AS SELECT id, n FROM t; CREATE TRIGGER v_ins INSTEAD OF INSERT ON v BEGIN INSERT INTO log VALUES (new.n); END;\
         CREATE TRIGGER t_ins AFTER INSERT ON t BEGIN INSERT INTO log VALUES ('t'); END",
    )
    .await;
    rename(&mut c, ObjectKind::View, "main", None, "v", "new view").await.unwrap();
    assert_eq!(run(&mut c, "SELECT count(*) FROM \"new view\"").await, ["2"]);
    // The view's trigger came along.
    run(&mut c, "INSERT INTO \"new view\" VALUES (7, 'via view')").await;
    assert_eq!(run(&mut c, "SELECT x FROM log").await, ["via view"]);
    rename(&mut c, ObjectKind::Trigger, "main", Some("t"), "t_ins", "t_ins2").await.unwrap();
    let objects = c.list_objects("main").await.unwrap();
    assert_eq!(objects.views, ["new view"]);
    let mut triggers: Vec<String> = objects.triggers.into_iter().map(|t| t.name).collect();
    triggers.sort();
    assert_eq!(triggers, ["t_ins2", "v_ins"]);

    // A taken name changes nothing, also inside an open transaction.
    run(&mut c, "BEGIN; INSERT INTO log VALUES ('kept')").await;
    assert!(rename(&mut c, ObjectKind::View, "main", None, "new view", "t").await.is_err());
    run(&mut c, "COMMIT").await;
    assert_eq!(c.list_objects("main").await.unwrap().views, ["new view"]);
    assert_eq!(run(&mut c, "SELECT count(*) FROM log WHERE x = 'kept'").await, ["1"]);
}

#[tokio::test]
async fn postgres() {
    let Some(session) = connect("SQLVANTA_TEST_POSTGRES_URL").await else { return };
    let mut c = session.conn().await.unwrap();
    let s = unique("pg");
    run(&mut c, &format!("CREATE SCHEMA {s}")).await;
    run(&mut c, &format!("CREATE TABLE {s}.t (id INT PRIMARY KEY, n TEXT)")).await;
    run(&mut c, &format!("INSERT INTO {s}.t VALUES (1, 'a')")).await;
    all_operations(&mut c, Dialect::Postgres, &s, "t").await;
    one_bad_table(&mut c, Maintenance::PgVacuum, &s, "t").await;

    run(&mut c, &format!("CREATE VIEW {s}.v AS SELECT id FROM {s}.t")).await;
    run(&mut c, &format!("CREATE FUNCTION {s}.f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$")).await;
    run(&mut c, &format!("CREATE TRIGGER tr BEFORE INSERT ON {s}.t FOR EACH ROW EXECUTE FUNCTION {s}.f()")).await;
    rename(&mut c, ObjectKind::View, &s, None, "v", "New View").await.unwrap();
    // The table of the trigger is looked up when not given.
    rename(&mut c, ObjectKind::Trigger, &s, None, "tr", "tr2").await.unwrap();
    let objects = c.list_objects(&s).await.unwrap();
    assert_eq!(objects.views, ["New View"]);
    assert_eq!(objects.triggers[0].name, "tr2");
    assert!(rename(&mut c, ObjectKind::View, &s, None, "New View", "t").await.is_err());

    // Without ownership the server would only warn: it is reported as skipped.
    let role = unique("role");
    run(&mut c, &format!("CREATE ROLE {role}")).await;
    run(&mut c, &format!("GRANT USAGE ON SCHEMA {s} TO {role}")).await;
    run(&mut c, &format!("SET ROLE {role}")).await;
    let out = maintenance::run(&mut c, Maintenance::PgVacuum, &s, &["t".to_string()], false).await;
    run(&mut c, "RESET ROLE").await;
    run(&mut c, &format!("DROP SCHEMA {s} CASCADE")).await;
    run(&mut c, &format!("DROP ROLE {role}")).await;
    let out = out.unwrap();
    assert!(!out[0].ok && out[0].text.starts_with("Skipped"), "{out:?}");
}

#[tokio::test]
async fn sql_server() {
    let Some(session) = connect("SQLVANTA_TEST_MSSQL_URL").await else { return };
    let mut c = session.conn().await.unwrap();
    let db = unique("ms");
    run(&mut c, &format!("CREATE DATABASE {db}")).await;
    let result = tokio::spawn(sql_server_in(session, db.clone())).await;
    run(&mut c, &format!("ALTER DATABASE {db} SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE {db}")).await;
    result.unwrap();
}

async fn sql_server_in(session: Session, db: String) {
    let mut c = session.conn().await.unwrap();
    let exec = |sql: &str| format!("EXEC {db}.sys.sp_executesql N'{}'", sql.replace('\'', "''"));
    for sql in [
        "CREATE SCHEMA s",
        "CREATE TABLE s.t (id INT NOT NULL PRIMARY KEY, n NVARCHAR(20) NULL)",
        "CREATE INDEX t_n ON s.t (n)",
        "INSERT INTO s.t VALUES (1, N'a')",
        "-- the old name stays in comments\nCREATE VIEW s.v AS SELECT id, n FROM s.t",
        "CREATE TRIGGER s.v_ins ON s.v INSTEAD OF INSERT AS INSERT INTO s.t SELECT id, n FROM inserted",
        "CREATE TRIGGER s.t_upd ON s.t AFTER UPDATE AS SET NOCOUNT ON",
        "DISABLE TRIGGER s.t_upd ON s.t",
        "CREATE USER sv_reader WITHOUT LOGIN",
        "GRANT SELECT ON s.v TO sv_reader",
    ] {
        run(&mut c, &exec(sql)).await;
    }
    all_operations(&mut c, Dialect::SqlServer, &db, "s.t").await;
    one_bad_table(&mut c, Maintenance::MsUpdateStatistics, &db, "s.t").await;
    let out = maintenance::run(&mut c, Maintenance::MsCheckTable, &db, &["s.t".to_string()], true).await.unwrap();
    assert!(out[0].ok && out[0].text.contains("1 rows"), "{out:?}");

    rename(&mut c, ObjectKind::View, &db, None, "s.v", "Ünï view").await.unwrap();
    let definition = c.show_create(ObjectKind::View, &db, "s.Ünï view").await.unwrap();
    assert!(definition.contains("[s].[Ünï view]") && !definition.contains("s.v AS"), "{definition}");
    // Permissions and the view's trigger stay.
    let grants = format!("SELECT COUNT(*) FROM {db}.sys.database_permissions WHERE major_id = OBJECT_ID(N'{db}.s.[Ünï view]')");
    assert_eq!(run(&mut c, &grants).await, ["1"]);
    run(&mut c, &exec("INSERT INTO s.[Ünï view] VALUES (2, N'b')")).await;

    rename(&mut c, ObjectKind::Trigger, &db, Some("s.t"), "s.t_upd", "t_upd2").await.unwrap();
    let definition = c.show_create(ObjectKind::Trigger, &db, "s.t_upd2").await.unwrap();
    assert!(definition.contains("[s].[t_upd2]"), "{definition}");
    let disabled = format!("SELECT CAST(is_disabled AS INT) FROM {db}.sys.triggers WHERE name = N't_upd2'");
    assert_eq!(run(&mut c, &disabled).await, ["1"]);

    // A taken name leaves the view as it was.
    assert!(rename(&mut c, ObjectKind::View, &db, None, "s.Ünï view", "t").await.is_err());
    assert_eq!(c.list_objects(&db).await.unwrap().views, ["s.Ünï view"]);
}
