//! Integration tests for backup/restore, schema and data comparison and
//! import/export against real servers.
//!
//! Set `SQLVANTA_TEST_MYSQL_URL` and/or `SQLVANTA_TEST_MARIADB_URL`, e.g.
//! `mysql://root:PASSWORD@127.0.0.1:3316`. Tests are skipped when unset.
//! Every test creates databases named `sv_t_*` and drops them afterwards.

use std::io::Cursor;
use std::sync::atomic::{AtomicU32, Ordering};

use mysql_async::prelude::*;
use sqlvanta_core::backup::{self, DumpOptions, RestoreOptions};
use sqlvanta_core::compare::data::{DataApplyOptions, DataCompareOptions};
use sqlvanta_core::compare::schema::{DiffStatus, SchemaCompareOptions, SyncOptions};
use sqlvanta_core::compare::{compare_schemas, compare_table};
use sqlvanta_core::db::meta;
use sqlvanta_core::db::{CancelToken, Session};
use sqlvanta_core::engine::Connection;
use sqlvanta_core::io::export::{export_table, ExportFormat, ExportOptions};
use sqlvanta_core::io::import::{import_table, FileOptions, ImportFormat, ImportMode, ImportOptions, ImportReport, RowSource, TargetTable};
use sqlvanta_core::io::reader;
use sqlvanta_core::profile::ConnectionProfile;

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn unique(tag: &str) -> String {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() % 100_000_000;
    format!("sv_t_{tag}_{t}_{n}_{}", std::process::id() % 1000)
}

async fn connect(var: &str) -> Option<Session> {
    let url = std::env::var(var).ok().filter(|s| !s.trim().is_empty())?;
    let (profile, password) = ConnectionProfile::from_url("test", &url).expect("valid test url");
    Some(Session::connect(profile, password.as_deref()).await.expect("connect"))
}

async fn exec(s: &Session, sql: &str) {
    let mut c = s.conn().await.unwrap();
    c.query_drop(sql).await.unwrap_or_else(|e| panic!("{sql}\n=> {e}"));
}

async fn scalar(s: &Session, sql: &str) -> String {
    let mut c = s.conn().await.unwrap();
    let v: Option<Option<String>> = c.query_first(sql).await.unwrap_or_else(|e| panic!("{sql}\n=> {e}"));
    v.flatten().unwrap_or_default()
}

async fn drop_db(s: &Session, db: &str) {
    let mut c = s.conn().await.unwrap();
    let _ = c.query_drop(format!("DROP DATABASE IF EXISTS `{db}`")).await;
}

/// Creates the fixture database. `collation` is explicit so that the dump
/// can also be replayed on the other server type.
async fn fixture(s: &Session, db: &str) {
    exec(s, &format!("CREATE DATABASE `{db}` DEFAULT CHARACTER SET utf8mb4 COLLATE utf8mb4_general_ci")).await;
    let stmts = [
        "CREATE TABLE parent (id INT NOT NULL AUTO_INCREMENT PRIMARY KEY, name VARCHAR(100) NOT NULL, \
         note TEXT, created TIMESTAMP NULL DEFAULT NULL, price DECIMAL(10,2), ratio DOUBLE, \
         flag TINYINT(1) NOT NULL DEFAULT 0, UNIQUE KEY uq_name (name)) \
         ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_general_ci COMMENT='parents'",
        "CREATE TABLE child (id INT NOT NULL AUTO_INCREMENT PRIMARY KEY, parent_id INT NOT NULL, \
         qty INT NOT NULL DEFAULT 1, total INT GENERATED ALWAYS AS (qty * 2) STORED, \
         doc JSON NULL, blobby BLOB NULL, label VARCHAR(50) NULL, KEY idx_label (label), \
         CONSTRAINT fk_child_parent FOREIGN KEY (parent_id) REFERENCES parent (id) ON DELETE CASCADE) \
         ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_general_ci",
        "CREATE TABLE bulk (id INT NOT NULL PRIMARY KEY, v VARCHAR(40) NULL, big BIGINT UNSIGNED NOT NULL DEFAULT 0) \
         ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_general_ci",
        "INSERT INTO parent (name, note, created, price, ratio, flag) VALUES \
         ('Ünïcödé 日本語 😀', 'line1\nline2\ttab', '2024-02-29 12:34:56', 12.50, 1.5e-7, 1), \
         ('O''Brien \\\\ back\\\\slash \"dq\"', NULL, NULL, NULL, -2.25, 0), \
         ('empty', '', '2000-01-01 00:00:00', 0.00, 0, 0), \
         ('nul\\0byte', 'x', NULL, 99999999.99, 123456789.123456, 1)",
        "INSERT INTO child (parent_id, qty, doc, blobby, label) VALUES \
         (1, 3, '{\"a\": [1, 2, {\"b\": null}], \"s\": \"it''s\"}', UNHEX('00FF10800A0D27'), 'first'), \
         (1, 4, NULL, NULL, NULL), \
         (2, 5, '[]', UNHEX(''), 'it''s \\\\ \"q\"'), \
         (4, 6, 'null', UNHEX('DEADBEEF'), 'ü')",
        "CREATE VIEW v1 AS SELECT id, name FROM parent WHERE flag = 0",
        "CREATE VIEW v2 AS SELECT id FROM v1",
        "CREATE PROCEDURE p_count() SELECT COUNT(*) FROM parent",
        "CREATE FUNCTION f_double(x INT) RETURNS INT DETERMINISTIC RETURN x * 2",
        "CREATE TRIGGER trg_child_bi BEFORE INSERT ON child FOR EACH ROW SET NEW.label = COALESCE(NEW.label, 'auto')",
        "CREATE EVENT ev_cleanup ON SCHEDULE EVERY 1 DAY DISABLE DO DELETE FROM bulk WHERE id < 0",
    ];
    for st in stmts {
        // USE is per connection: run on a dedicated connection.
        let mut c = s.dedicated().await.unwrap();
        c.query_drop(format!("USE `{db}`")).await.unwrap();
        c.query_drop(st).await.unwrap_or_else(|e| panic!("{st}\n=> {e}"));
        let _ = c.disconnect().await;
    }
    // 1,200 bulk rows incl. the largest unsigned value.
    let mut values = Vec::new();
    for i in 1..=1200u32 {
        values.push(format!("({i}, 'row {i} \\\\ ''q''', {})", i as u64 * 1_000_003));
    }
    values.push("(5000, NULL, 18446744073709551615)".to_string());
    let mut c = s.dedicated().await.unwrap();
    c.query_drop(format!("INSERT INTO `{db}`.bulk (id, v, big) VALUES {}", values.join(","))).await.unwrap();
    let _ = c.disconnect().await;
}

