//! Object browser operations against real servers: templates, duplicate,
//! rename, empty, table options, diagnostics, the schema optimizer and
//! documentation.
//!
//! Set `SQLVANTA_TEST_MYSQL_URL`, `SQLVANTA_TEST_MARIADB_URL`,
//! `SQLVANTA_TEST_POSTGRES_URL` and/or `SQLVANTA_TEST_MSSQL_URL`; tests are
//! skipped when unset. Each test works in its own `sv_o_*` database or
//! tables and drops them.

use std::sync::atomic::{AtomicU32, Ordering};

use sqlvanta_core::db::meta::ObjectKind;
use sqlvanta_core::db::ops::{self, Diagnostic, DuplicateOptions, EventSchedule};
use sqlvanta_core::db::{optimize, CancelToken, ExecOptions};
use sqlvanta_core::engine::{Connection, Dialect, Session};
use sqlvanta_core::io::schema_doc::schema_html;
use sqlvanta_core::profile::ConnectionProfile;

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn unique(tag: &str) -> String {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() % 100_000_000;
    format!("sv_o_{tag}_{t}_{n}_{}", std::process::id() % 1000)
}

async fn connect(var: &str) -> Option<Session> {
    let url = std::env::var(var).ok().filter(|s| !s.trim().is_empty())?;
    let (profile, password) = ConnectionProfile::from_url("test", &url).expect("valid test url");
    Some(Session::connect(profile, password.as_deref()).await.expect("connect"))
}

/// Run a script, returning the first error.
async fn script(c: &mut Connection, sql: &str) -> Result<(), String> {
    let out = c.execute_script(sql, &ExecOptions::default(), &CancelToken::new(), |_, _| {}).await;
    out.into_iter().find_map(|o| o.error).map_or(Ok(()), Err)
}

async fn run(c: &mut Connection, sql: &str) {
    script(c, sql).await.unwrap_or_else(|e| panic!("{sql}\n=> {e}"));
}

async fn run_all(c: &mut Connection, statements: &[String]) {
    for s in statements {
        run(c, s).await;
    }
}

async fn scalar(c: &mut Connection, sql: &str) -> String {
    let out = c.execute_script(sql, &ExecOptions::default(), &CancelToken::new(), |_, _| {}).await;
    let o = &out[0];
    assert!(o.error.is_none(), "{sql}: {:?}", o.error);
    o.result_sets[0].rows.first().and_then(|r| r[0].as_text()).unwrap_or_default()
}

async fn names(c: &mut Connection, db: &str, kind: ObjectKind) -> Vec<String> {
    let o = c.list_objects(db).await.unwrap();
    match kind {
        ObjectKind::Table => o.tables.into_iter().map(|t| t.name).collect(),
        ObjectKind::View => o.views,
        ObjectKind::Procedure => o.procedures.into_iter().map(|r| r.name).collect(),
        ObjectKind::Function => o.functions.into_iter().map(|r| r.name).collect(),
        ObjectKind::Trigger => o.triggers.into_iter().map(|t| t.name).collect(),
        ObjectKind::Event => o.events.into_iter().map(|e| e.name).collect(),
        other => panic!("MySQL has no {}", other.plural()),
    }
}

/// A database with two related tables and one object of each kind.
async fn fixture(c: &mut Connection, db: &str) {
    run(c, &format!("CREATE DATABASE `{db}` DEFAULT CHARACTER SET utf8mb4")).await;
    run(c, &format!("USE `{db}`")).await;
    run(
        c,
        "CREATE TABLE parent (id INT NOT NULL AUTO_INCREMENT PRIMARY KEY, code VARCHAR(100) NOT NULL, big BIGINT NULL, \
         price DECIMAL(12,4) NULL, at DATETIME NULL, twice INT GENERATED ALWAYS AS (LENGTH(code)) STORED, \
         UNIQUE KEY uq_code (code), KEY k_big (big)) ENGINE=InnoDB;
         CREATE TABLE child (id INT NOT NULL PRIMARY KEY, parent_id INT NOT NULL, \
         CONSTRAINT fk_c FOREIGN KEY (parent_id) REFERENCES parent (id)) ENGINE=InnoDB;
         INSERT INTO parent (code, big, price, at) VALUES ('ab', 1, 1.5, '2024-01-01'), ('cd', 200, 12.25, '2024-02-01');
         INSERT INTO child VALUES (1, 1);
         CREATE TRIGGER trg BEFORE INSERT ON parent FOR EACH ROW SET NEW.big = COALESCE(NEW.big, 7);",
    )
    .await;
}

