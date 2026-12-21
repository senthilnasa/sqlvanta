//! SQLite driver integration tests. They need no external server: every test
//! uses a temporary database file.

use sqlvanta_core::db::data::{BrowseRequest, Filter, FilterOp, RowChange};
use sqlvanta_core::db::ddl::{ColumnDef, DefaultValue, IndexDef, IndexKind, IndexPart};
use sqlvanta_core::db::meta::ObjectKind;
use sqlvanta_core::db::{CancelToken, Cell, ExecOptions, Flavor};
use sqlvanta_core::engine::sqlite::{LiteConn, LiteSession};
use sqlvanta_core::profile::{ConnectionProfile, EngineKind};
use sqlvanta_core::Error;

fn profile(path: &std::path::Path) -> ConnectionProfile {
    ConnectionProfile {
        engine: EngineKind::Sqlite,
        host: path.to_string_lossy().into_owned(),
        port: 0,
        username: String::new(),
        ..Default::default()
    }
}

async fn run(c: &mut LiteConn, sql: &str) -> Vec<sqlvanta_core::db::StatementOutcome> {
    let out = c
        .execute_script(sql, &ExecOptions::default(), &CancelToken::new(), |_, _| {})
        .await;
    for o in &out {
        assert!(o.ok(), "{}: {:?}", o.sql, o.error);
    }
    out
}

const SCHEMA: &str = "
CREATE TABLE authors (id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE);
CREATE TABLE books (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  author_id INTEGER NOT NULL REFERENCES authors(id) ON DELETE CASCADE ON UPDATE SET NULL,
  title TEXT NOT NULL DEFAULT 'untitled',
  pages INTEGER CHECK (pages > 0),
  upper_title TEXT GENERATED ALWAYS AS (upper(title)) VIRTUAL
);
CREATE INDEX ix_books_title ON books (title DESC);
CREATE TABLE log (msg TEXT, n INTEGER);
CREATE VIEW v_books AS SELECT title FROM books;
CREATE TRIGGER trg_books AFTER INSERT ON books BEGIN
  INSERT INTO log (msg, n) VALUES ('inserted; ' || new.title, new.id);
END;
INSERT INTO authors (name) VALUES ('Ann'), ('Bob');
INSERT INTO books (author_id, title, pages) VALUES (1, 'Alpha', 100), (1, 'Beta', 200), (2, 'Gamma', 300);
";

async fn setup() -> (tempfile::TempDir, LiteSession, LiteConn) {
    let dir = tempfile::tempdir().unwrap();
    let s = LiteSession::connect(profile(&dir.path().join("t.db"))).await.unwrap();
    let mut c = s.conn().await.unwrap();
    run(&mut c, SCHEMA).await;
    (dir, s, c)
}

#[tokio::test]
async fn connect_and_test() {
    let dir = tempfile::tempdir().unwrap();
    let p = profile(&dir.path().join("new.db"));
    let report = LiteSession::test(&p).await.unwrap();
    assert_eq!(report.info.flavor, Flavor::Sqlite);
    assert!(report.info.major >= 3);
    assert!(!dir.path().join("new.db").exists(), "test() must not create the file");
    let s = LiteSession::connect(p).await.unwrap();
    assert!(dir.path().join("new.db").exists());
    assert!(s.info.version.starts_with('3'));
    s.disconnect().await;

    let missing = profile(&dir.path().join("nodir").join("x.db"));
    assert!(matches!(LiteSession::connect(missing).await, Err(Error::Connect { .. })));
    let mem = ConnectionProfile {
        host: ":memory:".into(),
        ..profile(dir.path())
    };
    assert!(LiteSession::connect(mem).await.is_ok());
}

