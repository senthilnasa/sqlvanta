//! Saving data grid edits on every engine: expressions, defaults, ENUM/SET,
//! BIT and binary values; also the edit metadata and chunked export.
//! Servers come from the `SQLVANTA_TEST_*_URL` variables; SQLite always runs.

use sqlvanta_core::db::data::{BrowseRequest, Filter, FilterOp, RowChange};
use sqlvanta_core::db::edit::{EditKind, TableMeta};
use sqlvanta_core::db::value::{Expr, Input};
use sqlvanta_core::db::{CancelToken, Cell, ExecOptions, ResultSet};
use sqlvanta_core::engine::{Connection, Session};
use sqlvanta_core::io::export::{export_browse, ExportFormat, ExportOptions};
use sqlvanta_core::profile::{ConnectionProfile, EngineKind};

async fn server(var: &str, engine: EngineKind) -> Option<Session> {
    let url = std::env::var(var).ok().filter(|s| !s.trim().is_empty())?;
    let (profile, password) = ConnectionProfile::from_url("grid-test", &url).expect("valid test url");
    assert_eq!(profile.engine, engine);
    Some(Session::connect(profile, password.as_deref()).await.expect("connect"))
}

fn unique() -> String {
    let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    format!("sqlvanta_grid_{}_{n}", std::process::id())
}

async fn run(c: &mut Connection, sql: &str) {
    let out = c.execute_script(sql, &ExecOptions::default(), &CancelToken::new(), |_, _| {}).await;
    for o in out {
        assert!(o.error.is_none(), "{}: {:?}", o.sql, o.error);
    }
}

fn typed(text: &str, input: Input) -> Cell {
    Cell::from_input(text, input)
}

fn text(s: &str) -> Cell {
    Cell::Text(s.into())
}

fn default() -> Cell {
    Cell::Expr(Expr::default_value())
}

async fn browse(c: &mut Connection, db: &str, table: &str) -> ResultSet {
    let req = BrowseRequest { db: db.into(), table: table.into(), order_by: vec![("id".into(), false)], limit: 100, ..Default::default() };
    c.browse(&req).await.unwrap().result
}

fn value<'a>(rs: &'a ResultSet, row: usize, column: &str) -> &'a Cell {
    let i = rs.columns.iter().position(|c| c.name == column).unwrap();
    &rs.rows[row][i]
}

fn shown(rs: &ResultSet, row: usize, column: &str) -> String {
    value(rs, row, column).display()
}

async fn save(c: &mut Connection, db: &str, table: &str, changes: Vec<RowChange>) {
    // The preview must be buildable for whatever can be saved.
    assert!(!c.preview_changes(db, table, &changes, false, &["id".into()]).is_empty());
    c.apply_changes(db, table, &changes, false).await.unwrap();
}

fn insert(values: &[(&str, Cell)]) -> RowChange {
    RowChange::Insert { values: values.iter().map(|(c, v)| (c.to_string(), v.clone())).collect() }
}

fn update(id: &str, set: &[(&str, Cell)]) -> RowChange {
    RowChange::Update { key: vec![("id".into(), text(id))], set: set.iter().map(|(c, v)| (c.to_string(), v.clone())).collect() }
}

fn kind(m: &TableMeta, column: &str) -> EditKind {
    m.column(column).unwrap().kind.clone()
}

/// Search any of several columns, and export every row of a filtered view.
async fn search_and_export(c: &mut Connection, db: &str, table: &str) {
    let like = |column: &str, value: &str| Filter { column: column.into(), op: FilterOp::Contains, value: value.into() };
    let mut req = BrowseRequest { db: db.into(), table: table.into(), limit: 10, ..Default::default() };
    req.any = vec![like("name", "ell"), like("note", "ell")];
    assert_eq!(c.browse(&req).await.unwrap().total, 1);
    req.any.clear();
    req.filters = vec![Filter { column: "name".into(), op: FilterOp::NotEquals, value: "nobody".into() }];
    req.order_by = vec![("id".into(), true)];
    let mut out = Vec::new();
    let opts = ExportOptions { format: ExportFormat::Csv, columns: vec!["name".into()], dialect: c.dialect(), ..Default::default() };
    let n = export_browse(c, &req, &opts, &mut out, &mut |_| {}, &CancelToken::new()).await.unwrap();
    assert_eq!(n, 2, "{}", String::from_utf8_lossy(&out));
    assert_eq!(String::from_utf8(out).unwrap(), "name\nnow()\nhello\n");
    let sql = req.display_sql(c.dialect());
    run(c, &sql).await;
}