async fn drop_db(c: &mut Connection, db: &str) {
    let _ = script(c, &format!("DROP DATABASE IF EXISTS `{db}`")).await;
}

/// Each template runs as written, and a failed replacement keeps the old
/// definition.
async fn templates_and_safe_replace(var: &str) {
    let Some(s) = connect(var).await else { return };
    let mut c = s.dedicated(0).await.unwrap();
    let db = unique("tpl");
    fixture(&mut c, &db).await;
    run(&mut c, &ops::view_template(&db, "v")).await;
    run(&mut c, &ops::routine_template(ObjectKind::Procedure, &db, "p")).await;
    run(&mut c, &ops::routine_template(ObjectKind::Function, &db, "f")).await;
    for (i, e) in ops::TRIGGER_EVENTS.iter().enumerate() {
        run(&mut c, &ops::trigger_template(&db, &format!("t{i}"), "child", "AFTER", e).unwrap()).await;
    }
    let repeat = EventSchedule { ends: "2038-01-01 00:00:00".into(), ..Default::default() };
    run(&mut c, &ops::event_template(&db, "ev", &repeat).unwrap()).await;
    let once = EventSchedule { once: true, ..Default::default() };
    run(&mut c, &ops::event_template(&db, "ev1", &once).unwrap()).await;
    assert_eq!(names(&mut c, &db, ObjectKind::Procedure).await, ["p"]);
    assert_eq!(names(&mut c, &db, ObjectKind::Function).await, ["f"]);

    for (kind, name, broken) in [
        (ObjectKind::Procedure, "p", "CREATE PROCEDURE `p`() BEGIN SELEC 1; END"),
        (ObjectKind::Function, "f", "CREATE FUNCTION `f`() RETURNS INT RETURN (1"),
        (ObjectKind::Trigger, "trg", "CREATE TRIGGER `trg` BEFORE INSERT ON no_such_table FOR EACH ROW SET @a = 1"),
        (ObjectKind::Event, "ev", "CREATE EVENT `ev` ON SCHEDULE EVERY 0 DAY DO SELECT 1"),
    ] {
        let edit = format!("DROP {} IF EXISTS `{db}`.`{name}`;\nDELIMITER $$\n{broken}$$\nDELIMITER ;", kind.keyword());
        let err = script(&mut c, &edit).await.expect_err("broken definition");
        assert!(err.contains("previous definition was restored"), "{kind:?}: {err}");
        assert!(names(&mut c, &db, kind).await.iter().any(|n| n == name), "{kind:?} is gone");
    }

    // Renames.
    let m = c.as_mysql().unwrap();
    ops::rename_trigger(m, &db, "trg", "trg_new").await.unwrap();
    run(&mut c, &ops::rename_event_sql(&db, "ev", "ev_new").unwrap()).await;
    run(&mut c, &sqlvanta_core::db::admin::rename_table_sql(&db, "v", "v_new").unwrap()).await;
    assert!(names(&mut c, &db, ObjectKind::Trigger).await.contains(&"trg_new".to_string()));
    assert!(names(&mut c, &db, ObjectKind::Event).await.contains(&"ev_new".to_string()));
    assert_eq!(names(&mut c, &db, ObjectKind::View).await, ["v_new"]);
    // A rename that cannot work leaves the trigger in place.
    let m = c.as_mysql().unwrap();
    assert!(ops::rename_trigger(m, &db, "trg_new", "t0").await.is_err());
    assert!(names(&mut c, &db, ObjectKind::Trigger).await.contains(&"trg_new".to_string()));
    drop_db(&mut c, &db).await;
}