#[tokio::test]
async fn script_results_and_errors() {
    let (_d, _s, mut c) = setup().await;
    let out = run(&mut c, "SELECT id, title FROM books ORDER BY id; INSERT INTO log (msg) VALUES ('x');").await;
    assert_eq!(out[0].result_sets[0].rows.len(), 3);
    assert_eq!(out[0].result_sets[0].columns[0].org_table, "books");
    assert!(out[0].result_sets[0].columns[0].primary_key);
    assert_eq!(out[0].result_sets[0].rows[0][1], Cell::Text("Alpha".into()));
    assert_eq!(out[1].affected_rows, 1);
    assert!(out[1].last_insert_id.is_some());

    // The trigger body with `;` was not split and ran.
    let out = run(&mut c, "SELECT count(*) FROM log WHERE msg LIKE 'inserted; %'").await;
    assert_eq!(out[0].result_sets[0].rows[0][0], Cell::Int(3));

    // stop_on_error vs continue.
    let bad = "SELECT 1; SELECT nope FROM nothing; SELECT 3;";
    let out = c
        .execute_script(bad, &ExecOptions::default(), &CancelToken::new(), |_, _| {})
        .await;
    assert_eq!(out.len(), 2);
    assert!(out[1].error.is_some());
    let opts = ExecOptions {
        stop_on_error: false,
        ..Default::default()
    };
    let out = c.execute_script(bad, &opts, &CancelToken::new(), |_, _| {}).await;
    assert_eq!(out.len(), 3);

    // Row limit and read-only.
    let opts = ExecOptions {
        row_limit: 2,
        ..Default::default()
    };
    let out = c
        .execute_script("SELECT * FROM books", &opts, &CancelToken::new(), |_, _| {})
        .await;
    assert!(out[0].result_sets[0].truncated);
    assert_eq!(out[0].result_sets[0].rows.len(), 2);
    assert_eq!(out[0].result_sets[0].total_rows, 3);
    let ro = ExecOptions {
        read_only: true,
        ..Default::default()
    };
    let out = c
        .execute_script("DELETE FROM log", &ro, &CancelToken::new(), |_, _| {})
        .await;
    assert!(out[0].error.is_some());
}

#[tokio::test]
async fn metadata() {
    let (_d, _s, mut c) = setup().await;
    let dbs = c.list_databases().await.unwrap();
    assert!(dbs.iter().any(|d| d.name == "main"));

    let o = c.list_objects("main").await.unwrap();
    let tables: Vec<&str> = o.tables.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(tables, ["authors", "books", "log"]);
    assert_eq!(o.views, ["v_books"]);
    assert_eq!(o.triggers.len(), 1);
    assert_eq!(o.triggers[0].table, "books");
    assert_eq!(o.triggers[0].timing, "AFTER");
    assert_eq!(o.triggers[0].event, "INSERT");
    assert!(o.procedures.is_empty() && o.functions.is_empty() && o.events.is_empty());
    assert!(c.list_objects("nope").await.is_err());

    let cols = c.columns("main", "books").await.unwrap();
    let names: Vec<&str> = cols.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["id", "author_id", "title", "pages", "upper_title"]);
    assert!(cols[0].is_auto_increment());
    assert_eq!(cols[0].key, "PRI");
    assert!(!cols[0].nullable);
    assert!(!cols[1].nullable);
    assert_eq!(cols[2].default.as_deref(), Some("'untitled'"));
    assert!(cols[4].is_generated());
    assert_eq!(cols[4].generation_expression, "upper(title)");
    assert_eq!(c.all_columns("main").await.unwrap().len(), 4); // 3 tables + view

    let ix = c.indexes("main", "books").await.unwrap();
    assert_eq!(ix[0].name, "PRIMARY");
    let t = ix.iter().find(|i| i.name == "ix_books_title").unwrap();
    assert!(!t.unique);
    assert!(t.columns[0].descending);
    let au = c.indexes("main", "authors").await.unwrap();
    assert!(au.iter().any(|i| i.unique && i.columns[0].name == "name"));

    let fks = c.foreign_keys("main", "books").await.unwrap();
    assert_eq!(fks.len(), 1);
    assert_eq!(fks[0].columns, ["author_id"]);
    assert_eq!(fks[0].ref_table, "authors");
    assert_eq!(fks[0].ref_columns, ["id"]);
    assert_eq!(fks[0].on_delete, "CASCADE");
    assert_eq!(fks[0].on_update, "SET NULL");
    assert_eq!(c.all_foreign_keys("main").await.unwrap().len(), 1);

    let checks = c.check_constraints("main", "books").await.unwrap();
    assert_eq!(checks.len(), 1);
    assert_eq!(checks[0].clause, "pages > 0");

    let sql = c.show_create(ObjectKind::Table, "main", "books").await.unwrap();
    assert!(sql.starts_with("CREATE TABLE books"));
    assert!(c.show_create(ObjectKind::View, "main", "v_books").await.unwrap().contains("SELECT title"));
    assert!(c.show_create(ObjectKind::Trigger, "main", "trg_books").await.is_ok());
    assert!(matches!(
        c.show_create(ObjectKind::Procedure, "main", "p").await,
        Err(Error::Unsupported { .. })
    ));

    assert_eq!(c.primary_key("main", "books").await.unwrap(), ["id"]);
    assert!(c.primary_key("main", "log").await.unwrap().is_empty());

    c.use_database("main").await.unwrap();
    assert_eq!(c.current_database().await.unwrap().as_deref(), Some("main"));
    assert!(c.use_database("ghost").await.is_err());

    assert!(matches!(c.processlist().await, Err(Error::Unsupported { .. })));
    assert!(matches!(c.kill(1, true).await, Err(Error::Unsupported { .. })));
    assert!(matches!(c.explain_json("select 1").await, Err(Error::Unsupported { .. })));
    let st = c.status().await.unwrap();
    assert!(st.iter().any(|(k, _)| k == "page_size"));
}

