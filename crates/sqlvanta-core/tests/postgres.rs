//! Integration tests against a live PostgreSQL server.
//!
//! Set `SQLVANTA_TEST_POSTGRES_URL=postgres://user:password@host:port/database`
//! (the database must contain the `teams` / `users` sample tables from
//! `docker/postgres/01-sample.sql`). Without it the tests are skipped.

use sqlvanta_core::dashboard::{names, Sampler, Snapshot};
use sqlvanta_core::db::data::{BrowseRequest, Filter, FilterOp, RowChange};
use sqlvanta_core::db::ddl::{ColumnDef, DefaultValue, IndexDef, IndexKind, IndexPart, TableDesign};
use sqlvanta_core::db::meta::ObjectKind;
use sqlvanta_core::db::{CancelToken, Cell, ExecOptions, Flavor};
use sqlvanta_core::engine::{Connection, Session};
use sqlvanta_core::profile::{ConnectionProfile, EngineKind, SslMode};
use sqlvanta_core::sql::text::table_use_problem;

fn decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn profile() -> Option<(ConnectionProfile, String)> {
    let url = match std::env::var("SQLVANTA_TEST_POSTGRES_URL") {
        Ok(u) if !u.is_empty() => u,
        _ => {
            println!("SQLVANTA_TEST_POSTGRES_URL not set: skipping PostgreSQL integration tests");
            return None;
        }
    };
    let rest = url.strip_prefix("postgres://").or_else(|| url.strip_prefix("postgresql://")).expect("postgres:// URL");
    let (auth, tail) = rest.rsplit_once('@').expect("user:password@host");
    let (user, password) = auth.split_once(':').unwrap_or((auth, ""));
    let (hostport, db) = tail.split_once('/').unwrap_or((tail, "postgres"));
    let (host, port) = hostport.split_once(':').unwrap_or((hostport, "5432"));
    let p = ConnectionProfile {
        name: "pg-test".into(),
        engine: EngineKind::Postgres,
        host: host.into(),
        port: port.parse().unwrap(),
        username: decode(user),
        database: decode(db),
        ssl_mode: SslMode::Preferred,
        ..Default::default()
    };
    Some((p, decode(password)))
}

async fn connect() -> Option<(Session, Connection)> {
    let (p, pw) = profile()?;
    let session = Session::connect(p, Some(&pw)).await.expect("connect");
    let conn = session.dedicated(0).await.expect("connection");
    // The browser lists schemas, so it starts in one, not in the database.
    assert_eq!(session.start_database(), "public");
    Some((session, conn))
}

#[tokio::test]
async fn connect_and_test() {
    let Some((p, pw)) = profile() else { return };
    let report = Session::test(&p, Some(&pw)).await.expect("test");
    assert_eq!(report.info.flavor, Flavor::Postgres);
    assert!(report.info.major >= 9, "version {:?}", report.info);
    let wrong = Session::test(&p, Some("definitely-wrong-password")).await;
    assert!(wrong.is_err());
    // Plain TCP also works (Disabled).
    let mut plain = p.clone();
    plain.ssl_mode = SslMode::Disabled;
    Session::test(&plain, Some(&pw)).await.expect("plain test");
}

#[tokio::test]
async fn schemas_and_objects() {
    let Some((session, mut c)) = connect().await else { return };
    let dbs = c.list_databases().await.unwrap();
    assert!(dbs.iter().any(|d| d.name == "public"));
    assert!(!dbs.iter().any(|d| d.name.starts_with("pg_toast")));
    let o = c.list_objects("public").await.unwrap();
    assert!(o.tables.iter().any(|t| t.name == "users"));
    assert!(o.tables.iter().any(|t| t.name == "teams"));
    assert!(o.views.iter().any(|v| v == "team_sizes"));
    let ddl = c.show_create(ObjectKind::Table, "public", "users").await.unwrap();
    assert!(ddl.starts_with("CREATE TABLE \"public\".\"users\""), "{ddl}");
    assert!(ddl.contains("FOREIGN KEY"), "{ddl}");
    let v = c.show_create(ObjectKind::View, "public", "team_sizes").await.unwrap();
    assert!(v.contains("CREATE OR REPLACE VIEW"), "{v}");
    assert_eq!(c.current_database().await.unwrap().as_deref(), Some("public"));
    c.use_database("information_schema").await.unwrap();
    assert_eq!(c.current_database().await.unwrap().as_deref(), Some("information_schema"));
    c.use_database("public").await.unwrap();
    assert!(!c.processlist().await.unwrap().columns.is_empty());
    assert!(!c.status().await.unwrap().is_empty());
    session.disconnect().await;
}

