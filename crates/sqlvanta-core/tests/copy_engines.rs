//! Copying a database or tables between two connections of PostgreSQL, SQL
//! Server or SQLite: the copy is compared with the source, structure and rows.
//!
//! PostgreSQL and SQL Server need `SQLVANTA_TEST_POSTGRES_URL` /
//! `SQLVANTA_TEST_MSSQL_URL`; only databases named `sv_copytest_*` are
//! created, and dropped again.

use std::panic::AssertUnwindSafe;

use futures_util::FutureExt;
use sqlvanta_core::backup::DumpObject;
use sqlvanta_core::compare::compare_databases;
use sqlvanta_core::compare::data::{Range, TablePlan, TableSpec};
use sqlvanta_core::compare::schema::SchemaCompareOptions;
use sqlvanta_core::copy::{copy_session, CopyOptions, CopyStats};
use sqlvanta_core::db::meta::ObjectKind;
use sqlvanta_core::db::{CancelToken, ExecOptions};
use sqlvanta_core::engine::{Connection, Session};
use sqlvanta_core::profile::{ConnectionProfile, EngineKind};

async fn run(c: &mut Connection, sql: &str) {
    let out = c.execute_script(sql, &ExecOptions::default(), &CancelToken::new(), |_, _| {}).await;
    for o in &out {
        assert!(o.ok(), "statement failed: {}\n{}", o.error.clone().unwrap_or_default(), o.sql);
    }
}

/// The first value of a query, as text.
async fn scalar(c: &mut Connection, sql: &str) -> String {
    let out = c.execute_script(sql, &ExecOptions::default(), &CancelToken::new(), |_, _| {}).await;
    let o = &out[out.len() - 1];
    assert!(o.ok(), "query failed: {:?}\n{sql}", o.error);
    o.result_sets[0].rows.first().map(|r| r[0].display().to_string()).unwrap_or_default()
}

async fn try_copy(s: &Session, a: &str, t: &Session, b: &str, opts: &CopyOptions) -> sqlvanta_core::Result<CopyStats> {
    copy_session(s, a, t, b, opts, &mut |_| {}, &CancelToken::new()).await
}

async fn copy(s: &Session, a: &str, t: &Session, b: &str, opts: &CopyOptions) -> CopyStats {
    let stats = try_copy(s, a, t, b, opts).await.expect("copy");
    assert!(stats.ok() && !stats.rolled_back, "{:#?}", stats.failed);
    stats
}

async fn assert_same_structure(s: &Session, a: &str, t: &Session, b: &str) {
    let diff = compare_databases(s, a, t, b, &SchemaCompareOptions::default()).await.expect("compare");
    assert!(diff.is_identical(), "structure differs:\n{}", diff.sync_script(true));
}

/// The data comparison finds every row equal.
async fn assert_same_rows(s: &Session, a: &str, t: &Session, b: &str, tables: &[&str]) {
    let (mut from, mut to) = (s.conn().await.expect("source"), t.conn().await.expect("target"));
    for table in tables {
        let spec = TableSpec { table: table.to_string(), ..Default::default() };
        let plan = TablePlan::load(&mut from, a, &mut to, b, &spec).await.expect("plan");
        let chunk = plan.chunk(&mut from, &mut to, &Range::default(), false, false).await.expect("compare rows");
        assert!(chunk.rows.is_empty(), "{table}: {:#?}", chunk.rows);
        assert_eq!(chunk.source_rows, chunk.target_rows, "{table}");
    }
}

fn only(tables: &[&str]) -> Option<Vec<DumpObject>> {
    Some(tables.iter().map(|t| DumpObject { kind: ObjectKind::Table, name: t.to_string() }).collect())
}

fn server(var: &str, engine: EngineKind) -> Option<(ConnectionProfile, Option<String>)> {
    let Some(url) = std::env::var(var).ok().filter(|u| !u.is_empty()) else {
        println!("{var} not set: skipping");
        return None;
    };
    let (profile, password) = ConnectionProfile::from_url("copy-test", &url).expect("valid URL");
    assert_eq!(profile.engine, engine);
    Some((profile, password))
}

// ---------------------------------------------------------------- PostgreSQL