async fn checksum(s: &Session, db: &str, t: &str) -> Option<u64> {
    let mut c = s.conn().await.unwrap();
    let row: Option<(String, Option<u64>)> = c.query_first(format!("CHECKSUM TABLE `{db}`.`{t}`")).await.unwrap();
    row.unwrap().1
}

async fn names(s: &Session, db: &str) -> Vec<String> {
    let mut c = s.conn().await.unwrap();
    let o = meta::list_objects(&mut c, db).await.unwrap();
    let mut v: Vec<String> = Vec::new();
    v.extend(o.tables.iter().map(|t| format!("table:{}", t.name)));
    v.extend(o.views.iter().map(|t| format!("view:{t}")));
    v.extend(o.procedures.iter().map(|t| format!("proc:{}", t.name)));
    v.extend(o.functions.iter().map(|t| format!("func:{}", t.name)));
    v.extend(o.triggers.iter().map(|t| format!("trigger:{}", t.name)));
    v.extend(o.events.iter().map(|t| format!("event:{}", t.name)));
    v.sort();
    v
}

async fn assert_same_data(a: &Session, adb: &str, b: &Session, bdb: &str, tables: &[&str]) {
    for t in tables {
        let d = compare_table(a, adb, b, bdb, t, &DataCompareOptions::default(), &CancelToken::new())
            .await
            .unwrap_or_else(|e| panic!("compare {t}: {e}"));
        assert!(d.is_identical(), "table {t} differs: +{} ~{} -{}", d.inserts, d.updates, d.deletes);
        assert_eq!(
            scalar(a, &format!("SELECT COUNT(*) FROM `{adb}`.`{t}`")).await,
            scalar(b, &format!("SELECT COUNT(*) FROM `{bdb}`.`{t}`")).await,
            "row count of {t}"
        );
    }
}

async fn dump_to_vec(s: &Session, opts: &DumpOptions) -> (Vec<u8>, backup::DumpStats) {
    let mut buf = Vec::new();
    let mut last = None;
    let stats = backup::dump(s, opts, &mut buf, &mut |p| last = Some(p), &CancelToken::new()).await.expect("dump");
    assert!(last.is_some(), "progress callback called");
    (buf, stats)
}

async fn restore_text(s: &Session, text: &str, target: Option<&str>) -> backup::RestoreStats {
    backup::restore(
        s,
        Cursor::new(text.as_bytes().to_vec()),
        RestoreOptions {
            target_database: target.map(str::to_string),
            continue_on_error: false,
            total_bytes: None,
            error_log: None,
            exact_schema: false,
        },
        &mut |_| {},
        &CancelToken::new(),
    )
    .await
    .expect("restore")
}

async fn backup_roundtrip(s: &Session, label: &str) {
    let src = unique("src");
    let dst = unique("dst");
    let gz = unique("gz");
    let result = backup_roundtrip_inner(s, label, &src, &dst, &gz).await;
    for d in [&src, &dst, &gz] {
        drop_db(s, d).await;
    }
    result
}