async fn mysql(var: &str) {
    let Some(s) = server(var, EngineKind::MySql).await else {
        eprintln!("{var} not set; skipped");
        return;
    };
    let db = unique();
    let mut c = s.conn().await.unwrap();
    run(&mut c, &format!("CREATE DATABASE `{db}`")).await;
    run(
        &mut c,
        &format!(
            "CREATE TABLE `{db}`.parent (id INT PRIMARY KEY, title VARCHAR(20));\
             INSERT INTO `{db}`.parent VALUES (1, 'one'), (2, 'two');\
             CREATE TABLE `{db}`.t (id INT AUTO_INCREMENT PRIMARY KEY, name VARCHAR(40) NOT NULL DEFAULT 'nobody',\
             note TEXT, mood ENUM('ok','it''s','x,y') DEFAULT 'ok', tags SET('a','b','c'), flags BIT(12),\
             raw VARBINARY(8), doc BLOB, born DATE, at DATETIME DEFAULT CURRENT_TIMESTAMP, who VARCHAR(100), pid INT,\
             FOREIGN KEY (pid) REFERENCES `{db}`.parent(id))"
        ),
    )
    .await;

    let meta = c.table_meta(&db, "t").await.unwrap();
    assert_eq!(kind(&meta, "mood"), EditKind::Enum(vec!["ok".into(), "it's".into(), "x,y".into()]));
    assert_eq!(kind(&meta, "tags"), EditKind::Set(vec!["a".into(), "b".into(), "c".into()]));
    assert_eq!(kind(&meta, "flags"), EditKind::Bit(12));
    assert_eq!((kind(&meta, "raw"), kind(&meta, "doc"), kind(&meta, "note")), (EditKind::Binary, EditKind::Blob, EditKind::Long));
    assert_eq!((kind(&meta, "born"), kind(&meta, "at")), (EditKind::Date, EditKind::DateTime));
    assert!(meta.column("id").unwrap().auto);
    assert_eq!(meta.foreign_key("pid").unwrap().ref_table, "parent");
    assert_eq!(c.server_now().await.unwrap().len(), 19);

    let bytes = vec![0u8, 255, 39, 92];
    save(
        &mut c,
        &db,
        "t",
        vec![
            insert(&[
                ("name", text("hello")),
                ("mood", text("it's")),
                ("tags", text("a,c")),
                ("flags", typed("b'101000000001'", Input::Bit)),
                ("raw", typed("x'00ff275c'", Input::Binary)),
                ("doc", Cell::Bytes(bytes.clone())),
                ("born", typed("curdate()", Input::Text)),
                ("who", typed("CURRENT_USER", Input::Text)),
                ("pid", text("2")),
            ]),
            insert(&[("name", typed("`now()`", Input::Text)), ("at", typed("now()", Input::Text))]),
            insert(&[("name", default()), ("note", typed("NULL", Input::Text)), ("mood", default())]),
        ],
    )
    .await;
    let rs = browse(&mut c, &db, "t").await;
    assert_eq!(shown(&rs, 0, "mood"), "it's");
    assert_eq!(shown(&rs, 0, "tags"), "a,c");
    assert_eq!(value(&rs, 0, "flags"), &Cell::Bytes(vec![0x0A, 0x01]));
    assert_eq!(value(&rs, 0, "raw"), &Cell::Bytes(bytes.clone()));
    assert_eq!(value(&rs, 0, "doc"), &Cell::Bytes(bytes.clone()));
    assert!(shown(&rs, 0, "who").contains('@'), "CURRENT_USER is evaluated");
    assert!(shown(&rs, 0, "born").starts_with("20"));
    assert_eq!(shown(&rs, 1, "name"), "now()", "backquotes keep the text");
    assert!(shown(&rs, 1, "at").starts_with("20"));
    assert_eq!((shown(&rs, 2, "name").as_str(), shown(&rs, 2, "mood").as_str()), ("nobody", "ok"));
    assert_eq!(value(&rs, 2, "note"), &Cell::Null);

    let id = shown(&rs, 0, "id");
    save(
        &mut c,
        &db,
        "t",
        vec![update(
            &id,
            &[("who", typed("uuid()", Input::Text)), ("mood", default()), ("flags", typed("3", Input::Bit)), ("tags", text(""))],
        )],
    )
    .await;
    let rs = browse(&mut c, &db, "t").await;
    assert_eq!(shown(&rs, 0, "who").len(), 36);
    assert_eq!((shown(&rs, 0, "mood").as_str(), shown(&rs, 0, "tags").as_str()), ("ok", ""));
    assert_eq!(value(&rs, 0, "flags"), &Cell::Bytes(vec![0, 3]));
    // A binary key finds its row.
    let key = vec![("raw".to_string(), value(&rs, 0, "raw").clone())];
    c.apply_changes(&db, "t", &[RowChange::Update { key, set: vec![("pid".into(), text("1"))] }], false).await.unwrap();

    search_and_export(&mut c, &db, "t").await;
    run(&mut c, &format!("DROP DATABASE `{db}`")).await;
    drop(c);
    s.disconnect().await;
}