const PG_SOURCE: &str = r#"
CREATE SCHEMA app;
SET search_path = app;
CREATE TYPE mood AS ENUM ('sad', 'it''s ok');
CREATE SEQUENCE ticket START 100 INCREMENT 5;
CREATE TABLE "Odd ""Parent" (
    id integer GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    "Na me" text NOT NULL DEFAULT 'none',
    amount numeric(38,10) CHECK (amount IS NULL OR amount > -1e20),
    born date,
    seen timestamptz,
    raw bytea,
    mood mood,
    child_id integer
);
CREATE TABLE child (
    id serial PRIMARY KEY,
    parent_id integer REFERENCES "Odd ""Parent",
    boss_id integer REFERENCES child,
    ticket integer DEFAULT nextval('ticket'),
    UNIQUE (parent_id, id)
);
ALTER TABLE "Odd ""Parent" ADD CONSTRAINT favourite FOREIGN KEY (child_id) REFERENCES child;
CREATE INDEX "idx na me" ON "Odd ""Parent" (lower("Na me")) WHERE born IS NOT NULL;
CREATE TABLE log (id serial PRIMARY KEY, what text NOT NULL);
CREATE FUNCTION note() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO log (what) VALUES ('child'); RETURN NEW; END $$;
INSERT INTO "Odd ""Parent" ("Na me", amount, born, seen, raw, mood) VALUES
    ('Zoë — 中文 😀 '' \ ;', 1234567890123456789012345678.0123456789, '0001-01-01', '2026-01-02 03:04:05.123456+05:30',
     '\x0027ff0a', 'it''s ok'),
    (E'two\nlines', -0.0000000001, '9999-12-31', NULL, '\x', 'sad'),
    ('', NULL, NULL, NULL, NULL, NULL);
SELECT setval(pg_get_serial_sequence('app."Odd ""Parent"', 'id'), 40);
INSERT INTO "Odd ""Parent" ("Na me") VALUES ('after a gap');
INSERT INTO child (parent_id) VALUES (1), (2), (NULL);
UPDATE child SET boss_id = 1 WHERE id > 1;
UPDATE "Odd ""Parent" SET child_id = 1 WHERE id = 1;
CREATE TRIGGER child_noted AFTER INSERT ON child FOR EACH ROW EXECUTE FUNCTION note();
CREATE VIEW names AS SELECT id, "Na me" FROM "Odd ""Parent";
"#;

const PG_TABLES: [&str; 3] = ["Odd \"Parent", "child", "log"];

#[tokio::test]
async fn postgres_copy() {
    let Some((profile, password)) = server("SQLVANTA_TEST_POSTGRES_URL", EngineKind::Postgres) else { return };
    let admin = Session::connect(profile.clone(), password.as_deref()).await.expect("connect");
    let mut c = admin.conn().await.expect("admin");
    let names = ["sv_copytest_a", "sv_copytest_b"];
    for db in names {
        run(&mut c, &format!("DROP DATABASE IF EXISTS {db} WITH (FORCE)")).await;
        run(&mut c, &format!("CREATE DATABASE {db} TEMPLATE template0 ENCODING 'UTF8'")).await;
    }
    let result = AssertUnwindSafe(postgres_body(&profile, password.as_deref())).catch_unwind().await;
    for db in names {
        run(&mut c, &format!("DROP DATABASE IF EXISTS {db} WITH (FORCE)")).await;
    }
    result.unwrap_or_else(|e| std::panic::resume_unwind(e));
}