#[tokio::test]
async fn users_table_metadata() {
    let Some((_s, mut c)) = connect().await else { return };
    let cols = c.columns("public", "users").await.unwrap();
    let names: Vec<&str> = cols.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["id", "team_id", "email", "full_name", "score", "created_at"]);
    let id = &cols[0];
    assert_eq!(id.key, "PRI");
    assert!(id.is_auto_increment() && !id.nullable);
    assert_eq!(cols[2].column_type, "character varying(200)");
    assert_eq!(cols[4].column_type, "numeric(10,2)");
    assert_eq!(cols[4].default.as_deref(), Some("0"));
    assert!(cols[1].nullable);
    let all = c.all_columns("public").await.unwrap();
    assert!(all.contains_key("users") && all.contains_key("team_sizes"));

    let ix = c.indexes("public", "users").await.unwrap();
    assert!(ix[0].is_primary() && ix[0].columns[0].name == "id");
    assert!(ix.iter().any(|i| i.unique && i.columns[0].name == "email"));

    let fks = c.foreign_keys("public", "users").await.unwrap();
    assert_eq!(fks.len(), 1);
    assert_eq!(fks[0].columns, ["team_id"]);
    assert_eq!(fks[0].ref_table, "teams");
    assert_eq!(fks[0].ref_schema, "public");
    assert_eq!(fks[0].on_delete, "SET NULL");
    assert!(c.all_foreign_keys("public").await.unwrap().iter().any(|f| f.table == "users"));
    assert_eq!(c.primary_key("public", "users").await.unwrap(), ["id"]);
    assert!(c.check_constraints("public", "users").await.unwrap().is_empty());

    let design = c.table_design("public", "users").await.unwrap();
    assert_eq!(design.columns.len(), 6);
    assert!(design.columns[0].auto_increment);
    assert!(c.design_sql("public", Some(&design), &design).unwrap().is_empty());
}