async fn backup_roundtrip_inner(s: &Session, label: &str, src: &str, dst: &str, gz: &str) {
    fixture(s, src).await;

    // ---- dump
    let (buf, stats) = dump_to_vec(s, &DumpOptions::for_database(src)).await;
    let text = String::from_utf8(buf).unwrap();
    assert_eq!(stats.tables, 3, "{label}");
    assert_eq!(stats.rows, 4 + 4 + 1201);
    assert_eq!((stats.views, stats.routines, stats.triggers, stats.events), (2, 2, 1, 1), "{label}: {:?}", stats.warnings);
    assert!(text.contains("DELIMITER ;;"), "{label}");
    assert!(!text.contains("DEFINER="), "{label}: definer not stripped");
    assert!(!text.contains(&format!("`{src}`.`")), "{label}: db qualifier left in views");
    assert!(text.contains("INSERT INTO `parent` (`id`, `name`"));
    assert!(!text.contains("`total`, `doc`"), "generated column must not be inserted");
    assert!(stats.bytes as usize == text.len());

    // ---- restore into a different database name
    let r = restore_text(s, &text, Some(dst)).await;
    assert!(r.ok(), "{label}: restore failures: {:?}", r.failed);
    assert!(r.skipped >= 2, "CREATE DATABASE and USE must be skipped");
    assert_eq!(names(s, src).await, names(s, dst).await, "{label}: object lists");
    assert_same_data(s, src, s, dst, &["parent", "child", "bulk"]).await;
    for t in ["parent", "child", "bulk"] {
        assert_eq!(checksum(s, src, t).await, checksum(s, dst, t).await, "{label}: CHECKSUM TABLE {t}");
    }
    // Spot checks: unicode, quotes, NUL, binary, unsigned, JSON, NULLs.
    assert_eq!(scalar(s, &format!("SELECT name FROM `{dst}`.parent WHERE id = 1")).await, "Ünïcödé 日本語 😀");
    assert_eq!(scalar(s, &format!("SELECT name FROM `{dst}`.parent WHERE id = 2")).await, "O'Brien \\ back\\slash \"dq\"");
    assert_eq!(scalar(s, &format!("SELECT HEX(name) LIKE '%00%' FROM `{dst}`.parent WHERE id = 4")).await, "1");
    assert_eq!(scalar(s, &format!("SELECT HEX(blobby) FROM `{dst}`.child WHERE id = 1")).await, "00FF10800A0D27");
    assert_eq!(scalar(s, &format!("SELECT HEX(blobby) FROM `{dst}`.child WHERE id = 3")).await, "");
    assert_eq!(scalar(s, &format!("SELECT total FROM `{dst}`.child WHERE id = 3")).await, "10");
    assert_eq!(scalar(s, &format!("SELECT big FROM `{dst}`.bulk WHERE id = 5000")).await, "18446744073709551615");
    assert_eq!(scalar(s, &format!("SELECT note IS NULL FROM `{dst}`.parent WHERE id = 2")).await, "1");
    assert_eq!(scalar(s, &format!("SELECT created FROM `{dst}`.parent WHERE id = 1")).await, "2024-02-29 12:34:56");
    // The trigger exists and fires on new rows only.
    assert_eq!(scalar(s, &format!("SELECT COUNT(*) FROM `{dst}`.child WHERE label IS NULL")).await, "1");
    // Routines work.
    assert_eq!(scalar(s, &format!("SELECT `{dst}`.f_double(21)")).await, "42");
    // AUTO_INCREMENT continues after the restored rows.
    exec(s, &format!("INSERT INTO `{dst}`.parent (name) VALUES ('after restore')")).await;
    assert_eq!(scalar(s, &format!("SELECT MAX(id) FROM `{dst}`.parent")).await, "5");

    // ---- table subset, structure only, gzip file
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(backup::backup_file_name("x", true));
    let mut o = DumpOptions::for_database(src);
    o.tables = Some(vec!["parent".into(), "child".into()]);
    o.gzip = true;
    o.create_database = false;
    o.routines = false;
    o.events = false;
    let st = backup::dump_to_file(s, &o, &path, &mut |_| {}, &CancelToken::new()).await.unwrap();
    assert_eq!((st.tables, st.rows, st.views, st.routines), (2, 8, 0, 0));
    assert_eq!(std::fs::read(&path).unwrap()[..2], [0x1f, 0x8b]);
    let rs = backup::restore_file(
        s,
        &path,
        RestoreOptions { target_database: Some(gz.to_string()), ..Default::default() },
        &mut |_| {},
        &CancelToken::new(),
    )
    .await
    .unwrap();
    assert!(rs.ok(), "{:?}", rs.failed);
    assert_eq!(scalar(s, &format!("SELECT COUNT(*) FROM `{gz}`.child")).await, "4");
    assert_eq!(names(s, gz).await, ["table:child", "table:parent", "trigger:trg_child_bi"]);

    // structure only
    let mut o = DumpOptions::for_database(src);
    o.data = false;
    let (buf, st) = dump_to_vec(s, &o).await;
    assert_eq!(st.rows, 0);
    assert!(!String::from_utf8(buf).unwrap().contains("INSERT INTO"));

    // ---- failing statements are reported, continue_on_error works
    let script = "CREATE TABLE ok3 (a int);\nINSERT INTO nope VALUES (1);\nCREATE TABLE ok4 (a int);\n";
    let r = backup::restore(
        s,
        Cursor::new(script.as_bytes().to_vec()),
        RestoreOptions {
            target_database: Some(gz.to_string()),
            continue_on_error: true,
            total_bytes: None,
            error_log: None,
            exact_schema: false,
        },
        &mut |_| {},
        &CancelToken::new(),
    )
    .await
    .unwrap();
    assert_eq!((r.statements, r.error_count, r.failed.len()), (3, 1, 1));
    let script2 = script.replace("ok3", "ok5").replace("ok4", "ok6");
    assert!(r.failed[0].sql.starts_with("INSERT INTO nope") && r.failed[0].error.contains("nope"));
    let r = backup::restore(
        s,
        Cursor::new(script2.as_bytes().to_vec()),
        RestoreOptions {
            target_database: Some(gz.to_string()),
            continue_on_error: false,
            total_bytes: None,
            error_log: None,
            exact_schema: false,
        },
        &mut |_| {},
        &CancelToken::new(),
    )
    .await
    .unwrap();
    assert!(r.aborted && r.statements == 2);

    // ---- cancel
    let c = CancelToken::new();
    c.cancel();
    let mut sink = Vec::new();
    let e = backup::dump(s, &DumpOptions::for_database(src), &mut sink, &mut |_| {}, &c).await;
    assert!(matches!(e, Err(sqlvanta_core::Error::Cancelled)));

    // ---- unknown database / invalid options
    assert!(backup::dump(s, &DumpOptions::for_database("sv_t_nonexistent_zz"), &mut Vec::new(), &mut |_| {}, &CancelToken::new())
        .await
        .is_err());
    assert!(backup::dump(s, &DumpOptions::default(), &mut Vec::new(), &mut |_| {}, &CancelToken::new()).await.is_err());
}

