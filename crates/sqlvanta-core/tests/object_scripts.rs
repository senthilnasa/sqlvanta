//! "Alter", "Create …" and the whole-database commands of the object browser,
//! run against SQLite and, when their test URLs are set, PostgreSQL and SQL
//! Server.

use sqlvanta_core::db::meta::ObjectKind::{self, Function, Procedure, Table, Trigger, View};
use sqlvanta_core::db::scripts::{self, NewObject};
use sqlvanta_core::db::{CancelToken, ExecOptions, StatementOutcome};
use sqlvanta_core::engine::{Connection, Dialect, Session};
use sqlvanta_core::profile::{ConnectionProfile, EngineKind};

async fn script(c: &mut Connection, sql: &str, stop_on_error: bool) -> Vec<StatementOutcome> {
    let opts = ExecOptions { stop_on_error, ..Default::default() };
    c.execute_script(sql, &opts, &CancelToken::new(), |_, _| {}).await
}

async fn run(c: &mut Connection, sql: &str) -> Vec<StatementOutcome> {
    let out = script(c, sql, true).await;
    for o in &out {
        assert!(o.ok(), "statement failed: {}\n{}", o.sql, o.error.clone().unwrap_or_default());
    }
    out
}

async fn value(c: &mut Connection, sql: &str) -> String {
    let out = run(c, sql).await;
    let set = out.iter().rev().flat_map(|o| &o.result_sets).next().expect("a result set");
    set.rows.first().and_then(|r| r[0].as_text()).unwrap_or_default()
}

/// Run "Alter" unchanged: it must succeed, twice.
async fn alter_unchanged(session: &Session, c: &mut Connection, kind: ObjectKind, db: &str, name: &str) -> String {
    let mut meta = session.conn().await.expect("connection");
    let sql = scripts::edit_definition(&mut meta, session.info(), kind, db, name).await.expect("edit script");
    for _ in 0..2 {
        run(c, &sql).await;
    }
    sql
}

async fn create(c: &mut Connection, d: Dialect, kind: ObjectKind, db: &str, name: &str, table: &str) {
    for time in scripts::trigger_times(d) {
        let name = format!("{name}_{}", time.to_ascii_lowercase().replace(' ', "_"));
        for event in ["INSERT", "UPDATE", "DELETE"] {
            let name = format!("{name}_{}", event.to_ascii_lowercase());
            let o = NewObject { kind, db, name: &name, table, time, event };
            run(c, &scripts::new_object_script(d, &o).expect("template")).await;
            if kind != Trigger {
                return;
            }
        }
    }
}