#[tokio::test]
async fn mysql_grid_edits() {
    mysql("SQLVANTA_TEST_MYSQL_URL").await;
}

#[tokio::test]
async fn mariadb_grid_edits() {
    mysql("SQLVANTA_TEST_MARIADB_URL").await;
}

#[tokio::test]
async fn postgres_grid_edits() {
    let Some(s) = server("SQLVANTA_TEST_POSTGRES_URL", EngineKind::Postgres).await else { return };
    let schema = unique();
    let mut c = s.conn().await.unwrap();
    run(&mut c, &format!("CREATE SCHEMA {schema}")).await;
    run(&mut c, &format!("CREATE TYPE {schema}.mood AS ENUM ('ok', 'it''s')")).await;
    run(
        &mut c,
        &format!(
            "CREATE TABLE {schema}.t (id serial PRIMARY KEY, name varchar(40) NOT NULL DEFAULT 'nobody', note text,\
             mood {schema}.mood DEFAULT 'ok', flags bit(4), raw bytea, at timestamp DEFAULT now(), who text)"
        ),
    )
    .await;
    let meta = c.table_meta(&schema, "t").await.unwrap();
    assert_eq!(kind(&meta, "mood"), EditKind::Enum(vec!["ok".into(), "it's".into()]));
    assert_eq!((kind(&meta, "flags"), kind(&meta, "raw")), (EditKind::Bit(4), EditKind::Blob));
    assert_eq!(kind(&meta, "at"), EditKind::DateTime);
    assert_eq!(c.server_now().await.unwrap().len(), 19);

    save(
        &mut c,
        &schema,
        "t",
        vec![
            insert(&[
                ("name", text("hello")),
                ("mood", text("it's")),
                ("flags", text("0101")),
                ("raw", typed("x'00ff'", Input::Binary)),
                ("who", typed("uuid()", Input::Text)),
                ("at", typed("now()", Input::Text)),
            ]),
            insert(&[("name", typed("`now()`", Input::Text))]),
            insert(&[("name", default()), ("note", Cell::Null)]),
        ],
    )
    .await;
    let rs = browse(&mut c, &schema, "t").await;
    assert_eq!((shown(&rs, 0, "mood").as_str(), shown(&rs, 0, "flags").as_str()), ("it's", "0101"));
    assert_eq!(value(&rs, 0, "raw"), &Cell::Bytes(vec![0, 255]));
    assert_eq!(shown(&rs, 0, "who").len(), 36);
    assert_eq!(shown(&rs, 1, "name"), "now()");
    assert_eq!(shown(&rs, 2, "name"), "nobody");

    let id = shown(&rs, 0, "id");
    save(&mut c, &schema, "t", vec![update(&id, &[("name", default()), ("who", typed("CURRENT_USER", Input::Text))])]).await;
    let rs = browse(&mut c, &schema, "t").await;
    assert_eq!(shown(&rs, 0, "name"), "nobody");
    assert!(!shown(&rs, 0, "who").is_empty());
    save(&mut c, &schema, "t", vec![update(&id, &[("name", text("hello"))])]).await;
    search_and_export(&mut c, &schema, "t").await;
    run(&mut c, &format!("DROP SCHEMA {schema} CASCADE")).await;
    drop(c);
    s.disconnect().await;
}