async fn schema_and_data_compare(s: &Session, label: &str) {
    let a = unique("sa");
    let b = unique("sb");
    let r = schema_and_data_compare_inner(s, label, &a, &b).await;
    drop_db(s, &a).await;
    drop_db(s, &b).await;
    r
}

async fn schema_and_data_compare_inner(s: &Session, label: &str, a: &str, b: &str) {
    fixture(s, a).await;
    let (buf, _) = dump_to_vec(s, &DumpOptions::for_database(a)).await;
    let r = restore_text(s, &String::from_utf8(buf).unwrap(), Some(b)).await;
    assert!(r.ok(), "{:?}", r.failed);

    let opts = SchemaCompareOptions::default();
    let d = compare_schemas(s, a, s, b, &opts).await.unwrap();
    assert!(
        d.is_identical(),
        "{label}: freshly restored copy must be identical: {:#?}",
        d.items.iter().filter(|i| i.status != DiffStatus::Same).collect::<Vec<_>>()
    );
    assert!(d.warnings.is_empty(), "{:?}", d.warnings);

    // ---- data compare + apply
    exec(s, &format!("UPDATE `{b}`.parent SET price = 1.00, note = 'changed' WHERE id = 1")).await;
    exec(s, &format!("DELETE FROM `{b}`.bulk WHERE id <= 10")).await;
    exec(s, &format!("INSERT INTO `{b}`.bulk (id, v, big) VALUES (900001, 'extra', 1), (900002, NULL, 2)")).await;
    exec(s, &format!("UPDATE `{b}`.child SET blobby = UNHEX('01') WHERE id = 4")).await;
    let dd = compare_table(s, a, s, b, "bulk", &DataCompareOptions::default(), &CancelToken::new()).await.unwrap();
    assert_eq!((dd.inserts, dd.updates, dd.deletes), (10, 0, 2), "{label}");
    assert_eq!(dd.source_rows, 1201);
    assert!(dd.script().contains("DELETE FROM"));
    let dp = compare_table(s, a, s, b, "parent", &DataCompareOptions::default(), &CancelToken::new()).await.unwrap();
    assert_eq!((dp.inserts, dp.updates, dp.deletes), (0, 1, 0));
    assert!(dp.statements[0].sql.starts_with("UPDATE ") && !dp.statements[0].sql.contains("'changed'"));
    let dc = compare_table(s, a, s, b, "child", &DataCompareOptions::default(), &CancelToken::new()).await.unwrap();
    assert_eq!(dc.updates, 1);

    // truncated diffs refuse to apply
    let small = DataCompareOptions { max_statements: 3, ..Default::default() };
    let dt = compare_table(s, a, s, b, "bulk", &small, &CancelToken::new()).await.unwrap();
    assert!(dt.truncated && dt.statements.len() == 3 && dt.inserts == 10);
    assert!(dt.apply(s, DataApplyOptions::default(), &CancelToken::new()).await.is_err());

    for diff in [&dd, &dp, &dc] {
        let rep = diff.apply(s, DataApplyOptions::default(), &CancelToken::new()).await.unwrap();
        assert!(rep.failures.is_empty(), "{:?}", rep.failures);
    }
    assert_same_data(s, a, s, b, &["parent", "child", "bulk"]).await;

    // no primary key -> clear error
    exec(s, &format!("CREATE TABLE `{a}`.nopk (x INT)")).await;
    exec(s, &format!("CREATE TABLE `{b}`.nopk (x INT)")).await;
    let e = compare_table(s, a, s, b, "nopk", &DataCompareOptions::default(), &CancelToken::new()).await.unwrap_err();
    assert!(e.to_string().contains("no primary key"), "{e}");
    // ...unless the user chooses the key
    let ok = compare_table(
        s,
        a,
        s,
        b,
        "nopk",
        &DataCompareOptions { key_columns: Some(vec!["x".into()]), ..Default::default() },
        &CancelToken::new(),
    )
    .await
    .unwrap();
    assert!(ok.is_identical());
    exec(s, &format!("DROP TABLE `{a}`.nopk")).await;
    exec(s, &format!("DROP TABLE `{b}`.nopk")).await;

    // ---- schema differences
    let mutations = [
        format!("ALTER TABLE `{b}`.parent ADD COLUMN extra INT NULL, MODIFY name VARCHAR(200) NOT NULL"),
        format!("ALTER TABLE `{b}`.child DROP INDEX idx_label"),
        format!("ALTER TABLE `{b}`.child MODIFY qty BIGINT NOT NULL DEFAULT 7"),
        format!("CREATE TABLE `{b}`.extra_t (id INT PRIMARY KEY, n VARCHAR(5))"),
        format!("DROP TABLE `{b}`.bulk"),
        format!("CREATE OR REPLACE VIEW `{b}`.v1 AS SELECT id FROM `{b}`.parent"),
        format!("DROP PROCEDURE `{b}`.p_count"),
        format!("CREATE PROCEDURE `{b}`.p_extra() SELECT 1"),
        format!("DROP FUNCTION `{b}`.f_double"),
        format!("DROP TRIGGER `{b}`.trg_child_bi"),
        format!("DROP EVENT `{b}`.ev_cleanup"),
        format!("ALTER TABLE `{b}`.child DROP FOREIGN KEY fk_child_parent"),
        // Only in the target: must survive a sync without drops.
        format!(
            "ALTER TABLE `{b}`.child ADD COLUMN mine INT NULL AFTER qty, ADD KEY ix_mine (mine), ADD CONSTRAINT ck_mine CHECK (mine > 0)"
        ),
        format!("ALTER TABLE `{b}`.child ADD CONSTRAINT fk_mine FOREIGN KEY (mine) REFERENCES `{b}`.parent (id)"),
    ];
    for m in &mutations {
        exec(s, m).await;
    }
    let d = compare_schemas(s, a, s, b, &opts).await.unwrap();
    let status = |kind: &str, name: &str| {
        d.items
            .iter()
            .find(|i| i.kind.keyword() == kind && i.name == name)
            .unwrap_or_else(|| panic!("{kind} {name} missing from diff"))
            .status
    };
    assert_eq!(status("TABLE", "parent"), DiffStatus::Different);
    assert_eq!(status("TABLE", "child"), DiffStatus::Different);
    assert_eq!(status("TABLE", "bulk"), DiffStatus::OnlyInSource);
    assert_eq!(status("TABLE", "extra_t"), DiffStatus::OnlyInTarget);
    assert_eq!(status("VIEW", "v1"), DiffStatus::Different);
    assert_eq!(status("VIEW", "v2"), DiffStatus::Same);
    assert_eq!(status("PROCEDURE", "p_count"), DiffStatus::OnlyInSource);
    assert_eq!(status("PROCEDURE", "p_extra"), DiffStatus::OnlyInTarget);
    assert_eq!(status("FUNCTION", "f_double"), DiffStatus::OnlyInSource);
    assert_eq!(status("TRIGGER", "trg_child_bi"), DiffStatus::OnlyInSource);
    assert_eq!(status("EVENT", "ev_cleanup"), DiffStatus::OnlyInSource);
    let no_drops = d.sync_script(false);
    assert!(!no_drops.contains("DROP TABLE") && !no_drops.contains("p_extra"), "{no_drops}");
    for gone in ["DROP COLUMN", "DROP INDEX", "DROP FOREIGN KEY", "DROP CONSTRAINT", "DROP PRIMARY"] {
        assert!(!no_drops.contains(gone), "{label}: {gone} without drops:\n{no_drops}");
    }
    assert!(d.sync_script(true).contains("DROP TABLE"));

    // 1) apply without drops through the script text (exercises DELIMITER)
    let r = restore_text(s, &no_drops, None).await;
    assert!(r.ok(), "{label}: script failed: {:?}\n{no_drops}", r.failed);
    let d2 = compare_schemas(s, a, s, b, &opts).await.unwrap();
    let c = d2.counts();
    // What differs now is only what the target has on top (parent.extra, child.mine...).
    assert_eq!(
        (c.only_in_source, c.different),
        (0, 2),
        "{label}: {:#?}",
        d2.items.iter().filter(|i| i.status != DiffStatus::Same).collect::<Vec<_>>()
    );
    assert!(d2.items.iter().all(|i| i.statements.is_empty() || i.status == DiffStatus::Same), "{:#?}", d2.items);
    assert_eq!(
        scalar(s, &format!("SELECT COUNT(*) FROM information_schema.COLUMNS WHERE TABLE_SCHEMA='{b}' AND COLUMN_NAME IN ('mine','extra')"))
            .await,
        "2"
    );
    assert_eq!(c.only_in_target, 2, "extra table and procedure remain");
    // 2) apply the drops with `apply`
    let rep = d2.apply(s, None, SyncOptions { include_drops: true, ..Default::default() }, &CancelToken::new()).await.unwrap();
    assert!(rep.failures.is_empty(), "{:?}", rep.failures);
    let d3 = compare_schemas(s, a, s, b, &opts).await.unwrap();
    assert!(d3.is_identical(), "{label}: {:#?}", d3.items.iter().filter(|i| i.status != DiffStatus::Same).collect::<Vec<_>>());
    assert_eq!(names(s, a).await, names(s, b).await);

    // ignore options
    exec(s, &format!("ALTER TABLE `{b}`.parent COMMENT='other', AUTO_INCREMENT=500")).await;
    let strict = compare_schemas(s, a, s, b, &SchemaCompareOptions { ignore_auto_increment: false, ..opts }).await.unwrap();
    assert_eq!(strict.counts().different, 1);
    let lax = compare_schemas(s, a, s, b, &SchemaCompareOptions { ignore_comments: true, ..opts }).await.unwrap();
    assert!(lax.is_identical(), "{:#?}", lax.items.iter().filter(|i| i.status != DiffStatus::Same).collect::<Vec<_>>());
    exec(s, &format!("ALTER TABLE `{b}`.parent COMMENT='parents'")).await;

    // selective apply: only one item
    exec(s, &format!("ALTER TABLE `{b}`.parent ADD COLUMN z INT")).await;
    exec(s, &format!("ALTER TABLE `{b}`.child ADD COLUMN z INT")).await;
    let d4 = compare_schemas(s, a, s, b, &opts).await.unwrap();
    let idx = d4.items.iter().position(|i| i.name == "child" && i.status == DiffStatus::Different).unwrap();
    // z exists only in the target, so nothing happens without drops.
    let none = d4.apply(s, Some(&[idx]), SyncOptions::default(), &CancelToken::new()).await.unwrap();
    assert_eq!(none.statements_executed, 0);
    d4.apply(s, Some(&[idx]), SyncOptions { include_drops: true, ..Default::default() }, &CancelToken::new()).await.unwrap();
    let d5 = compare_schemas(s, a, s, b, &opts).await.unwrap();
    assert_eq!(d5.counts().different, 1);
}