#[tokio::test]
async fn sqlite_scripts_run_and_lose_nothing() {
    let path = std::env::temp_dir().join(format!("sqlvanta_objects_{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let profile = ConnectionProfile {
        name: "lite".into(),
        engine: EngineKind::Sqlite,
        host: path.to_string_lossy().into_owned(),
        ..Default::default()
    };
    let session = Session::connect(profile, None).await.expect("open");
    let mut c = session.dedicated(0).await.expect("connection");
    let d = Dialect::Sqlite;
    let side = path.with_extension("side");
    let _ = std::fs::remove_file(&side);
    run(&mut c, &format!("ATTACH '{}' AS side", side.to_string_lossy().replace('\'', "''"))).await;
    run(
        &mut c,
        "CREATE TABLE side.t (id INTEGER PRIMARY KEY, a TEXT);\n\
         CREATE VIEW side.\"a view\" AS SELECT id, a FROM t;\n\
         CREATE TRIGGER side.on_view INSTEAD OF DELETE ON \"a view\" BEGIN DELETE FROM t WHERE id = old.id; END;\n\
         CREATE TRIGGER side.on_t AFTER INSERT ON t BEGIN UPDATE t SET a = 'x;y' WHERE id = new.id; END;",
    )
    .await;

    let view = alter_unchanged(&session, &mut c, View, "side", "a view").await;
    alter_unchanged(&session, &mut c, Trigger, "side", "on_t").await;
    let count = "SELECT COUNT(*) FROM side.sqlite_schema WHERE type IN ('view', 'trigger')";
    assert_eq!(value(&mut c, count).await, "3");

    // A definition that does not work leaves view and trigger alone, with
    // "stop on error" on or off.
    let broken = view.replace("AS SELECT", "AS SELEKT");
    for stop in [true, false] {
        let out = script(&mut c, &broken, stop).await;
        assert!(out.iter().any(|o| !o.ok()));
        assert_eq!(out.last().map(|o| (o.sql.as_str(), o.ok())), Some(("ROLLBACK", true)));
        assert_eq!(value(&mut c, count).await, "3");
    }

    create(&mut c, d, View, "side", "new view", "").await;
    create(&mut c, d, Trigger, "side", "new trigger", "t").await;
    assert_eq!(value(&mut c, count).await, "10");

    drop(c);
    drop(session);
    let _ = std::fs::remove_file(path);
    let _ = std::fs::remove_file(side);
}

fn target(variable: &str) -> Option<(ConnectionProfile, Option<String>)> {
    let url = std::env::var(variable).ok().filter(|u| !u.is_empty());
    let Some(url) = url else {
        eprintln!("{variable} not set: skipping");
        return None;
    };
    Some(ConnectionProfile::from_url("objects-test", &url).expect("valid URL"))
}

#[tokio::test]
async fn postgres_scripts_and_schema_commands() {
    let Some((profile, password)) = target("SQLVANTA_TEST_POSTGRES_URL") else { return };
    let session = Session::connect(profile, password.as_deref()).await.expect("connect");
    let mut c = session.dedicated(0).await.expect("connection");
    let d = Dialect::Postgres;
    let db = format!("sqlvanta_obj_{}", std::process::id());
    let (other, renamed) = (format!("{db}_other"), format!("{db}_renamed"));
    for s in [&db, &other, &renamed] {
        run(&mut c, &format!("DROP SCHEMA IF EXISTS {s} CASCADE")).await;
    }
    run(
        &mut c,
        &format!(
            "CREATE SCHEMA {db};\nCREATE SCHEMA {other};\n\
             CREATE TABLE {other}.lookup (id int PRIMARY KEY);\n\
             CREATE TABLE {db}.parent (id serial PRIMARY KEY, ref int REFERENCES {other}.lookup);\n\
             CREATE TABLE {db}.child (id serial PRIMARY KEY, parent int REFERENCES {db}.parent);\n\
             CREATE VIEW {db}.v WITH (security_barrier=true) AS SELECT p.id, l.id AS l FROM {db}.parent p, {other}.lookup l;\n\
             CREATE FUNCTION {other}.touch() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$;\n\
             CREATE TRIGGER tg BEFORE INSERT ON {db}.parent FOR EACH ROW WHEN (NEW.ref > 0) EXECUTE PROCEDURE {other}.touch();\n\
             ALTER TABLE {db}.parent DISABLE TRIGGER tg;\nCOMMENT ON TRIGGER tg ON {db}.parent IS 'it''s; here';"
        ),
    )
    .await;
    // As in a query tab of this schema.
    c.use_database(&db).await.expect("search path");

    alter_unchanged(&session, &mut c, View, &db, "v").await;
    let options = format!("SELECT array_to_string(reloptions, ',') FROM pg_class WHERE oid = '{db}.v'::regclass");
    assert_eq!(value(&mut c, &options).await, "security_barrier=true");
    let trigger = alter_unchanged(&session, &mut c, Trigger, &db, "tg").await;
    let state = format!(
        "SELECT tgenabled::text || obj_description(oid, 'pg_trigger') FROM pg_trigger WHERE tgrelid = '{db}.parent'::regclass \
         AND tgname = 'tg'"
    );
    assert_eq!(value(&mut c, &state).await, "Dit's; here");
    let broken = trigger.replace("touch()", "missing()");
    for stop in [true, false] {
        assert!(script(&mut c, &broken, stop).await.iter().any(|o| !o.ok()));
        assert_eq!(value(&mut c, &state).await, "Dit's; here");
    }

    for kind in [View, Procedure, Function, Trigger] {
        create(&mut c, d, kind, &db, &format!("new {}", kind.keyword()), "child").await;
    }
    for (kind, name) in [(Function, "new FUNCTION_before_insert"), (Procedure, "new PROCEDURE_before_insert")] {
        alter_unchanged(&session, &mut c, kind, &db, name).await;
    }
    // One trigger name on two tables: only the chosen one goes, then both.
    for table in ["parent", "child"] {
        run(&mut c, &format!("CREATE TRIGGER \"Twin\" BEFORE UPDATE ON {db}.{table} FOR EACH ROW EXECUTE PROCEDURE {other}.touch()")).await;
    }
    let twins = "SELECT string_agg(tgrelid::regclass::text, ',' ORDER BY tgrelid) FROM pg_trigger WHERE tgname = 'Twin'";
    run(&mut c, &scripts::drop_trigger_sql(d, &db, "child", "Twin")).await;
    assert_eq!(value(&mut c, twins).await, "parent");
    run(&mut c, &format!("CREATE TRIGGER \"Twin\" BEFORE UPDATE ON {db}.child FOR EACH ROW EXECUTE PROCEDURE {other}.touch()")).await;
    for table in ["parent", "child"] {
        run(&mut c, &scripts::drop_trigger_sql(d, &db, table, "Twin")).await;
    }
    assert_eq!(value(&mut c, twins).await, "");

    run(&mut c, &format!("INSERT INTO {db}.parent DEFAULT VALUES;\nINSERT INTO {db}.child (parent) VALUES (1)")).await;

    // Rename, then empty: rows first, objects after.
    run(&mut c, &scripts::rename_database_sql(d, &db, &renamed).unwrap()).await;
    for st in scripts::truncate_database_sql(d, &renamed, &["parent".into(), "child".into()]) {
        run(&mut c, &st).await;
    }
    assert_eq!(value(&mut c, &format!("SELECT COUNT(*) FROM {renamed}.child")).await, "0");

    let objects = c.list_objects(&renamed).await.expect("objects");
    let mut chosen: Vec<(ObjectKind, String)> = objects.tables.iter().map(|t| (Table, t.name.clone())).collect();
    chosen.extend(objects.views.iter().map(|n| (View, n.clone())));
    chosen.extend(objects.functions.iter().map(|r| (Function, r.name.clone())));
    chosen.extend(objects.procedures.iter().map(|r| (Procedure, r.name.clone())));
    chosen.extend(objects.triggers.iter().map(|t| (Trigger, t.name.clone())));
    chosen.extend(objects.sequences.iter().map(|n| (ObjectKind::Sequence, n.clone())));

    // Something kept that depends on a chosen table: nothing is dropped.
    run(&mut c, &format!("CREATE VIEW {other}.keeps AS SELECT * FROM {renamed}.child")).await;
    let mut meta = session.conn().await.expect("connection");
    assert!(scripts::drop_objects(&mut meta, &renamed, &chosen).await.is_err());
    assert_eq!(meta.list_objects(&renamed).await.expect("objects").views.len(), objects.views.len());
    run(&mut c, &format!("DROP VIEW {other}.keeps")).await;
    scripts::drop_objects(&mut meta, &renamed, &chosen).await.expect("empty");
    let left = meta.list_objects(&renamed).await.expect("objects");
    assert!(left.tables.is_empty() && left.views.is_empty() && left.functions.is_empty() && left.procedures.is_empty());

    run(&mut c, &format!("DROP SCHEMA {renamed} CASCADE;\nDROP SCHEMA {other} CASCADE")).await;
}

#[tokio::test]
async fn sql_server_scripts_and_database_commands() {
    let Some((profile, password)) = target("SQLVANTA_TEST_MSSQL_URL") else { return };
    let session = Session::connect(profile, password.as_deref()).await.expect("connect");
    let mut c = session.dedicated(0).await.expect("connection");
    let db = format!("sqlvanta_obj_{}", std::process::id());
    let renamed = format!("{db}_renamed");
    run(&mut c, &format!("DROP DATABASE IF EXISTS [{db}]\nGO\nDROP DATABASE IF EXISTS [{renamed}]\nGO\nCREATE DATABASE [{db}]")).await;
    let result = futures_util::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(sql_server(&session, &mut c, &db, &renamed))).await;
    run(&mut c, &format!("USE [master]\nGO\nDROP DATABASE IF EXISTS [{db}]\nGO\nDROP DATABASE IF EXISTS [{renamed}]")).await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

async fn sql_server(session: &Session, c: &mut Connection, db: &str, renamed: &str) {
    let d = Dialect::SqlServer;
    run(
        c,
        &format!(
            "USE [{db}]\nGO\nCREATE SCHEMA hr\nGO\n\
             CREATE TABLE hr.parent (id INT IDENTITY(1,1) PRIMARY KEY, a INT NULL)\n\
             CREATE TABLE dbo.child (id TINYINT IDENTITY(5,5) PRIMARY KEY, parent INT CONSTRAINT fk_child REFERENCES hr.parent(id))\n\
             CREATE TABLE dbo.self (id INT PRIMARY KEY, up INT CONSTRAINT fk_off REFERENCES dbo.self(id))\n\
             ALTER TABLE dbo.self NOCHECK CONSTRAINT fk_off\nGO\n\
             -- kept; CREATE VIEW in a comment\n/* and here */\ncreate\r\n view hr.v AS SELECT id, 'CREATE' AS w FROM hr.parent\nGO\n\
             CREATE TRIGGER hr.on_view ON hr.v INSTEAD OF DELETE AS BEGIN SET NOCOUNT ON; END\nGO\n\
             CREATE PROCEDURE dbo.old_name AS SELECT 1 AS a; SELECT 2 AS b\nGO\nEXEC sp_rename 'dbo.old_name', 'new_name'\nGO\n\
             CrEaTe FuNcTiOn hr.f() RETURNS INT AS BEGIN RETURN 1 END\nGO\n\
             CREATE TRIGGER hr.tg ON hr.parent AFTER DELETE AS BEGIN THROW 50001, 'no deletes', 1; END\nGO\n\
             DISABLE TRIGGER hr.on_view ON hr.v"
        ),
    )
    .await;

    let view = alter_unchanged(session, c, View, db, "hr.v").await;
    assert!(view.starts_with("-- kept") && view.contains("CREATE OR ALTER\r\n view hr.v"), "{view}");
    let triggers = "SELECT COUNT(*) FROM sys.triggers WHERE parent_id = OBJECT_ID('hr.v')";
    assert_eq!(value(c, triggers).await, "1", "ALTER VIEW must keep its INSTEAD OF trigger");
    let procedure = alter_unchanged(session, c, Procedure, db, "new_name").await;
    assert!(procedure.contains("[dbo].[new_name]"), "{procedure}");
    assert_eq!(value(c, "SELECT COUNT(*) FROM sys.procedures").await, "1");
    alter_unchanged(session, c, Function, db, "hr.f").await;
    alter_unchanged(session, c, Trigger, db, "hr.tg").await;

    for kind in [View, Procedure, Function] {
        create(c, d, kind, db, &format!("hr.new {}", kind.keyword()), "").await;
    }
    create(c, d, Trigger, db, "new trigger", "dbo.self").await;

    // Rows in every table, past a key that TRUNCATE would refuse.
    run(c, "INSERT INTO hr.parent (a) VALUES (1)\nINSERT INTO dbo.child (parent) VALUES (1)").await;
    run(c, "DISABLE TRIGGER ALL ON dbo.self\nGO\nINSERT INTO dbo.self VALUES (1, 1)\nGO\nENABLE TRIGGER ALL ON dbo.self").await;
    let switches = "SELECT CONCAT((SELECT COUNT(*) FROM sys.foreign_keys WHERE is_disabled = 0 AND is_not_trusted = 0), '/', \
         (SELECT COUNT(*) FROM sys.foreign_keys WHERE is_disabled = 1), '/', \
         (SELECT COUNT(*) FROM sys.triggers WHERE is_disabled = 1))";
    let before = value(c, switches).await;
    for st in scripts::truncate_database_sql(d, db, &[]) {
        run(c, &st).await;
    }
    assert_eq!(value(c, switches).await, before);
    let rows = "SELECT CONCAT((SELECT COUNT(*) FROM hr.parent), (SELECT COUNT(*) FROM dbo.child), (SELECT COUNT(*) FROM dbo.self))";
    assert_eq!(value(c, rows).await, "000");
    run(c, "INSERT INTO hr.parent (a) VALUES (2)\nINSERT INTO dbo.child (parent) VALUES (1)").await;
    assert_eq!(value(c, "SELECT CONCAT(p.id, '/', c.id) FROM hr.parent p CROSS JOIN dbo.child c").await, "1/5");

    // Another session is in the database: the rename says so and gives up.
    let rename = scripts::rename_database_sql(d, db, renamed).unwrap();
    let mut other = session.dedicated(0).await.expect("connection");
    let out = script(&mut other, &rename, true).await;
    let error = out.iter().find_map(|o| o.error.clone()).expect("database in use");
    assert!(error.contains("in use"), "{error}");
    run(c, "USE [master]").await;
    run(&mut other, &rename).await;
    drop(other);

    let db = renamed;
    run(
        c,
        &format!(
            "USE [{db}]\nGO\nCREATE VIEW dbo.a_base WITH SCHEMABINDING AS SELECT id FROM hr.parent\nGO\n\
         CREATE VIEW dbo.b_top WITH SCHEMABINDING AS SELECT id FROM dbo.a_base"
        ),
    )
    .await;
    let mut meta = session.conn().await.expect("connection");
    let objects = meta.list_objects(db).await.expect("objects");
    let mut chosen: Vec<(ObjectKind, String)> = objects.tables.iter().map(|t| (Table, t.name.clone())).collect();
    chosen.extend(objects.views.iter().map(|n| (View, n.clone())));
    chosen.extend(objects.functions.iter().map(|r| (Function, r.name.clone())));
    chosen.extend(objects.procedures.iter().map(|r| (Procedure, r.name.clone())));
    chosen.extend(objects.triggers.iter().map(|t| (Trigger, t.name.clone())));

    // A kept view bound to a chosen table: nothing is dropped.
    run(c, &format!("USE [{db}]\nGO\nCREATE VIEW dbo.keeps WITH SCHEMABINDING AS SELECT parent FROM dbo.child")).await;
    assert!(scripts::drop_objects(&mut meta, db, &chosen).await.is_err());
    let now = meta.list_objects(db).await.expect("objects");
    assert_eq!((now.tables.len(), now.views.len()), (objects.tables.len(), objects.views.len() + 1));
    assert_eq!(value(c, "SELECT COUNT(*) FROM sys.foreign_keys").await, "2");
    run(c, "DROP VIEW dbo.keeps").await;
    scripts::drop_objects(&mut meta, db, &chosen).await.expect("empty");
    let left = meta.list_objects(db).await.expect("objects");
    assert!(left.tables.is_empty() && left.views.is_empty() && left.functions.is_empty() && left.procedures.is_empty());
}