#[tokio::test]
async fn sql_server_grid_edits() {
    let Some(s) = server("SQLVANTA_TEST_MSSQL_URL", EngineKind::SqlServer).await else { return };
    let db = unique();
    let mut c = s.conn().await.unwrap();
    run(&mut c, &format!("CREATE DATABASE [{db}]")).await;
    run(
        &mut c,
        &format!(
            "CREATE TABLE [{db}].dbo.t (id int IDENTITY PRIMARY KEY, name nvarchar(40) NOT NULL DEFAULT 'nobody',\
             note nvarchar(max), flags bit, raw varbinary(8), doc varbinary(max), at datetime2 DEFAULT SYSDATETIME(), who nvarchar(128))"
        ),
    )
    .await;
    let meta = c.table_meta(&db, "t").await.unwrap();
    assert_eq!((kind(&meta, "raw"), kind(&meta, "doc"), kind(&meta, "note")), (EditKind::Binary, EditKind::Blob, EditKind::Long));
    assert_eq!(kind(&meta, "at"), EditKind::DateTime);
    assert_eq!(c.server_now().await.unwrap().len(), 19);

    save(
        &mut c,
        &db,
        "t",
        vec![
            insert(&[
                ("name", text("hello")),
                ("flags", text("1")),
                ("raw", typed("x'00ff'", Input::Binary)),
                ("who", typed("uuid()", Input::Text)),
                ("at", typed("getdate()", Input::Text)),
            ]),
            insert(&[("name", typed("`now()`", Input::Text))]),
            insert(&[("name", default()), ("note", Cell::Null), ("raw", Cell::Null)]),
        ],
    )
    .await;
    let rs = browse(&mut c, &db, "t").await;
    assert_eq!(value(&rs, 0, "raw"), &Cell::Bytes(vec![0, 255]));
    assert_eq!(shown(&rs, 0, "who").len(), 36);
    assert_eq!(shown(&rs, 1, "name"), "now()");
    assert_eq!(shown(&rs, 2, "name"), "nobody");

    let id = shown(&rs, 0, "id");
    save(&mut c, &db, "t", vec![update(&id, &[("name", default()), ("raw", Cell::Null), ("who", typed("now()", Input::Text))])]).await;
    let rs = browse(&mut c, &db, "t").await;
    assert_eq!(shown(&rs, 0, "name"), "nobody");
    assert_eq!(value(&rs, 0, "raw"), &Cell::Null);
    save(&mut c, &db, "t", vec![update(&id, &[("name", text("hello"))])]).await;
    search_and_export(&mut c, &db, "t").await;
    run(&mut c, &format!("USE master; ALTER DATABASE [{db}] SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE [{db}]")).await;
    drop(c);
    s.disconnect().await;
}

#[tokio::test]
async fn sqlite_grid_edits() {
    let dir = tempfile::tempdir().unwrap();
    let profile = ConnectionProfile {
        engine: EngineKind::Sqlite,
        host: dir.path().join("g.db").to_string_lossy().into_owned(),
        port: 0,
        username: String::new(),
        ..Default::default()
    };
    let s = Session::connect(profile, None).await.unwrap();
    let mut c = s.conn().await.unwrap();
    run(
        &mut c,
        "CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT NOT NULL DEFAULT 'nobody', note TEXT, raw BLOB,\
         at DATETIME DEFAULT CURRENT_TIMESTAMP, who TEXT, born DATE)",
    )
    .await;
    let meta = c.table_meta("main", "t").await.unwrap();
    assert_eq!((kind(&meta, "raw"), kind(&meta, "born"), kind(&meta, "at")), (EditKind::Blob, EditKind::Date, EditKind::DateTime));
    assert_eq!(c.server_now().await.unwrap().len(), 19);

    save(
        &mut c,
        "main",
        "t",
        vec![
            insert(&[("name", text("hello")), ("raw", typed("x'00ff'", Input::Binary)), ("who", typed("current_date", Input::Text))]),
            insert(&[("name", typed("`now()`", Input::Text)), ("at", typed("now()", Input::Text))]),
            insert(&[("name", default()), ("note", Cell::Null)]),
            insert(&[("name", default())]),
        ],
    )
    .await;
    let rs = browse(&mut c, "main", "t").await;
    assert_eq!(value(&rs, 0, "raw"), &Cell::Bytes(vec![0, 255]));
    assert_eq!(shown(&rs, 0, "who").len(), 10);
    assert_eq!(shown(&rs, 1, "name"), "now()");
    assert_eq!((shown(&rs, 2, "name").as_str(), shown(&rs, 3, "name").as_str()), ("nobody", "nobody"));

    save(&mut c, "main", "t", vec![update("1", &[("name", default()), ("at", default()), ("who", text("x"))])]).await;
    let rs = browse(&mut c, "main", "t").await;
    assert_eq!((shown(&rs, 0, "name").as_str(), shown(&rs, 0, "who").as_str()), ("nobody", "x"));
    assert!(shown(&rs, 0, "at").starts_with("20"));
    // UUID() does not exist in SQLite: refused, nothing saved.
    let bad = update("1", &[("who", typed("uuid()", Input::Text))]);
    assert!(c.apply_changes("main", "t", &[bad], false).await.is_err());
    save(&mut c, "main", "t", vec![update("1", &[("name", text("hello"))])]).await;
    search_and_export(&mut c, "main", "t").await;
}