#[tokio::test]
async fn scripts_with_dollar_quotes() {
    let Some((_s, mut c)) = connect().await else { return };
    let script = "\
        CREATE OR REPLACE FUNCTION pg_temp.sqlvanta_add(a int, b int) RETURNS int LANGUAGE plpgsql AS $$\n\
        BEGIN\n  RETURN a + b; -- ; inside\nEND;\n$$;\n\
        SELECT pg_temp.sqlvanta_add(2, 3) AS total, 'x;y' AS s;\n\
        SELECT 1 AS a, 2 AS b UNION ALL SELECT 3, 4;\n\
        SELECT * FROM nonexistent_table_xyz;\n\
        SELECT 99;";
    let opts = ExecOptions { stop_on_error: false, ..Default::default() };
    let mut progress = Vec::new();
    let out = c.execute_script(script, &opts, &CancelToken::new(), |d, t| progress.push((d, t))).await;
    assert_eq!(out.len(), 5);
    assert!(out[0].ok(), "{:?}", out[0].error);
    assert_eq!(out[1].result_sets[0].rows[0][0], Cell::Text("5".into()));
    assert!(out[1].result_sets[0].columns[0].numeric);
    assert_eq!(out[1].result_sets[0].rows[0][1], Cell::Text("x;y".into()));
    assert_eq!(out[2].result_sets[0].rows.len(), 2);
    let err = out[3].error.as_ref().unwrap();
    assert!(err.contains("42P01"), "{err}");
    assert!(out[4].ok());
    assert_eq!(progress.last(), Some(&(5, 5)));

    // stop_on_error stops after the failing statement.
    let out = c
        .execute_script("SELECT 1; SELECT * FROM nonexistent_table_xyz; SELECT 3", &ExecOptions::default(), &CancelToken::new(), |_, _| {})
        .await;
    assert_eq!(out.len(), 2);

    // Read-only mode rejects writes.
    let ro = ExecOptions { read_only: true, ..Default::default() };
    let out = c.execute_script("DELETE FROM users", &ro, &CancelToken::new(), |_, _| {}).await;
    assert!(out[0].error.is_some());

    // Editable single-table results carry their source table.
    let out =
        c.execute_script("SELECT id, email FROM public.users ORDER BY id", &ExecOptions::default(), &CancelToken::new(), |_, _| {}).await;
    let rs = &out[0].result_sets[0];
    assert_eq!(rs.single_source_table(), Some(("public".into(), "users".into())));
    assert!(rs.columns[0].primary_key);

    // Row limit truncates.
    let lim = ExecOptions { row_limit: 2, ..Default::default() };
    let out = c.execute_script("SELECT generate_series(1, 10) AS n", &lim, &CancelToken::new(), |_, _| {}).await;
    let rs = &out[0].result_sets[0];
    assert_eq!((rs.rows.len(), rs.total_rows, rs.truncated), (2, 10, true));

    // Empty result keeps its columns.
    let out = c.execute_script("SELECT id FROM users WHERE false", &ExecOptions::default(), &CancelToken::new(), |_, _| {}).await;
    assert_eq!(out[0].result_sets[0].columns.len(), 1);
    assert!(out[0].result_sets[0].rows.is_empty());

    // DML reports affected rows.
    let out = c
        .execute_script(
            "CREATE TEMP TABLE sqlvanta_tmp (a int); INSERT INTO sqlvanta_tmp SELECT generate_series(1, 4); DELETE FROM sqlvanta_tmp WHERE a > 2",
            &ExecOptions::default(),
            &CancelToken::new(),
            |_, _| {},
        )
        .await;
    assert_eq!(out[1].affected_rows, 4);
    assert_eq!(out[2].affected_rows, 2);
}