async fn postgres_body(profile: &ConnectionProfile, password: Option<&str>) {
    let open = |db: &str| {
        let mut p = profile.clone();
        p.database = db.to_string();
        Session::connect(p, password)
    };
    let source = open("sv_copytest_a").await.expect("source");
    let target = open("sv_copytest_b").await.expect("target");
    let mut from = source.conn().await.expect("source");
    let mut to = target.conn().await.expect("target");
    run(&mut from, PG_SOURCE).await;
    let all = CopyOptions::default();

    let stats = copy(&source, "app", &target, "Copy of app", &all).await;
    assert_eq!((stats.tables, stats.views, stats.triggers), (3, 1, 1), "{:?}", stats.warnings);
    assert_same_structure(&source, "app", &target, "Copy of app").await;
    assert_same_rows(&source, "app", &target, "Copy of app", &PG_TABLES).await;
    // The trigger did not fire for the copied rows, and fires afterwards.
    run(&mut to, "SET search_path = \"Copy of app\"").await;
    assert_eq!(scalar(&mut to, "SELECT count(*) FROM log").await, "0");
    assert_eq!(scalar(&mut to, "INSERT INTO child (parent_id) VALUES (1) RETURNING id || ':' || ticket").await, "4:115");
    assert_eq!(scalar(&mut to, "INSERT INTO \"Odd \"\"Parent\" DEFAULT VALUES RETURNING id").await, "42");
    assert_eq!(scalar(&mut to, "SELECT count(*) FROM log").await, "1");

    // Nothing is replaced unless asked for.
    let refused = try_copy(&source, "app", &target, "Copy of app", &all).await.expect_err("clash");
    assert!(refused.to_string().contains("has these already"), "{refused}");
    let drop = CopyOptions { drop_if_exists: true, ..all.clone() };
    copy(&source, "app", &target, "Copy of app", &drop).await;
    assert_same_rows(&source, "app", &target, "Copy of app", &PG_TABLES).await;

    // A failure changes nothing: a key from outside holds the parent table.
    run(&mut to, "CREATE TABLE \"Copy of app\".keeper (p integer REFERENCES \"Copy of app\".\"Odd \"\"Parent\")").await;
    run(&mut to, "INSERT INTO \"Copy of app\".log (what) VALUES ('mine')").await;
    let stats = try_copy(&source, "app", &target, "Copy of app", &drop).await.expect("copy");
    assert!(stats.rolled_back && stats.aborted && !stats.failed.is_empty(), "{stats:?}");
    assert_eq!(scalar(&mut to, "SELECT what FROM \"Copy of app\".log").await, "mine");

    // Structure only, into a schema of the same database.
    let empty = CopyOptions { data: false, ..all.clone() };
    copy(&source, "app", &source, "app_empty", &empty).await;
    assert_same_structure(&source, "app", &source, "app_empty").await;
    assert_eq!(scalar(&mut from, "SELECT count(*) FROM app_empty.child").await, "0");

    // Chosen tables bring their triggers, the triggers' functions, sequences
    // and types.
    let with = CopyOptions { objects: only(&PG_TABLES), ..all.clone() };
    let stats = copy(&source, "app", &target, "some", &with).await;
    assert_eq!((stats.tables, stats.views, stats.routines, stats.triggers), (3, 0, 1, 1), "{:?}", stats.warnings);
    assert_same_rows(&source, "app", &target, "some", &PG_TABLES).await;

    let onto = try_copy(&source, "app", &open("sv_copytest_a").await.expect("again"), "app", &drop).await;
    assert!(onto.expect_err("itself").to_string().contains("same database"));
    let mut locked = profile.clone();
    locked.database = "sv_copytest_b".into();
    locked.read_only = true;
    let locked = Session::connect(locked, password).await.expect("read only");
    let refused = try_copy(&source, "app", &locked, "never", &all).await.expect_err("read only");
    assert!(refused.to_string().contains("read-only"), "{refused}");
}

// ---------------------------------------------------------------- SQL Server

const MS_SOURCE: &str = r#"
CREATE TABLE [Odd ]]Parent] (
    id int IDENTITY(10,5) PRIMARY KEY,
    [Na me] nvarchar(100) NOT NULL DEFAULT N'none',
    amount decimal(38,10) CHECK (amount > -1000),
    born date,
    seen datetimeoffset,
    exact datetime2,
    raw varbinary(max),
    price money,
    doubled AS amount * 2,
    child_id int NULL
);
GO
CREATE TABLE child (id int IDENTITY PRIMARY KEY, parent_id int REFERENCES [Odd ]]Parent], boss_id int REFERENCES child);
GO
ALTER TABLE [Odd ]]Parent] ADD CONSTRAINT favourite FOREIGN KEY (child_id) REFERENCES child (id);
CREATE INDEX [idx na me] ON [Odd ]]Parent] ([Na me]) WHERE born IS NOT NULL;
CREATE TABLE log (id int IDENTITY PRIMARY KEY, what nvarchar(20) NOT NULL);
INSERT INTO [Odd ]]Parent] ([Na me], amount, born, seen, exact, raw, price) VALUES
    (N'Zoë — 中文 😀 '' \ ;', 1234567890123456789012345678.0123456789, '0001-01-01', '2026-01-02 03:04:05.1234567 +05:30',
     '9999-12-31 23:59:59.9999999', 0x0027FF0A, -922337203685477.5808),
    (N'two
GO
lines', -0.0000000001, '9999-12-31', NULL, NULL, 0x, 0.0001),
    (N'', NULL, NULL, NULL, NULL, NULL, NULL);
INSERT INTO child (parent_id) VALUES (10), (15), (NULL);
UPDATE child SET boss_id = 1 WHERE id > 1;
UPDATE [Odd ]]Parent] SET child_id = 1 WHERE id = 10;
GO
CREATE TRIGGER child_noted ON child AFTER INSERT AS INSERT INTO log (what) VALUES (N'child');
GO
CREATE VIEW names AS SELECT id, [Na me] FROM dbo.[Odd ]]Parent];
GO
CREATE FUNCTION twice(@x int) RETURNS int AS BEGIN RETURN @x * 2 END;
GO
CREATE PROCEDURE how_many AS SELECT COUNT(*) FROM dbo.child;
"#;