/// Import the bytes of a file into an existing table.
#[allow(clippy::too_many_arguments)]
async fn load(
    s: &Session,
    db: &str,
    table: &str,
    bytes: &[u8],
    file: &FileOptions,
    opts: &ImportOptions,
    mapping: &[(usize, String)],
    cancel: &CancelToken,
) -> sqlvanta_core::Result<ImportReport> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("in");
    std::fs::write(&path, bytes).unwrap();
    let records = reader::open(&path, file)?;
    let columns = records.columns.clone();
    let job = TargetTable { name: table.into(), mapping: mapping.to_vec(), ..Default::default() };
    let mut conn = Connection::MySql(s.dedicated().await?.into());
    import_table(&mut conn, db, &job, &columns, RowSource::from(records), opts, cancel, &mut |_| {}).await
}

async fn export_import(s: &Session, label: &str) {
    let db = unique("io");
    let r = export_import_inner(s, label, &db).await;
    drop_db(s, &db).await;
    r
}

async fn export_import_inner(s: &Session, label: &str, db: &str) {
    fixture(s, db).await;
    exec(s, &format!("CREATE TABLE `{db}`.parent_csv LIKE `{db}`.parent")).await;
    exec(s, &format!("CREATE TABLE `{db}`.parent_json LIKE `{db}`.parent")).await;
    exec(s, &format!("CREATE TABLE `{db}`.bulk_csv LIKE `{db}`.bulk")).await;
    let cancel = CancelToken::new();

    // ---- CSV
    let mut conn = s.dedicated().await.unwrap();
    let mut csv_bytes = Vec::new();
    let n =
        export_table(&mut conn, db, "parent", &ExportOptions::new(ExportFormat::Csv), &mut csv_bytes, &mut |_| {}, &cancel).await.unwrap();
    assert_eq!(n, 4);
    let text = String::from_utf8(csv_bytes.clone()).unwrap();
    assert!(text.starts_with("id,name,note,created,price,ratio,flag\n"), "{label}: {text}");
    let (csv, plain) = (FileOptions::default(), ImportOptions::default());
    let rep = load(s, db, "parent_csv", &csv_bytes, &csv, &plain, &[], &cancel).await.unwrap();
    assert!(rep.ok(), "{:?}", rep.errors);
    assert_eq!((rep.rows_read, rep.rows_affected), (4, 4));
    assert_same_table(s, db, "parent", "parent_csv").await;

    // bulk with small batches (exercises multi-row statements)
    let mut csv_bytes = Vec::new();
    export_table(&mut conn, db, "bulk", &ExportOptions::new(ExportFormat::Csv), &mut csv_bytes, &mut |_| {}, &cancel).await.unwrap();
    let small = ImportOptions { batch_size: 77, ..Default::default() };
    let rep = load(s, db, "bulk_csv", &csv_bytes, &csv, &small, &[], &cancel).await.unwrap();
    assert_eq!(rep.rows_affected, 1201, "{:?}", rep.errors);
    assert_same_table(s, db, "bulk", "bulk_csv").await;

    // ---- JSON
    let mut json_bytes = Vec::new();
    export_table(&mut conn, db, "parent", &ExportOptions::new(ExportFormat::Json), &mut json_bytes, &mut |_| {}, &cancel).await.unwrap();
    let parsed: serde_json::Value = serde_json::from_slice(&json_bytes).unwrap();
    assert_eq!(parsed[0]["id"], 1);
    assert_eq!(parsed[0]["flag"], 1);
    assert_eq!(parsed[0]["price"], "12.50", "decimals must keep their scale");
    assert!(parsed[1]["note"].is_null());
    let json = FileOptions { format: ImportFormat::Json, ..Default::default() };
    let rep = load(s, db, "parent_json", &json_bytes, &json, &plain, &[], &cancel).await.unwrap();
    assert!(rep.ok(), "{:?}", rep.errors);
    assert_same_table(s, db, "parent", "parent_json").await;

    // ---- every format works on a query; SQL export replays
    for f in ExportFormat::ALL {
        let mut out = Vec::new();
        let mut o = ExportOptions::new(f);
        o.sql_table = "parent".into();
        let n = sqlvanta_core::io::export::export_query(
            &mut conn,
            &format!("SELECT id, name, note FROM `{db}`.parent ORDER BY id"),
            &o,
            &mut out,
            &mut |_| {},
            &cancel,
        )
        .await
        .unwrap();
        assert_eq!(n, 4, "{f:?}");
        assert!(!out.is_empty());
    }
    let mut sql_out = Vec::new();
    export_table(&mut conn, db, "bulk", &ExportOptions::new(ExportFormat::Sql), &mut sql_out, &mut |_| {}, &cancel).await.unwrap();
    exec(s, &format!("CREATE TABLE `{db}`.bulk_sql LIKE `{db}`.bulk")).await;
    let sql_text = String::from_utf8(sql_out).unwrap().replace("INSERT INTO `bulk` ", "INSERT INTO `bulk_sql` ");
    let r = restore_text(s, &sql_text, Some(db)).await;
    assert!(r.ok(), "{:?}", r.failed);
    assert_same_table(s, db, "bulk", "bulk_sql").await;

    // ---- import modes, mapping, errors
    exec(s, &format!("CREATE TABLE `{db}`.imp (id INT PRIMARY KEY, name VARCHAR(10), qty INT NOT NULL DEFAULT 0)")).await;
    exec(s, &format!("INSERT INTO `{db}`.imp VALUES (1, 'old', 1)")).await;
    let csv_in = "id;nm;q\n1;new;5\n2;two;6\n3;NULL;7\n";
    let map: Vec<(usize, String)> = vec![(0, "id".into()), (1, "name".into()), (2, "qty".into())];
    let semi = FileOptions { delimiter: ";".into(), ..Default::default() };
    let csv_text = csv_in.as_bytes();
    // plain insert hits the duplicate
    let rep = load(s, db, "imp", csv_text, &semi, &plain, &map, &cancel).await.unwrap();
    assert!(rep.aborted && rep.rows_failed >= 1 && !rep.errors.is_empty(), "{label}: {rep:?}");
    assert!(rep.errors[0].message.to_lowercase().contains("duplicate"), "{}", rep.errors[0].message);
    assert_eq!(rep.errors[0].line, 2);
    // continue past errors: row-level isolation
    let go_on = ImportOptions { stop_on_error: false, ..plain };
    let rep = load(s, db, "imp", csv_text, &semi, &go_on, &map, &cancel).await.unwrap();
    assert_eq!((rep.rows_read, rep.rows_failed, rep.rows_affected), (3, 1, 2), "{:?}", rep.errors);
    assert_eq!(rep.errors[0].line, 2);
    assert_eq!(scalar(s, &format!("SELECT name FROM `{db}`.imp WHERE id = 1")).await, "old");
    assert_eq!(scalar(s, &format!("SELECT name IS NULL FROM `{db}`.imp WHERE id = 3")).await, "1");
    // upsert
    let upsert = ImportOptions { mode: ImportMode::Upsert, ..plain };
    let rep = load(s, db, "imp", csv_text, &semi, &upsert, &map, &cancel).await.unwrap();
    assert!(rep.ok(), "{:?}", rep.errors);
    assert_eq!(scalar(s, &format!("SELECT CONCAT(name, qty) FROM `{db}`.imp WHERE id = 1")).await, "new5");
    // insert ignore + skip rows
    exec(s, &format!("UPDATE `{db}`.imp SET name = 'keep' WHERE id = 2")).await;
    let ignore = ImportOptions { mode: ImportMode::InsertIgnore, ..plain };
    let skip = FileOptions { skip_rows: 1, ..semi.clone() };
    let rep = load(s, db, "imp", csv_text, &skip, &ignore, &map, &cancel).await.unwrap();
    assert_eq!((rep.rows_read, rep.rows_affected), (2, 0));
    assert_eq!(scalar(s, &format!("SELECT name FROM `{db}`.imp WHERE id = 2")).await, "keep");
    // replace
    let replace = ImportOptions { mode: ImportMode::Replace, ..plain };
    let rep = load(s, db, "imp", csv_text, &semi, &replace, &map, &cancel).await.unwrap();
    assert!(rep.ok());
    assert_eq!(scalar(s, &format!("SELECT name FROM `{db}`.imp WHERE id = 2")).await, "two");
    // all-or-nothing: the second row is a duplicate, the first must be undone
    exec(s, &format!("DELETE FROM `{db}`.imp")).await;
    exec(s, &format!("INSERT INTO `{db}`.imp VALUES (2, 'dup', 0)")).await;
    let all = ImportOptions { transaction: true, batch_size: 1, ..plain };
    let rep = load(s, db, "imp", b"id;nm;q\n9;nine;9\n2;dup;0\n", &semi, &all, &map, &cancel).await.unwrap();
    assert!(rep.rolled_back && rep.aborted, "{rep:?}");
    assert_eq!(scalar(s, &format!("SELECT COUNT(*) FROM `{db}`.imp")).await, "1");
    // automatic mapping by position without header
    exec(s, &format!("DELETE FROM `{db}`.imp")).await;
    let headerless = FileOptions { has_header: false, ..Default::default() };
    let by_position: Vec<(usize, String)> = map.clone();
    let rep = load(s, db, "imp", b"5,five,50\n6,six,60\n", &headerless, &plain, &by_position, &cancel).await.unwrap();
    assert_eq!(rep.rows_affected, 2, "{:?}", rep.errors);
    // nothing to map is rejected before touching the table
    assert!(load(s, db, "imp", b"a,b\n1,2\n", &csv, &plain, &[], &cancel).await.is_err());
    // cancel
    let c = CancelToken::new();
    c.cancel();
    let rep = load(s, db, "imp", b"id\n77\n", &csv, &plain, &[], &c).await.unwrap();
    assert!(rep.cancelled);
    let _ = conn.disconnect().await;
}