#[tokio::test]
async fn browse_filter_sort_page() {
    let (_d, _s, mut c) = setup().await;
    let mut req = BrowseRequest {
        db: "main".into(),
        table: "books".into(),
        order_by: Some(("pages".into(), true)),
        limit: 2,
        ..Default::default()
    };
    let p = c.browse(&req).await.unwrap();
    assert_eq!(p.total, 3);
    assert_eq!(p.key_columns, ["id"]);
    assert_eq!(p.result.rows.len(), 2);
    assert_eq!(p.result.rows[0][2], Cell::Text("Gamma".into()));
    req.offset = 2;
    let p = c.browse(&req).await.unwrap();
    assert_eq!(p.result.rows.len(), 1);
    assert_eq!(p.result.rows[0][2], Cell::Text("Alpha".into()));

    req.offset = 0;
    req.limit = 0;
    req.filters = vec![
        Filter {
            column: "pages".into(),
            op: FilterOp::GreaterEq,
            value: "200".into(),
        },
        Filter {
            column: "title".into(),
            op: FilterOp::Contains,
            value: "a".into(),
        },
    ];
    let p = c.browse(&req).await.unwrap();
    assert_eq!(p.total, 2);
    req.filters = vec![Filter {
        column: "title".into(),
        op: FilterOp::StartsWith,
        value: "%".into(),
    }];
    assert_eq!(c.browse(&req).await.unwrap().total, 0);
    req.filters.clear();
    req.raw_where = "pages < 250".into();
    assert_eq!(c.browse(&req).await.unwrap().total, 2);
}

#[tokio::test]
async fn apply_changes_with_and_without_key() {
    let (_d, _s, mut c) = setup().await;
    let t = |s: &str| Cell::Text(s.into());
    let r = c
        .apply_changes(
            "main",
            "books",
            &[
                RowChange::Insert {
                    values: vec![("author_id".into(), t("2")), ("title".into(), t("Delta")), ("pages".into(), t("50"))],
                },
                RowChange::Update {
                    key: vec![("id".into(), Cell::Int(1))],
                    set: vec![("pages".into(), t("101"))],
                },
                RowChange::Delete {
                    key: vec![("id".into(), Cell::Int(2))],
                },
            ],
            false,
        )
        .await
        .unwrap();
    assert_eq!((r.inserted, r.updated, r.deleted), (1, 1, 1));
    assert_eq!(r.insert_ids, vec![Some(4)]);
    let out = run(&mut c, "SELECT pages, typeof(pages) FROM books WHERE id = 1").await;
    assert_eq!(out[0].result_sets[0].rows[0], [Cell::Int(101), t("integer")]);

    // Stale key: nothing is saved, including earlier changes.
    let err = c
        .apply_changes(
            "main",
            "books",
            &[
                RowChange::Update {
                    key: vec![("id".into(), Cell::Int(1))],
                    set: vec![("title".into(), t("changed"))],
                },
                RowChange::Delete {
                    key: vec![("id".into(), Cell::Int(999))],
                },
            ],
            false,
        )
        .await;
    assert!(err.is_err());
    let out = run(&mut c, "SELECT title FROM books WHERE id = 1").await;
    assert_eq!(out[0].result_sets[0].rows[0][0], t("Alpha"));

    // Table without a primary key (whole-row matching, NULL safe).
    run(
        &mut c,
        "INSERT INTO log (msg, n) VALUES ('dup', 1), ('dup', 1), (NULL, 2); DELETE FROM log WHERE msg LIKE 'inserted%';",
    )
    .await;
    let r = c
        .apply_changes(
            "main",
            "log",
            &[
                RowChange::Update {
                    key: vec![("msg".into(), t("dup")), ("n".into(), Cell::Int(1))],
                    set: vec![("msg".into(), t("one"))],
                },
                RowChange::Delete {
                    key: vec![("msg".into(), Cell::Null), ("n".into(), Cell::Int(2))],
                },
            ],
            true,
        )
        .await
        .unwrap();
    assert_eq!((r.updated, r.deleted), (1, 1));
    let out = run(&mut c, "SELECT msg FROM log ORDER BY msg").await;
    let rows: Vec<&Cell> = out[0].result_sets[0].rows.iter().map(|r| &r[0]).collect();
    assert_eq!(rows, [&t("dup"), &t("one")]);

    let preview = c.preview_changes(
        "main",
        "log",
        &[RowChange::Update {
            key: vec![("n".into(), t("1"))],
            set: vec![("msg".into(), t("O'Brien"))],
        }],
        true,
        &["n".to_string()],
    );
    assert!(preview.contains("'O''Brien'") && preview.contains("\"n\" IS 1"), "{preview}");
}