const MS_TABLES: [&str; 3] = ["Odd ]Parent", "child", "log"];

#[tokio::test]
async fn sql_server_copy() {
    let Some((profile, password)) = server("SQLVANTA_TEST_MSSQL_URL", EngineKind::SqlServer) else { return };
    let session = Session::connect(profile, password.as_deref()).await.expect("connect");
    let mut c = session.conn().await.expect("admin");
    let names = ["sv_copytest_a", "sv_copytest_b", "sv_copytest_c"];
    let drop_all = names
        .map(|n| {
            format!("IF DB_ID('{n}') IS NOT NULL BEGIN ALTER DATABASE {n} SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE {n} END")
        })
        .join("\nGO\n");
    run(&mut c, &drop_all).await;
    run(&mut c, "CREATE DATABASE sv_copytest_a").await;
    let result = AssertUnwindSafe(sql_server_body(&session)).catch_unwind().await;
    run(&mut c, &format!("USE master\nGO\n{drop_all}")).await;
    result.unwrap_or_else(|e| std::panic::resume_unwind(e));
}

async fn sql_server_body(session: &Session) {
    let (a, b, empty_db) = ("sv_copytest_a", "sv_copytest_b", "sv_copytest_c");
    let mut c = session.conn().await.expect("conn");
    run(&mut c, &format!("USE {a}\nGO\n{MS_SOURCE}")).await;
    let all = CopyOptions::default();

    let stats = copy(session, a, session, b, &all).await;
    assert_eq!((stats.tables, stats.views, stats.routines, stats.triggers), (3, 1, 2, 1), "{:?}", stats.warnings);
    assert_same_structure(session, a, session, b).await;
    assert_same_rows(session, a, session, b, &MS_TABLES).await;
    run(&mut c, &format!("USE {b}")).await;
    assert_eq!(scalar(&mut c, "SELECT COUNT(*) FROM log").await, "0");
    assert_eq!(scalar(&mut c, "INSERT INTO child (parent_id) VALUES (10); SELECT SCOPE_IDENTITY()").await, "4");
    let drop = CopyOptions { drop_if_exists: true, ..all.clone() };
    let refused = try_copy(session, a, session, b, &all).await.expect_err("clash");
    assert!(refused.to_string().contains("has these already"), "{refused}");
    copy(session, a, session, b, &drop).await;
    assert_same_rows(session, a, session, b, &MS_TABLES).await;
    assert_eq!(scalar(&mut c, "INSERT INTO [Odd ]]Parent] DEFAULT VALUES; SELECT SCOPE_IDENTITY()").await, "25");

    // A failure changes nothing: a key from outside holds the parent table.
    run(&mut c, "CREATE TABLE keeper (p int REFERENCES [Odd ]]Parent]); INSERT INTO log (what) VALUES (N'mine')").await;
    let stats = try_copy(session, a, session, b, &drop).await.expect("copy");
    assert!(stats.rolled_back && !stats.failed.is_empty(), "{stats:?}");
    assert_eq!(scalar(&mut c, "SELECT what FROM log").await, "mine");

    let empty = CopyOptions { data: false, ..all.clone() };
    copy(session, a, session, empty_db, &empty).await;
    assert_same_structure(session, a, session, empty_db).await;
    assert_eq!(scalar(&mut c, &format!("SELECT COUNT(*) FROM {empty_db}.dbo.child")).await, "0");

    // Chosen tables bring their triggers.
    let chosen = CopyOptions { objects: only(&MS_TABLES), ..drop.clone() };
    run(&mut c, &format!("USE {b}\nGO\nDROP TABLE keeper")).await;
    let stats = copy(session, a, session, b, &chosen).await;
    assert_eq!((stats.tables, stats.views, stats.triggers), (3, 0, 1), "{:?}", stats.warnings);
    assert_same_rows(session, a, session, b, &MS_TABLES).await;

    let onto = try_copy(session, a, session, &a.to_uppercase(), &drop).await;
    assert!(onto.expect_err("itself").to_string().contains("same database"));
}

// ---------------------------------------------------------------- SQLite

const LITE_SOURCE: &str = r#"
CREATE TABLE "Odd ""Parent" (id integer PRIMARY KEY AUTOINCREMENT, "Na me" text NOT NULL DEFAULT 'none',
    amount numeric CHECK (amount IS NULL OR amount > -1000), born date, raw blob, child_id integer REFERENCES child(id));