async fn assert_same_table(s: &Session, db: &str, a: &str, b: &str) {
    let mut c = s.conn().await.unwrap();
    let cols = meta::columns(&mut c, db, a).await.unwrap();
    let list = cols.iter().filter(|c| !c.is_generated()).map(|c| format!("`{}`", c.name)).collect::<Vec<_>>().join(",");
    for (x, y) in [(a, b), (b, a)] {
        let n =
            scalar(s, &format!("SELECT COUNT(*) FROM (SELECT {list} FROM `{db}`.`{x}` EXCEPT SELECT {list} FROM `{db}`.`{y}`) q")).await;
        assert_eq!(n, "0", "{x} has rows missing from {y}");
    }
    assert_eq!(
        scalar(s, &format!("SELECT COUNT(*) FROM `{db}`.`{a}`")).await,
        scalar(s, &format!("SELECT COUNT(*) FROM `{db}`.`{b}`")).await
    );
}

macro_rules! server_tests {
    ($var:literal, $name:ident) => {
        mod $name {
            use super::*;

            #[tokio::test]
            async fn backup_restore() {
                let Some(s) = connect($var).await else { return };
                backup_roundtrip(&s, stringify!($name)).await;
            }

            #[tokio::test]
            async fn compare() {
                let Some(s) = connect($var).await else { return };
                schema_and_data_compare(&s, stringify!($name)).await;
            }

            #[tokio::test]
            async fn export_and_import() {
                let Some(s) = connect($var).await else { return };
                export_import(&s, stringify!($name)).await;
            }
        }
    };
}