#[tokio::test]
async fn browse_filter_sort_page() {
    let Some((_s, mut c)) = connect().await else { return };
    let req = BrowseRequest {
        db: "public".into(),
        table: "users".into(),
        filters: vec![Filter { column: "email".into(), op: FilterOp::Contains, value: "@EXAMPLE".into() }],
        order_by: vec![("score".into(), true)],
        limit: 2,
        offset: 0,
        ..Default::default()
    };
    let page = c.browse(&req).await.unwrap();
    assert_eq!(page.total, 3);
    assert_eq!(page.key_columns, ["id"]);
    assert_eq!(page.result.rows.len(), 2);
    assert_eq!(page.result.rows[0][2], Cell::Text("grace@example.com".into()));
    let page2 = c.browse(&BrowseRequest { offset: 2, ..req.clone() }).await.unwrap();
    assert_eq!(page2.result.rows.len(), 1);
    assert_eq!(page2.result.rows[0][2], Cell::Text("alan@example.com".into()));
    // Typed comparison and NULL handling.
    let page = c
        .browse(&BrowseRequest {
            db: "public".into(),
            table: "users".into(),
            filters: vec![
                Filter { column: "score".into(), op: FilterOp::GreaterEq, value: "98".into() },
                Filter { column: "team_id".into(), op: FilterOp::IsNotNull, value: String::new() },
            ],
            raw_where: "full_name LIKE 'Ada%'".into(),
            limit: 10,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(page.total, 1);
    assert_eq!(page.result.rows[0][2], Cell::Text("ada@example.com".into()));
    assert_eq!(page.result.rows[0][1], Cell::Text("1".into()));
    let page = c
        .browse(&BrowseRequest {
            db: "public".into(),
            table: "users".into(),
            filters: vec![Filter { column: "team_id".into(), op: FilterOp::IsNull, value: String::new() }],
            limit: 10,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(page.result.rows.len(), 1);
    assert_eq!(page.result.rows[0][1], Cell::Null);
}

#[tokio::test]
async fn apply_changes_roundtrip() {
    let Some((_s, mut c)) = connect().await else { return };
    let setup = "DROP TABLE IF EXISTS public.sqlvanta_it_edit; \
        CREATE TABLE public.sqlvanta_it_edit (id serial PRIMARY KEY, name text, qty int, price numeric(8,2), ok boolean, at timestamptz, doc json); \
        CREATE TABLE public.sqlvanta_it_nokey (a int, b text)";
    let out = c.execute_script(setup, &ExecOptions::default(), &CancelToken::new(), |_, _| {}).await;
    assert!(out.iter().all(|o| o.ok()), "{:?}", out.iter().map(|o| &o.error).collect::<Vec<_>>());

    let t = |s: &str| Cell::Text(s.into());
    let report = c
        .apply_changes(
            "public",
            "sqlvanta_it_edit",
            &[
                RowChange::Insert {
                    values: vec![
                        ("name".into(), t("O'Brien")),
                        ("qty".into(), t("7")),
                        ("price".into(), t("12.50")),
                        ("ok".into(), t("true")),
                        ("at".into(), t("2024-05-01 10:00:00+00")),
                        ("doc".into(), t("{\"a\": 1}")),
                    ],
                },
                RowChange::Insert { values: vec![("name".into(), Cell::Null), ("qty".into(), Cell::Int(1))] },
            ],
            false,
        )
        .await
        .unwrap();
    assert_eq!(report.inserted, 2);

    let page = c
        .browse(&BrowseRequest {
            db: "public".into(),
            table: "sqlvanta_it_edit".into(),
            order_by: vec![("id".into(), false)],
            limit: 10,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(page.total, 2);
    let first_id = match &page.result.rows[0][0] {
        Cell::Text(s) => s.clone(),
        o => panic!("{o:?}"),
    };
    assert_eq!(page.result.rows[0][1], t("O'Brien"));
    assert_eq!(page.result.rows[0][3], t("12.50"));

    // Update by key (typed values sent as text).
    let report = c
        .apply_changes(
            "public",
            "sqlvanta_it_edit",
            &[RowChange::Update {
                key: vec![("id".into(), t(&first_id))],
                set: vec![("qty".into(), t("8")), ("price".into(), t("99.99")), ("ok".into(), t("false")), ("name".into(), Cell::Null)],
            }],
            false,
        )
        .await
        .unwrap();
    assert_eq!(report.updated, 1);
    let row = &c
        .browse(&BrowseRequest {
            db: "public".into(),
            table: "sqlvanta_it_edit".into(),
            filters: vec![Filter { column: "id".into(), op: FilterOp::Equals, value: first_id.clone() }],
            limit: 10,
            ..Default::default()
        })
        .await
        .unwrap()
        .result
        .rows[0];
    assert_eq!((&row[1], &row[2], &row[3], &row[4]), (&Cell::Null, &t("8"), &t("99.99"), &t("false")));

    // A stale key rolls everything back.
    let err = c
        .apply_changes(
            "public",
            "sqlvanta_it_edit",
            &[
                RowChange::Insert { values: vec![("name".into(), t("must-roll-back"))] },
                RowChange::Update { key: vec![("id".into(), t("-1"))], set: vec![("qty".into(), t("1"))] },
            ],
            false,
        )
        .await;
    assert!(err.is_err());
    let n = c
        .browse(&BrowseRequest { db: "public".into(), table: "sqlvanta_it_edit".into(), limit: 10, ..Default::default() })
        .await
        .unwrap()
        .total;
    assert_eq!(n, 2);

    // Delete by key.
    let report = c
        .apply_changes("public", "sqlvanta_it_edit", &[RowChange::Delete { key: vec![("id".into(), t(&first_id))] }], false)
        .await
        .unwrap();
    assert_eq!(report.deleted, 1);

    // Table without a key: whole-row matching with ctid.
    c.apply_changes(
        "public",
        "sqlvanta_it_nokey",
        &[
            RowChange::Insert { values: vec![("a".into(), t("1")), ("b".into(), Cell::Null)] },
            RowChange::Insert { values: vec![("a".into(), t("1")), ("b".into(), Cell::Null)] },
        ],
        true,
    )
    .await
    .unwrap();
    assert!(c.primary_key("public", "sqlvanta_it_nokey").await.unwrap().is_empty());
    let report = c
        .apply_changes(
            "public",
            "sqlvanta_it_nokey",
            &[RowChange::Update { key: vec![("a".into(), t("1")), ("b".into(), Cell::Null)], set: vec![("b".into(), t("changed"))] }],
            true,
        )
        .await
        .unwrap();
    assert_eq!(report.updated, 1);
    let page =
        c.browse(&BrowseRequest { db: "public".into(), table: "sqlvanta_it_nokey".into(), limit: 10, ..Default::default() }).await.unwrap();
    assert_eq!(page.total, 2);
    assert!(page.key_columns.is_empty());

    let preview = c.preview_changes(
        "public",
        "sqlvanta_it_edit",
        &[RowChange::Delete { key: vec![("id".into(), t("5"))] }],
        false,
        &["id".to_string()],
    );
    assert!(preview.contains("DELETE FROM \"public\".\"sqlvanta_it_edit\" WHERE \"id\" IS NOT DISTINCT FROM 5"));

    let _ = c
        .execute_script(
            "DROP TABLE public.sqlvanta_it_edit; DROP TABLE public.sqlvanta_it_nokey",
            &ExecOptions::default(),
            &CancelToken::new(),
            |_, _| {},
        )
        .await;
}

#[tokio::test]
async fn design_create_alter_roundtrip() {
    let Some((_s, mut c)) = connect().await else { return };
    let _ = c
        .execute_script(
            "DROP TABLE IF EXISTS public.sqlvanta_it_design; DROP TABLE IF EXISTS public.sqlvanta_it_design2",
            &ExecOptions::default(),
            &CancelToken::new(),
            |_, _| {},
        )
        .await;
    let col = |n: &str, ty: &str| ColumnDef { name: n.into(), data_type: ty.into(), nullable: true, ..Default::default() };
    let mut id = col("id", "integer");
    id.nullable = false;
    id.auto_increment = true;
    let mut email = col("email", "character varying(100)");
    email.nullable = false;
    email.comment = "Mail address".into();
    let mut team = col("team_id", "integer");
    team.default = DefaultValue::Literal("1".into());
    let design = TableDesign {
        name: "sqlvanta_it_design".into(),
        comment: "Designer test".into(),
        columns: vec![id, email, team, col("age", "integer")],
        indexes: vec![
            IndexDef {
                name: "sqlvanta_it_design_pkey".into(),
                kind: IndexKind::Primary,
                parts: vec![IndexPart { column: "id".into(), ..Default::default() }],
                ..Default::default()
            },
            IndexDef {
                name: "sqlvanta_it_design_email_key".into(),
                kind: IndexKind::Unique,
                parts: vec![IndexPart { column: "email".into(), ..Default::default() }],
                ..Default::default()
            },
            IndexDef {
                name: "sqlvanta_it_design_age_idx".into(),
                kind: IndexKind::Index,
                parts: vec![IndexPart { column: "age".into(), descending: true, length: None }],
                ..Default::default()
            },
        ],
        foreign_keys: vec![sqlvanta_core::db::ddl::ForeignKeyDef {
            name: "sqlvanta_it_design_team_fk".into(),
            columns: vec!["team_id".into()],
            ref_table: "teams".into(),
            ref_columns: vec!["id".into()],
            on_delete: "SET NULL".into(),
            ..Default::default()
        }],
        checks: vec![sqlvanta_core::db::ddl::CheckDef {
            name: "sqlvanta_it_design_age_ck".into(),
            clause: "age >= 0".into(),
            original_name: None,
        }],
        ..Default::default()
    };
    let run = |stmts: Vec<String>| stmts.join(";\n");
    let create = c.design_sql("public", None, &design).unwrap();
    let out = c.execute_script(&run(create), &ExecOptions::default(), &CancelToken::new(), |_, _| {}).await;
    assert!(out.iter().all(|o| o.ok()), "{:?}", out.iter().filter_map(|o| o.error.clone()).collect::<Vec<_>>());

    // Round trip: the loaded design generates no changes.
    let loaded = c.table_design("public", "sqlvanta_it_design").await.unwrap();
    assert_eq!(loaded.comment, "Designer test");
    assert_eq!(loaded.columns.len(), 4);
    assert!(loaded.columns[0].auto_increment);
    assert_eq!(loaded.columns[1].comment, "Mail address");
    assert_eq!(loaded.columns[2].default, DefaultValue::Literal("1".into()));
    assert_eq!(loaded.indexes.len(), 3);
    assert_eq!(loaded.foreign_keys.len(), 1);
    assert_eq!(loaded.checks.len(), 1);
    assert!(c.design_sql("public", Some(&loaded), &loaded).unwrap().is_empty());

    // Alter: rename + retype + default + nullability, drop a column and an
    // index, add a column and an index, rename the table.
    let mut new = loaded.clone();
    new.name = "sqlvanta_it_design2".into();
    new.columns[1].name = "mail".into();
    new.columns[1].data_type = "text".into();
    new.columns[1].comment = String::new();
    new.columns[2].default = DefaultValue::None;
    new.columns[2].nullable = false;
    new.columns[3].data_type = "bigint".into();
    new.columns.push(col("note", "text"));
    new.indexes.retain(|i| i.name != "sqlvanta_it_design_email_key");
    new.indexes.push(IndexDef {
        name: "sqlvanta_it_design_note_idx".into(),
        kind: IndexKind::Index,
        parts: vec![IndexPart { column: "note".into(), ..Default::default() }],
        ..Default::default()
    });
    new.foreign_keys.clear();
    new.checks.clear();
    let alter = c.design_sql("public", Some(&loaded), &new).unwrap();
    assert!(!alter.is_empty());
    let out = c.execute_script(&run(alter), &ExecOptions::default(), &CancelToken::new(), |_, _| {}).await;
    assert!(out.iter().all(|o| o.ok()), "{:?}", out.iter().filter_map(|o| o.error.clone()).collect::<Vec<_>>());

    let after = c.table_design("public", "sqlvanta_it_design2").await.unwrap();
    let names: Vec<&str> = after.columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["id", "mail", "team_id", "age", "note"]);
    assert_eq!(after.columns[1].data_type, "text");
    assert_eq!(after.columns[1].comment, "");
    assert!(!after.columns[2].nullable && after.columns[2].default == DefaultValue::None);
    assert_eq!(after.columns[3].data_type, "bigint");
    assert!(after.foreign_keys.is_empty() && after.checks.is_empty());
    assert!(after.indexes.iter().any(|i| i.name == "sqlvanta_it_design_note_idx"));
    assert!(!after.indexes.iter().any(|i| i.name == "sqlvanta_it_design_email_key"));
    assert!(c.design_sql("public", Some(&after), &after).unwrap().is_empty());

    let _ =
        c.execute_script("DROP TABLE IF EXISTS public.sqlvanta_it_design2", &ExecOptions::default(), &CancelToken::new(), |_, _| {}).await;
}

#[tokio::test]
async fn explain_and_routines() {
    let Some((session, mut c)) = connect().await else { return };
    let plan = c.explain("SELECT * FROM public.users WHERE id = 1").await.unwrap();
    assert!(!plan.rows.is_empty());
    let json = c.explain_json("SELECT * FROM public.users").await.unwrap();
    let v: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert!(v[0]["Plan"]["Node Type"].is_string());

    let setup = "CREATE OR REPLACE FUNCTION public.sqlvanta_it_fn(a int) RETURNS int LANGUAGE sql AS $$ SELECT a + 1 $$; \
        CREATE OR REPLACE PROCEDURE public.sqlvanta_it_proc() LANGUAGE plpgsql AS $$ BEGIN NULL; END $$; \
        CREATE TABLE IF NOT EXISTS public.sqlvanta_it_trg (a int); \
        CREATE OR REPLACE FUNCTION public.sqlvanta_it_trgfn() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$; \
        DROP TRIGGER IF EXISTS sqlvanta_it_trigger ON public.sqlvanta_it_trg; \
        CREATE TRIGGER sqlvanta_it_trigger BEFORE INSERT ON public.sqlvanta_it_trg FOR EACH ROW EXECUTE FUNCTION public.sqlvanta_it_trgfn()";
    let out = c.execute_script(setup, &ExecOptions::default(), &CancelToken::new(), |_, _| {}).await;
    assert!(out.iter().all(|o| o.ok()), "{:?}", out.iter().filter_map(|o| o.error.clone()).collect::<Vec<_>>());
    let o = c.list_objects("public").await.unwrap();
    assert!(o.functions.iter().any(|f| f.name == "sqlvanta_it_fn" && f.returns == "integer"));
    assert!(o.procedures.iter().any(|f| f.name == "sqlvanta_it_proc"));
    let trg = o.triggers.iter().find(|t| t.name == "sqlvanta_it_trigger").unwrap();
    assert_eq!((trg.table.as_str(), trg.timing.as_str(), trg.event.as_str()), ("sqlvanta_it_trg", "BEFORE", "INSERT"));
    assert!(c.show_create(ObjectKind::Function, "public", "sqlvanta_it_fn").await.unwrap().contains("CREATE OR REPLACE FUNCTION"));
    assert!(c.show_create(ObjectKind::Procedure, "public", "sqlvanta_it_proc").await.unwrap().contains("PROCEDURE"));
    assert!(c.show_create(ObjectKind::Trigger, "public", "sqlvanta_it_trigger").await.unwrap().contains("CREATE TRIGGER"));
    assert!(c.show_create(ObjectKind::Event, "public", "x").await.is_err());

    // Cancel a long statement from another connection.
    let mut long = session.dedicated(0).await.unwrap();
    let id = long.id();
    let s2 = session;
    let canceller = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(700)).await;
        s2.cancel(id).await.unwrap();
    });
    let cancel = CancelToken::new();
    let out = long.execute_script("SELECT pg_sleep(20)", &ExecOptions::default(), &cancel, |_, _| {}).await;
    canceller.await.unwrap();
    assert!(out[0].error.as_ref().unwrap().contains("57014"), "{:?}", out[0].error);

    let _ = c
        .execute_script(
            "DROP TABLE IF EXISTS public.sqlvanta_it_trg; DROP FUNCTION IF EXISTS public.sqlvanta_it_trgfn(); DROP FUNCTION IF EXISTS public.sqlvanta_it_fn(int); DROP PROCEDURE IF EXISTS public.sqlvanta_it_proc()",
            &ExecOptions::default(),
            &CancelToken::new(),
            |_, _| {},
        )
        .await;
}

/// With an SSH tunnel the profile shown to the user names the real server,
/// while every connection has to go to the tunnel's local port.
#[tokio::test]
async fn later_connections_stay_in_the_tunnel() {
    let Ok(url) = std::env::var("SQLVANTA_TEST_POSTGRES_URL") else { return };
    let (profile, password) = ConnectionProfile::from_url("pg-test", &url).expect("valid test url");
    let mut s = sqlvanta_core::engine::postgres::PgSession::connect(profile, password.as_deref()).await.expect("connect");
    s.profile.host = "server.invalid".into();
    let c = s.dedicated(0).await.expect("a second connection");
    s.cancel(c.id()).await.expect("cancel");
    s.conn_to("postgres").await.expect("a connection to another database");
}

/// PostgreSQL names no alias: a self-join is only visible in the statement.
#[tokio::test]
async fn a_self_join_cannot_be_saved_to() {
    let Some((_s, mut c)) = connect().await else { return };
    let opts = ExecOptions::default();
    let cancel = CancelToken::new();
    let sql = "CREATE TEMPORARY TABLE emp (id int PRIMARY KEY, name text, mgr int);\n\
               INSERT INTO emp VALUES (1, 'ada', NULL), (2, 'bob', 1);\n\
               SELECT e.id, m.name FROM emp e JOIN emp m ON m.id = e.mgr;\n\
               SELECT id, name FROM emp";
    let out = c.execute_script(sql, &opts, &cancel, |_, _| {}).await;
    assert!(out.iter().all(|o| o.ok()), "{:?}", out.iter().find_map(|o| o.error.clone()));
    let (join, plain) = (&out[2], &out[3]);
    // The server alone would let `name` be saved to the row of `e.id`.
    let cols = &join.result_sets[0].columns;
    assert!(cols.iter().all(|m| m.org_table == "emp") && cols[0].primary_key);
    assert!(table_use_problem(&join.sql, "emp").is_some());
    assert_eq!(table_use_problem(&plain.sql, "emp"), None);
}

/// The dashboard's rows and temp figures follow real work in the database.
#[tokio::test]
async fn dashboard_rates_under_load() {
    let Some((session, mut c)) = connect().await else { return };
    let mut sampler = Sampler::new(4);
    let first = Snapshot::now(&c.status().await.unwrap());
    sampler.feed(first.clone());

    // A session of its own: closing it hands its statistics to the server.
    // Not a temporary table: PostgreSQL drops the counts of one with it.
    let table = format!("sqlvanta_dash_{}", std::process::id());
    let mut load = session.dedicated(0).await.unwrap();
    for sql in [
        format!("CREATE TABLE {table} (n int, pad text)"),
        format!("INSERT INTO {table} SELECT g, repeat('x', 200) FROM generate_series(1, 50000) g"),
        "SET work_mem = '64kB'".to_string(),
        format!("SELECT count(*) FROM (SELECT * FROM {table} ORDER BY pad, n) s"),
    ] {
        let out = load.execute_script(&sql, &ExecOptions::default(), &CancelToken::new(), |_, _| {}).await;
        assert!(out.iter().all(|o| o.ok()), "{sql}: {out:?}");
    }
    drop(load);

    let grew = |now: &Snapshot, name: &str| now.get(name).unwrap() - first.get(name).unwrap();
    let mut now = first.clone();
    for _ in 0..60 {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        now = Snapshot::now(&c.status().await.unwrap());
        if grew(&now, "tup_inserted") >= 50_000.0 && grew(&now, "temp_bytes") > 0.0 {
            break;
        }
    }
    c.execute_script(&format!("DROP TABLE {table}"), &ExecOptions::default(), &CancelToken::new(), |_, _| {}).await;
    let secs = now.elapsed_since(&first);
    let metrics = sampler.feed(now).to_vec();
    let get = |name: &str| metrics.iter().find(|m| m.name == name).unwrap_or_else(|| panic!("{name}: {metrics:?}")).value;
    for m in &metrics {
        println!("{}: {}", m.name, m.display());
    }
    // 50,000 rows of some 230 bytes each were written, read and sorted.
    assert!(get(names::ROWS_INSERTED_PER_SEC) * secs >= 49_999.0);
    assert!(get(names::ROWS_RETURNED_PER_SEC) * secs >= 49_999.0);
    assert!(get(names::TEMP_WRITTEN_PER_SEC) * secs >= 5_000_000.0);
    assert!(get(names::CACHE_READ_PER_SEC) > 0.0);
    assert!(get(names::TRANSACTIONS_PER_SEC) > 0.0);
    assert!(metrics.iter().all(|m| m.name != names::BYTES_IN_PER_SEC && m.name != names::PACKETS_IN_PER_SEC));
}