CREATE TABLE child (id integer PRIMARY KEY, parent_id integer REFERENCES "Odd ""Parent"(id), boss_id integer REFERENCES child(id));
CREATE TABLE log (id integer PRIMARY KEY, what text NOT NULL);
CREATE INDEX "idx na me" ON "Odd ""Parent" ("Na me") WHERE born IS NOT NULL;
INSERT INTO "Odd ""Parent" (id, "Na me", amount, born, raw) VALUES
    (1, 'Zoë — 中文 😀 '' \ ;', 12345.6789, '0001-01-01', x'0027ff0a'), (2, 'two
lines', 9223372036854775807, NULL, x''), (40, '', NULL, NULL, NULL);
DELETE FROM "Odd ""Parent" WHERE id = 40;
INSERT INTO child VALUES (1, 1, NULL), (2, 2, 1);
UPDATE "Odd ""Parent" SET child_id = 1 WHERE id = 1;
CREATE TRIGGER child_noted AFTER INSERT ON child BEGIN INSERT INTO log (what) VALUES ('child'); END;
CREATE VIEW names AS SELECT id, "Na me" FROM "Odd ""Parent";
"#;

#[tokio::test]
async fn sqlite_copy() {
    let dir = tempfile::tempdir().expect("temp dir");
    let open = |name: &str, read_only: bool| {
        let path = dir.path().join(name);
        std::fs::OpenOptions::new().create(true).append(true).open(&path).expect("file");
        let mut p = ConnectionProfile { engine: EngineKind::Sqlite, host: path.display().to_string(), ..Default::default() };
        p.read_only = read_only;
        Session::connect(p, None)
    };
    let source = open("a.db", false).await.expect("source");
    let target = open("b.db", false).await.expect("target");
    run(&mut source.conn().await.expect("conn"), LITE_SOURCE).await;
    let all = CopyOptions::default();
    let tables = ["Odd \"Parent", "child", "log"];

    let stats = copy(&source, "main", &target, "main", &all).await;
    assert_eq!((stats.tables, stats.views, stats.triggers), (3, 1, 1));
    assert_same_structure(&source, "main", &target, "main").await;
    assert_same_rows(&source, "main", &target, "main", &tables).await;
    let mut to = target.conn().await.expect("conn");
    assert_eq!(scalar(&mut to, "SELECT count(*) FROM log").await, "0");
    let next = "INSERT INTO \"Odd \"\"Parent\" (\"Na me\") VALUES ('n') RETURNING id";
    assert_eq!(scalar(&mut to, next).await, "41");

    let refused = try_copy(&source, "main", &target, "main", &all).await.expect_err("clash");
    assert!(refused.to_string().contains("has these already"), "{refused}");
    let drop = CopyOptions { drop_if_exists: true, ..all.clone() };
    copy(&source, "main", &target, "main", &drop).await;
    assert_same_rows(&source, "main", &target, "main", &tables).await;

    // An index of the same name on another table makes the copy fail.
    let third = open("c.db", false).await.expect("third");
    let mut c = third.conn().await.expect("conn");
    run(&mut c, "CREATE TABLE mine (x integer); CREATE INDEX \"idx na me\" ON mine (x)").await;
    let stats = try_copy(&source, "main", &third, "main", &all).await.expect("copy");
    assert!(stats.rolled_back && !stats.failed.is_empty(), "{stats:?}");
    assert_eq!(scalar(&mut c, "SELECT count(*) FROM sqlite_master WHERE type = 'table'").await, "1");

    let cancel = CancelToken::new();
    cancel.cancel();
    let stats = copy_session(&source, "main", &third, "main", &all, &mut |_| {}, &cancel).await.expect("cancelled");
    assert!(stats.cancelled, "{stats:?}");
    assert_eq!(scalar(&mut c, "SELECT count(*) FROM sqlite_master WHERE type = 'table'").await, "1");

    // Without "abort on error" the rest is copied and the failure listed.
    let on = CopyOptions { abort_on_error: false, ..all.clone() };
    let stats = try_copy(&source, "main", &third, "main", &on).await.expect("copy");
    assert!(!stats.rolled_back && stats.failed.len() == 1, "{stats:?}");
    assert_eq!(scalar(&mut c, "SELECT count(*) FROM child").await, "2");

    let again = open("a.db", false).await.expect("again");
    let onto = try_copy(&source, "main", &again, "main", &drop).await;
    assert!(onto.expect_err("itself").to_string().contains("same database"));
    let locked = open("b.db", true).await.expect("read only");
    let refused = try_copy(&source, "main", &locked, "main", &drop).await.expect_err("read only");
    assert!(refused.to_string().contains("read-only"), "{refused}");
}