fn col(name: &str, ty: &str) -> ColumnDef {
    ColumnDef {
        name: name.into(),
        data_type: ty.into(),
        nullable: true,
        original_name: None,
        ..Default::default()
    }
}

#[tokio::test]
async fn design_create_alter_and_rebuild() {
    let (_d, _s, mut c) = setup().await;

    // CREATE from a design.
    let mut id = col("id", "INTEGER");
    id.nullable = false;
    id.auto_increment = true;
    let mut name = col("name", "TEXT");
    name.nullable = false;
    name.default = DefaultValue::Literal("n/a".into());
    let new = sqlvanta_core::db::ddl::TableDesign {
        name: "items".into(),
        columns: vec![id, name, col("qty", "INTEGER")],
        indexes: vec![
            IndexDef {
                name: "PRIMARY".into(),
                kind: IndexKind::Primary,
                parts: vec![IndexPart {
                    column: "id".into(),
                    length: None,
                    descending: false,
                }],
                ..Default::default()
            },
            IndexDef {
                name: "ix_items_name".into(),
                kind: IndexKind::Unique,
                parts: vec![IndexPart {
                    column: "name".into(),
                    length: None,
                    descending: false,
                }],
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let stmts = c.design_sql("main", None, &new).unwrap();
    assert_eq!(stmts.len(), 2);
    c.apply_ddl(&stmts).await.unwrap();
    run(
        &mut c,
        "INSERT INTO items (name, qty) VALUES ('a', 1), ('b', 2);
         CREATE TRIGGER trg_items AFTER INSERT ON items BEGIN INSERT INTO log (msg) VALUES ('item'); END;",
    )
    .await;

    let old = c.table_design("main", "items").await.unwrap();
    assert_eq!(old.columns.len(), 3);
    assert_eq!(old.columns[1].default, DefaultValue::Literal("n/a".into()));
    assert!(old.columns[0].auto_increment);
    assert!(old.indexes.iter().any(|i| i.kind == IndexKind::Unique));

    // Simple ALTER: add column, rename column, add index, drop column.
    let mut d = old.clone();
    d.columns[2].name = "quantity".into();
    d.columns.push({
        let mut c = col("note", "TEXT");
        c.default = DefaultValue::Literal("x".into());
        c
    });
    d.indexes.push(IndexDef {
        name: "ix_items_qty".into(),
        kind: IndexKind::Index,
        parts: vec![IndexPart {
            column: "quantity".into(),
            length: None,
            descending: false,
        }],
        ..Default::default()
    });
    let stmts = c.design_sql("main", Some(&old), &d).unwrap();
    assert!(stmts.iter().all(|s| !s.starts_with("PRAGMA")), "{stmts:?}");
    assert!(stmts.iter().any(|s| s.contains("RENAME COLUMN")));
    assert!(stmts.iter().any(|s| s.contains("ADD COLUMN")));
    c.apply_ddl(&stmts).await.unwrap();
    let now = c.table_design("main", "items").await.unwrap();
    assert_eq!(
        now.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
        ["id", "name", "quantity", "note"]
    );
    let out = run(&mut c, "SELECT quantity, note FROM items ORDER BY id").await;
    assert_eq!(out[0].result_sets[0].rows[1], [Cell::Int(2), Cell::Text("x".into())]);

    let mut d2 = now.clone();
    d2.indexes.retain(|i| i.name != "ix_items_qty");
    d2.columns.remove(3);
    let stmts = c.design_sql("main", Some(&now), &d2).unwrap();
    assert_eq!(stmts.len(), 2, "{stmts:?}");
    c.apply_ddl(&stmts).await.unwrap();

    // Rebuild: type change + NOT NULL + new CHECK keeps data, index and trigger.
    let now = c.table_design("main", "items").await.unwrap();
    let mut d3 = now.clone();
    d3.columns[2].data_type = "REAL".into();
    d3.columns[2].nullable = false;
    d3.columns[2].default = DefaultValue::Literal("0".into());
    d3.checks.push(sqlvanta_core::db::ddl::CheckDef {
        name: "qty_pos".into(),
        clause: "quantity >= 0".into(),
        original_name: None,
    });
    let stmts = c.design_sql("main", Some(&now), &d3).unwrap();
    assert_eq!(stmts[0], "PRAGMA foreign_keys=OFF");
    assert!(stmts.iter().any(|s| s.starts_with("DROP TABLE")));
    c.apply_ddl(&stmts).await.unwrap();
    let after = c.table_design("main", "items").await.unwrap();
    assert_eq!(after.columns[2].data_type.to_uppercase(), "REAL");
    assert!(!after.columns[2].nullable);
    assert_eq!(after.checks.len(), 1);
    assert!(after.indexes.iter().any(|i| i.name == "ix_items_name" && i.kind == IndexKind::Unique));
    let out = run(&mut c, "SELECT quantity FROM items ORDER BY id").await;
    assert_eq!(out[0].result_sets[0].rows, [[Cell::Double(1.0)], [Cell::Double(2.0)]]);
    let o = c.list_objects("main").await.unwrap();
    assert!(o.triggers.iter().any(|t| t.name == "trg_items"), "trigger survived the rebuild");
    let out = run(&mut c, "PRAGMA foreign_keys").await;
    assert_eq!(out[0].result_sets[0].rows[0][0], Cell::Int(1));

    // Rebuild that fails (NULL into NOT NULL) rolls back and restores pragmas.
    run(&mut c, "CREATE TABLE r (a INTEGER, b TEXT); INSERT INTO r VALUES (1, NULL);").await;
    let old = c.table_design("main", "r").await.unwrap();
    let mut bad = old.clone();
    bad.columns[1].nullable = false;
    let stmts = c.design_sql("main", Some(&old), &bad).unwrap();
    assert!(c.apply_ddl(&stmts).await.is_err());
    let out = run(&mut c, "SELECT count(*) FROM r; PRAGMA foreign_keys;").await;
    assert_eq!(out[0].result_sets[0].rows[0][0], Cell::Int(1));
    assert_eq!(out[1].result_sets[0].rows[0][0], Cell::Int(1));
    assert!(c.table_design("main", "r").await.unwrap().columns[1].nullable);

    // Foreign keys round-trip through a rebuild.
    let books = c.table_design("main", "books").await.unwrap();
    assert_eq!(books.foreign_keys.len(), 1);
    let mut b2 = books.clone();
    b2.columns[3].data_type = "BIGINT".into();
    let stmts = c.design_sql("main", Some(&books), &b2).unwrap();
    c.apply_ddl(&stmts).await.unwrap();
    let again = c.table_design("main", "books").await.unwrap();
    assert_eq!(again.foreign_keys.len(), 1);
    assert_eq!(again.foreign_keys[0].on_delete, "CASCADE");
    assert!(again.columns.iter().any(|c| c.generated.contains("upper")));
    let out = run(&mut c, "SELECT count(*) FROM books").await;
    assert_eq!(out[0].result_sets[0].rows[0][0], Cell::Int(3));
}

#[tokio::test]
async fn explain_and_cancel() {
    let (_d, s, mut c) = setup().await;
    let plan = c.explain("SELECT * FROM books WHERE id = 1").await.unwrap();
    assert!(plan.columns.iter().any(|c| c.name == "detail"));
    assert!(!plan.rows.is_empty());

    // A long running statement is interrupted by cancel().
    let cancel = CancelToken::new();
    let runner = tokio::spawn(async move {
        c.execute_script(
            "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r) SELECT count(*) FROM r",
            &ExecOptions::default(),
            &cancel,
            |_, _| {},
        )
        .await
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    s.cancel(1).await.unwrap();
    let out = runner.await.unwrap();
    assert_eq!(out[0].error.as_deref(), Some("Query cancelled by user"));
}

#[tokio::test]
async fn backup_and_restore() {
    let (dir, s, mut c) = setup().await;
    let target = dir.path().join("backup.db");
    s.backup_to(&target).await.unwrap();
    assert!(s.backup_to(&dir.path().join("t.db")).await.is_err());

    let s2 = LiteSession::connect(profile(&target)).await.unwrap();
    let mut c2 = s2.conn().await.unwrap();
    let out = run(&mut c2, "SELECT count(*) FROM books").await;
    assert_eq!(out[0].result_sets[0].rows[0][0], Cell::Int(3));

    run(&mut c, "DELETE FROM books; DROP TABLE log;").await;
    s.restore_from(&target).await.unwrap();
    let out = run(&mut c, "SELECT count(*) FROM books").await;
    assert_eq!(out[0].result_sets[0].rows[0][0], Cell::Int(3));
    assert!(s.restore_from(&dir.path().join("missing.db")).await.is_err());
}