server_tests!("SQLVANTA_TEST_MYSQL_URL", mysql);
server_tests!("SQLVANTA_TEST_MARIADB_URL", mariadb);

/// Dump on one server, replay on the other.
async fn cross(from: &Session, to: &Session, label: &str) {
    let src = unique("xs");
    let dst = unique("xd");
    fixture(from, &src).await;
    let (buf, stats) = dump_to_vec(from, &DumpOptions::for_database(&src)).await;
    let text = String::from_utf8(buf).unwrap();
    let r = restore_text(to, &text, Some(&dst)).await;
    let res = async {
        assert!(r.ok(), "{label}: {:?}", r.failed);
        assert_eq!(scalar(to, &format!("SELECT COUNT(*) FROM `{dst}`.bulk")).await, "1201");
        assert_eq!(scalar(to, &format!("SELECT name FROM `{dst}`.parent WHERE id = 1")).await, "Ünïcödé 日本語 😀");
        assert_eq!(stats.rows, 1209);
        assert_same_data(from, &src, to, &dst, &["parent", "bulk"]).await;
    }
    .await;
    drop_db(from, &src).await;
    drop_db(to, &dst).await;
    res
}

#[tokio::test]
async fn cross_server_mysql_to_mariadb_and_back() {
    let (Some(my), Some(maria)) = (connect("SQLVANTA_TEST_MYSQL_URL").await, connect("SQLVANTA_TEST_MARIADB_URL").await) else {
        return;
    };
    cross(&my, &maria, "mysql->mariadb").await;
    cross(&maria, &my, "mariadb->mysql").await;

    // Incompatibility check: MySQL 8's default collation is unknown to MariaDB.
    let src = unique("xc");
    let dst = unique("xe");
    exec(&my, &format!("CREATE DATABASE `{src}`")).await;
    exec(&my, &format!("CREATE TABLE `{src}`.t (id INT PRIMARY KEY, s VARCHAR(10)) DEFAULT CHARSET=utf8mb4")).await;
    exec(&my, &format!("INSERT INTO `{src}`.t VALUES (1, 'a')")).await;
    let (buf, _) = dump_to_vec(&my, &DumpOptions::for_database(&src)).await;
    let r = restore_text(&maria, &String::from_utf8(buf).unwrap(), Some(&dst)).await;
    eprintln!(
        "MySQL default-collation dump on MariaDB: ok={} failures={:?}",
        r.ok(),
        r.failed.iter().map(|f| f.error.clone()).collect::<Vec<_>>()
    );
    drop_db(&my, &src).await;
    drop_db(&maria, &dst).await;
}