async fn duplicate_truncate_empty(var: &str) {
    let Some(s) = connect(var).await else { return };
    let mut c = s.dedicated(0).await.unwrap();
    let db = unique("dup");
    fixture(&mut c, &db).await;

    let all = DuplicateOptions { columns: None, indexes: None, triggers: true, data: true };
    ops::duplicate_table(c.as_mysql().unwrap(), &db, "parent", "p_all", &all).await.unwrap();
    assert_eq!(scalar(&mut c, &format!("SELECT COUNT(*) FROM `{db}`.p_all")).await, "2");
    assert_eq!(c.indexes(&db, "p_all").await.unwrap().len(), 3);
    run(&mut c, &format!("INSERT INTO `{db}`.p_all (code) VALUES ('zz')")).await;
    // The copied trigger works on the copy.
    assert_eq!(scalar(&mut c, &format!("SELECT big FROM `{db}`.p_all WHERE code = 'zz'")).await, "7");

    let some = DuplicateOptions {
        columns: Some(vec!["code".into(), "price".into()]),
        indexes: Some(vec!["uq_code".into(), "k_big".into(), "PRIMARY".into()]),
        triggers: false,
        data: true,
    };
    ops::duplicate_table(c.as_mysql().unwrap(), &db, "parent", "p_some", &some).await.unwrap();
    let cols: Vec<String> = c.columns(&db, "p_some").await.unwrap().into_iter().map(|c| c.name).collect();
    assert_eq!(cols, ["code", "price"]);
    let idx: Vec<String> = c.indexes(&db, "p_some").await.unwrap().into_iter().map(|i| i.name).collect();
    assert_eq!(idx, ["uq_code"]);

    let tables = names(&mut c, &db, ObjectKind::Table).await;
    run_all(&mut c, &ops::truncate_database_sql(&db, &tables)).await;
    assert_eq!(scalar(&mut c, &format!("SELECT COUNT(*) FROM `{db}`.parent")).await, "0");
    assert_eq!(names(&mut c, &db, ObjectKind::Table).await.len(), tables.len());

    let mut objects: Vec<(ObjectKind, String)> = tables.into_iter().map(|t| (ObjectKind::Table, t)).collect();
    objects.extend(names(&mut c, &db, ObjectKind::Trigger).await.into_iter().map(|t| (ObjectKind::Trigger, t)));
    run_all(&mut c, &ops::drop_objects_sql(&db, &objects)).await;
    assert!(names(&mut c, &db, ObjectKind::Table).await.is_empty());
    assert!(c.list_databases().await.unwrap().iter().any(|d| d.name == db));
    drop_db(&mut c, &db).await;
}

/// Designer round trips: advanced options, index visibility, column order,
/// dropping an indexed column, engine change.
async fn designer_changes(var: &str) {
    let Some(s) = connect(var).await else { return };
    let mut c = s.dedicated(0).await.unwrap();
    let db = unique("des");
    fixture(&mut c, &db).await;
    run(&mut c, &format!("CREATE TABLE `{db}`.plain (id INT) ENGINE=InnoDB")).await;
    run(&mut c, &ops::change_engine_sql(&db, "plain", "MyISAM").unwrap()).await;
    assert_eq!(c.table_design(&db, "plain").await.unwrap().engine, "MyISAM");

    let old = c.table_design(&db, "parent").await.unwrap();
    assert!(c.design_sql(&db, Some(&old), &old).unwrap().is_empty());
    let mut new = old.clone();
    new.options.auto_increment = "500".into();
    new.options.avg_row_length = "120".into();
    new.options.max_rows = "1000".into();
    new.options.min_rows = "10".into();
    new.options.row_format = "COMPACT".into();
    new.options.checksum = true;
    new.options.delay_key_write = true;
    new.options.invisible.insert("k_big".into());
    // Move `price` to the front and `code` to the end.
    let price = new.columns.remove(3);
    new.columns.insert(0, price);
    let code = new.columns.remove(2);
    new.columns.push(code);
    let order: Vec<String> = new.columns.iter().map(|c| c.name.clone()).collect();
    let sql = c.design_sql(&db, Some(&old), &new).unwrap();
    c.apply_ddl(&sql).await.unwrap_or_else(|e| panic!("{sql:?}\n=> {e}"));
    let after = c.table_design(&db, "parent").await.unwrap();
    assert_eq!(after.columns.iter().map(|c| c.name.clone()).collect::<Vec<_>>(), order);
    assert_eq!(after.options.auto_increment, "500");
    assert_eq!(after.options.row_format, "COMPACT");
    assert!(after.options.checksum && after.options.delay_key_write);
    assert_eq!((after.options.max_rows.as_str(), after.options.min_rows.as_str()), ("1000", "10"));
    assert_eq!(after.options.avg_row_length, "120");
    assert!(after.options.invisible.contains("k_big"), "{:?}", after.options);

    // Back to visible.
    let mut shown = after.clone();
    shown.options.invisible.clear();
    let sql = c.design_sql(&db, Some(&after), &shown).unwrap();
    c.apply_ddl(&sql).await.unwrap_or_else(|e| panic!("{sql:?}\n=> {e}"));
    assert!(c.table_design(&db, "parent").await.unwrap().options.invisible.is_empty());

    // Dropping an indexed column drops the emptied index with it.
    let old = c.table_design(&db, "parent").await.unwrap();
    let mut new = old.clone();
    new.columns.retain(|c| c.name != "big");
    new.indexes.retain(|i| i.name != "k_big");
    run(&mut c, &format!("DROP TRIGGER `{db}`.trg")).await;
    let sql = c.design_sql(&db, Some(&old), &new).unwrap();
    c.apply_ddl(&sql).await.unwrap_or_else(|e| panic!("{sql:?}\n=> {e}"));
    assert_eq!(c.indexes(&db, "parent").await.unwrap().len(), 2);
    drop_db(&mut c, &db).await;
}

async fn diagnostics_optimizer_doc(var: &str) {
    let Some(s) = connect(var).await else { return };
    let mut c = s.dedicated(0).await.unwrap();
    let db = unique("diag");
    fixture(&mut c, &db).await;
    let tables = vec!["parent".to_string(), "child".to_string()];
    for op in Diagnostic::ALL {
        let options: Vec<&str> = match op {
            Diagnostic::Check => vec!["QUICK", "FAST", "CHANGED", "MEDIUM", "EXTENDED"],
            Diagnostic::Repair => vec!["QUICK", "EXTENDED"],
            _ => Vec::new(),
        };
        let rows = ops::run_diagnostic(c.as_mysql().unwrap(), &op.sql(&db, &tables, &options, true)).await.unwrap();
        assert!(rows.iter().any(|r| r.table.ends_with("parent")), "{op:?}: {rows:?}");
    }
    // Only items that do not disturb other tests.
    for item in ["PRIVILEGES", "USER_RESOURCES"] {
        run(&mut c, &ops::flush_sql(item, true).unwrap()).await;
    }

    let p = optimize::analyze(c.as_mysql().unwrap(), &db, "parent").await.unwrap();
    let get = |n: &str| p.iter().find(|p| p.column == n).unwrap().proposed.clone();
    assert_eq!(get("code"), "char(2)");
    assert_eq!(get("big"), "tinyint unsigned");
    assert_eq!(get("price"), "decimal(4,2)");
    assert_eq!(get("at"), "date");
    assert!(p.iter().find(|p| p.column == "at").unwrap().not_null);

    let html = schema_html(&mut c, &db, &tables).await.unwrap();
    for part in ["<h2>parent</h2>", "<h2>child</h2>", "uq_code", "fk_c", "page-break-after"] {
        assert!(html.contains(part), "{part} missing");
    }
    drop_db(&mut c, &db).await;
}

macro_rules! on_both {
    ($($name:ident / $maria:ident => $f:ident),*) => {$(
        #[tokio::test]
        async fn $name() {
            $f("SQLVANTA_TEST_MYSQL_URL").await;
        }
        #[tokio::test]
        async fn $maria() {
            $f("SQLVANTA_TEST_MARIADB_URL").await;
        }
    )*};
}

on_both!(
    mysql_templates / mariadb_templates => templates_and_safe_replace,
    mysql_duplicate / mariadb_duplicate => duplicate_truncate_empty,
    mysql_designer / mariadb_designer => designer_changes,
    mysql_diagnostics / mariadb_diagnostics => diagnostics_optimizer_doc
);

/// Duplicate and drop-an-indexed-column on PostgreSQL and SQL Server.
async fn other_engine(var: &str) {
    let Some(s) = connect(var).await else { return };
    let dialect = s.dialect();
    let mut c = s.dedicated(0).await.unwrap();
    let db = if dialect == Dialect::Postgres { "public" } else { "master" };
    let (from, to) = (unique("src"), unique("dst"));
    let t = dialect.qualified(db, &from);
    run(&mut c, &format!("CREATE TABLE {t} (id INT NOT NULL PRIMARY KEY, a INT NULL, b INT NULL)")).await;
    run(&mut c, &format!("CREATE INDEX ix_{from} ON {t} (a)")).await;
    run(&mut c, &format!("INSERT INTO {t} VALUES (1, 2, 3)")).await;
    run_all(&mut c, &ops::duplicate_other_sql(dialect, db, &from, &to, true).unwrap()).await;
    let copy = dialect.qualified(db, &to);
    assert_eq!(scalar(&mut c, &format!("SELECT COUNT(*) FROM {copy}")).await, "1");

    let old = c.table_design(db, &from).await.unwrap();
    let mut new = old.clone();
    new.columns.retain(|c| c.name != "a");
    new.indexes.retain(|i| !i.parts.iter().any(|p| p.column == "a"));
    let sql = c.design_sql(db, Some(&old), &new).unwrap();
    c.apply_ddl(&sql).await.unwrap_or_else(|e| panic!("{sql:?}\n=> {e}"));
    assert_eq!(c.columns(db, &from).await.unwrap().len(), 2);
    let html = schema_html(&mut c, db, std::slice::from_ref(&from)).await.unwrap();
    assert!(html.contains(&from));
    run(&mut c, &format!("DROP TABLE {t}")).await;
    run(&mut c, &format!("DROP TABLE {copy}")).await;
}

#[tokio::test]
async fn postgres_duplicate_and_drop_column() {
    other_engine("SQLVANTA_TEST_POSTGRES_URL").await;
}

#[tokio::test]
async fn mssql_duplicate_and_drop_column() {
    other_engine("SQLVANTA_TEST_MSSQL_URL").await;
}

#[tokio::test]
async fn sqlite_duplicate_and_drop_column() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("o.db");
    std::fs::File::create(&path).unwrap();
    let url = format!("sqlite://{}", path.display().to_string().replace('\\', "/"));
    let (profile, password) = ConnectionProfile::from_url("test", &url).unwrap();
    let s = Session::connect(profile, password.as_deref()).await.unwrap();
    let mut c = s.dedicated(0).await.unwrap();
    run(&mut c, "CREATE TABLE a (id INTEGER PRIMARY KEY, v TEXT); INSERT INTO a VALUES (1, 'x')").await;
    run_all(&mut c, &ops::duplicate_other_sql(Dialect::Sqlite, "main", "a", "b", false).unwrap()).await;
    assert_eq!(scalar(&mut c, "SELECT COUNT(*) FROM b").await, "0");
    let html = schema_html(&mut c, "main", &["a".to_string()]).await.unwrap();
    assert!(html.contains("<h2>a</h2>"));
}
