//! Integration tests against a real SQL Server. Set
//! `SQLVANTA_TEST_MSSQL_URL=sqlserver://sa:PASSWORD@127.0.0.1:14333/master`
//! (the account needs permission to create databases). Skipped when unset.

use std::panic::AssertUnwindSafe;

use futures_util::FutureExt;
use sqlvanta_core::dashboard::{names, Sampler, Snapshot, NOTE};
use sqlvanta_core::db::data::{BrowseRequest, Filter, FilterOp, RowChange};
use sqlvanta_core::db::meta::ObjectKind;
use sqlvanta_core::db::{CancelToken, Cell, ExecOptions, Flavor};
use sqlvanta_core::engine::{Connection, Session};
use sqlvanta_core::profile::{ConnectionProfile, EngineKind};

fn target() -> Option<(ConnectionProfile, Option<String>)> {
    let url = std::env::var("SQLVANTA_TEST_MSSQL_URL").ok()?;
    let (profile, password) = ConnectionProfile::from_url("mssql-test", &url).expect("valid URL");
    assert_eq!(profile.engine, EngineKind::SqlServer);
    Some((profile, password))
}

async fn run(c: &mut Connection, sql: &str) -> Vec<sqlvanta_core::db::StatementOutcome> {
    let out = c.execute_script(sql, &ExecOptions::default(), &CancelToken::new(), |_, _| {}).await;
    for o in &out {
        assert!(o.ok(), "statement failed: {}\n{}", o.sql, o.error.clone().unwrap_or_default());
    }
    out
}

fn text(c: &Cell) -> String {
    c.as_text().unwrap_or_default()
}

#[tokio::test]
async fn sql_server_end_to_end() {
    let Some((profile, password)) = target() else {
        eprintln!("SQLVANTA_TEST_MSSQL_URL not set: skipping");
        return;
    };
    let report = Session::test(&profile, password.as_deref()).await.expect("test connection");
    assert_eq!(report.info.flavor, Flavor::SqlServer);
    assert!(report.info.major >= 13, "version {}", report.info.version);

    // A wrong password must be reported as a server error, not a panic.
    let bad = Session::test(&profile, Some("definitely-wrong-password")).await;
    assert!(bad.is_err());

    let session = Session::connect(profile.clone(), password.as_deref()).await.expect("connect");
    assert_eq!(session.kind(), sqlvanta_core::profile::EngineKind::SqlServer);
    let mut c = session.dedicated(0).await.expect("connection");
    assert!(c.id() > 0);

    let db = format!("sqlvanta_it_{}", std::process::id());
    let _ = c.execute_script(&format!("DROP DATABASE IF EXISTS [{db}]"), &ExecOptions::default(), &CancelToken::new(), |_, _| {}).await;
    run(&mut c, &format!("CREATE DATABASE [{db}]")).await;

    let result = AssertUnwindSafe(async {
        // Multi-batch script with GO, a procedure, a schema and an FK.
        let script = format!(
            "USE [{db}]\nGO\n\
             CREATE SCHEMA hr\nGO\n\
             CREATE TABLE dbo.teams (id INT IDENTITY(1,1) PRIMARY KEY, name NVARCHAR(100) NOT NULL UNIQUE)\n\
             CREATE TABLE dbo.users (\n  id INT IDENTITY(1,1) NOT NULL,\n  team_id INT NULL,\n  email NVARCHAR(200) NOT NULL,\n  \
             score DECIMAL(10,2) NOT NULL CONSTRAINT DF_users_score DEFAULT 0,\n  born DATE NULL,\n  created_at DATETIME2 NOT NULL DEFAULT SYSUTCDATETIME(),\n  \
             guid UNIQUEIDENTIFIER NULL,\n  flag BIT NOT NULL DEFAULT 1,\n  blob VARBINARY(10) NULL,\n  total AS (score * 2),\n  \
             CONSTRAINT PK_users PRIMARY KEY (id),\n  CONSTRAINT FK_users_team FOREIGN KEY (team_id) REFERENCES dbo.teams (id) ON DELETE SET NULL,\n  \
             CONSTRAINT CK_users_score CHECK (score >= 0))\n\
             CREATE INDEX ix_users_email ON dbo.users (email DESC)\n\
             CREATE TABLE hr.staff (id INT NOT NULL PRIMARY KEY, name NVARCHAR(50) NULL)\nGO\n\
             CREATE VIEW dbo.v_users AS SELECT id, email FROM dbo.users\nGO\n\
             CREATE PROCEDURE dbo.add_user @email NVARCHAR(200) AS BEGIN INSERT INTO dbo.users (email) VALUES (@email); SELECT SCOPE_IDENTITY() AS new_id; END\nGO\n\
             CREATE FUNCTION dbo.double_it (@x INT) RETURNS INT AS BEGIN RETURN @x * 2 END\nGO\n\
             CREATE TRIGGER dbo.trg_users ON dbo.users AFTER INSERT, UPDATE AS BEGIN SET NOCOUNT ON; END\nGO\n\
             INSERT INTO dbo.teams (name) VALUES (N'Platform'), (N'Data')\n\
             INSERT INTO dbo.users (team_id, email, score, born, guid, blob) VALUES \
               (1, N'ada@example.com', 98.5, '1815-12-10', 'DDDDDDDD-0000-0000-0000-000000000001', 0x0102), \
               (2, N'alan@example.com', 97.25, NULL, NULL, NULL), \
               (NULL, N'grace@example.com', 99, NULL, NULL, NULL)\nGO\n\
             EXEC dbo.add_user N'linus@example.com'\nGO\n\
             SELECT dbo.double_it(21) AS answer; SELECT id, email FROM dbo.users ORDER BY id\n"
        );
        let out = run(&mut c, &script).await;
        assert_eq!(out.len(), 10, "one outcome per batch");
        // INSERT affected rows come from @@ROWCOUNT.
        assert_eq!(out[7].affected_rows, 3, "outcomes: {:?}", out.iter().map(|o| (o.line, o.affected_rows)).collect::<Vec<_>>());
        // EXEC returned its result set; the last batch returned two.
        assert_eq!(out[8].result_sets.len(), 1);
        assert_eq!(out[8].result_sets[0].rows[0][0], Cell::Text("4".into()), "SCOPE_IDENTITY() is DECIMAL(38,0)");
        let last = out.last().unwrap();
        assert_eq!(last.result_sets.len(), 2);
        assert_eq!(last.result_sets[0].rows[0][0], Cell::Int(42));
        assert_eq!(last.result_sets[1].rows.len(), 4);
        assert_eq!(last.result_sets[1].columns[1].type_name, "NVARCHAR");
        assert!(last.result_sets[0].columns[0].numeric);

        // Errors carry the server number and stop the script by default.
        let bad = c
            .execute_script("SELECT 1 AS ok\nGO\nSELECT * FROM missing_table\nGO\nSELECT 2", &ExecOptions::default(), &CancelToken::new(), |_, _| {})
            .await;
        assert_eq!(bad.len(), 2);
        assert!(bad[0].ok());
        assert_eq!(bad[1].error_code, Some(208));
        let cont = c
            .execute_script("SELECT * FROM missing_table\nGO\nSELECT 2", &ExecOptions { stop_on_error: false, ..Default::default() }, &CancelToken::new(), |_, _| {})
            .await;
        assert_eq!(cont.len(), 2);
        // Read-only mode rejects writes before sending them.
        let ro = c
            .execute_script("DELETE FROM dbo.users", &ExecOptions { read_only: true, ..Default::default() }, &CancelToken::new(), |_, _| {})
            .await;
        assert!(ro[0].error.as_deref().unwrap_or("").contains("read-only"));
        // Row limit.
        let lim = c
            .execute_script("SELECT id FROM dbo.users", &ExecOptions { row_limit: 2, ..Default::default() }, &CancelToken::new(), |_, _| {})
            .await;
        assert!(lim[0].result_sets[0].truncated);
        assert_eq!(lim[0].result_sets[0].rows.len(), 2);
        assert_eq!(lim[0].result_sets[0].total_rows, 4);
        // GO with a count repeats the batch; progress reports every run.
        let mut progress = Vec::new();
        let rep = c
            .execute_script("SELECT 1\nGO 3", &ExecOptions::default(), &CancelToken::new(), |d, t| progress.push((d, t)))
            .await;
        assert_eq!(rep.len(), 3);
        assert_eq!(progress.last(), Some(&(3, 3)));
        // Value types.
        let v = run(&mut c, "SELECT CAST(1.50 AS DECIMAL(5,2)) AS d, CAST('2024-05-06' AS DATE) AS dt, CAST('2024-05-06 07:08:09.123' AS DATETIME2) AS dt2, CAST(NEWID() AS NVARCHAR(40)) AS g, CAST(1 AS BIT) AS b, 0xCAFE AS bin, CAST(NULL AS INT) AS n").await;
        let row = &v[0].result_sets[0].rows[0];
        assert_eq!(row[0], Cell::Text("1.50".into()));
        assert_eq!(row[1], Cell::Text("2024-05-06".into()));
        assert_eq!(row[2], Cell::Text("2024-05-06 07:08:09.123".into()));
        assert_eq!(row[4], Cell::Int(1));
        assert_eq!(row[5], Cell::Bytes(vec![0xCA, 0xFE]));
        assert_eq!(row[6], Cell::Null);

        // Session state: USE and current database.
        assert_eq!(c.current_database().await.unwrap().as_deref(), Some(db.as_str()));
        c.use_database("master").await.unwrap();
        assert_eq!(c.current_database().await.unwrap().as_deref(), Some("master"));

        // Metadata works from any database context.
        let dbs = c.list_databases().await.unwrap();
        assert!(dbs.iter().any(|d| d.name == db));
        let objs = c.list_objects(&db).await.unwrap();
        let names: Vec<&str> = objs.tables.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, vec!["teams", "users", "hr.staff"]);
        assert_eq!(objs.tables.iter().find(|t| t.name == "users").unwrap().rows, 4);
        assert!(objs.tables.iter().find(|t| t.name == "users").unwrap().data_length > 0);
        assert_eq!(objs.views, vec!["v_users"]);
        assert_eq!(objs.procedures.len(), 1);
        assert_eq!(objs.procedures[0].name, "add_user");
        assert_eq!(objs.functions[0].name, "double_it");
        assert_eq!(objs.functions[0].returns, "int");
        assert_eq!(objs.triggers.len(), 1);
        assert_eq!(objs.triggers[0].table, "users");
        assert_eq!(objs.triggers[0].timing, "AFTER");
        assert!(objs.triggers[0].event.contains("INSERT") && objs.triggers[0].event.contains("UPDATE"));

        let cols = c.columns(&db, "users").await.unwrap();
        assert_eq!(cols.len(), 10);
        assert_eq!(cols[0].name, "id");
        assert_eq!(cols[0].key, "PRI");
        assert!(cols[0].is_auto_increment());
        assert_eq!(cols[2].column_type, "nvarchar(200)");
        assert_eq!(cols[3].column_type, "decimal(10,2)");
        assert_eq!(cols[3].default.as_deref(), Some("0"));
        assert!(cols[1].nullable && !cols[2].nullable);
        let total = cols.iter().find(|c| c.name == "total").unwrap();
        assert!(total.is_generated());
        assert!(total.generation_expression.contains("score"));
        let staff = c.columns(&db, "hr.staff").await.unwrap();
        assert_eq!(staff.len(), 2);
        let all = c.all_columns(&db).await.unwrap();
        assert!(all.contains_key("users") && all.contains_key("hr.staff") && all.contains_key("v_users"));

        let idx = c.indexes(&db, "users").await.unwrap();
        assert!(idx[0].is_primary());
        assert_eq!(idx[0].columns[0].name, "id");
        let ix = idx.iter().find(|i| i.name == "ix_users_email").unwrap();
        assert!(!ix.unique && ix.columns[0].descending);
        let fks = c.foreign_keys(&db, "users").await.unwrap();
        assert_eq!(fks.len(), 1);
        assert_eq!(fks[0].ref_table, "teams");
        assert_eq!(fks[0].on_delete, "SET NULL");
        assert_eq!(fks[0].on_update, "NO ACTION");
        assert_eq!(c.all_foreign_keys(&db).await.unwrap().len(), 1);
        let checks = c.check_constraints(&db, "users").await.unwrap();
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].clause, "[score]>=(0)");
        assert_eq!(c.primary_key(&db, "users").await.unwrap(), vec!["id"]);
        assert_eq!(c.primary_key(&db, "hr.staff").await.unwrap(), vec!["id"]);

        let create_users = c.show_create(ObjectKind::Table, &db, "users").await.unwrap();
        assert!(create_users.contains("CREATE TABLE [") && create_users.contains("IDENTITY(1,1)"), "{create_users}");
        assert!(c.show_create(ObjectKind::View, &db, "v_users").await.unwrap().contains("CREATE VIEW"));
        assert!(c.show_create(ObjectKind::Procedure, &db, "add_user").await.unwrap().contains("CREATE PROCEDURE"));
        assert!(c.show_create(ObjectKind::Function, &db, "double_it").await.unwrap().contains("RETURNS INT"));
        assert!(c.show_create(ObjectKind::Trigger, &db, "trg_users").await.unwrap().contains("CREATE TRIGGER"));
        assert!(c.show_create(ObjectKind::Event, &db, "x").await.is_err());

        // Browse: filter, sort, paging.
        let mut req = BrowseRequest { db: db.clone(), table: "users".into(), limit: 2, ..Default::default() };
        req.order_by = vec![("email".into(), true)];
        let p = c.browse(&req).await.unwrap();
        assert_eq!(p.total, 4);
        assert_eq!(p.result.rows.len(), 2);
        assert_eq!(p.key_columns, vec!["id"]);
        let email = p.result.column_index("email").unwrap();
        assert_eq!(text(&p.result.rows[0][email]), "linus@example.com");
        assert_eq!(p.result.single_source_table(), Some((db.clone(), "users".to_string())));
        req.offset = 2;
        let p2 = c.browse(&req).await.unwrap();
        assert_eq!(text(&p2.result.rows[0][email]), "alan@example.com");
        req.offset = 0;
        req.order_by.clear();
        req.filters = vec![Filter { column: "email".into(), op: FilterOp::Contains, value: "example".into() }, Filter { column: "score".into(), op: FilterOp::Greater, value: "98".into() }];
        let p3 = c.browse(&req).await.unwrap();
        assert_eq!(p3.total, 2);
        req.filters = vec![Filter { column: "team_id".into(), op: FilterOp::IsNull, value: String::new() }];
        req.raw_where = "email LIKE N'g%'".into();
        let p4 = c.browse(&req).await.unwrap();
        assert_eq!(p4.total, 1);
        // Schema-qualified table.
        let sp = c.browse(&BrowseRequest { db: db.clone(), table: "hr.staff".into(), limit: 10, ..Default::default() }).await.unwrap();
        assert_eq!(sp.total, 0);

        // apply_changes: insert / update / delete.
        let rep = c
            .apply_changes(
                &db,
                "hr.staff",
                &[
                    RowChange::Insert { values: vec![("id".into(), Cell::Int(1)), ("name".into(), Cell::Text("O'Brien".into()))] },
                    RowChange::Insert { values: vec![("id".into(), Cell::Int(2)), ("name".into(), Cell::Null)] },
                ],
                false,
            )
            .await
            .unwrap();
        assert_eq!(rep.inserted, 2);
        let rep = c
            .apply_changes(
                &db,
                "users",
                &[RowChange::Insert { values: vec![("email".into(), Cell::Text("new@example.com".into()))] }],
                false,
            )
            .await
            .unwrap();
        assert_eq!(rep.inserted, 1);
        assert!(matches!(rep.insert_ids[0], Some(id) if id > 0));
        let rep = c
            .apply_changes(
                &db,
                "hr.staff",
                &[
                    RowChange::Update { key: vec![("id".into(), Cell::Int(1))], set: vec![("name".into(), Cell::Text("Brian".into()))] },
                    RowChange::Update { key: vec![("id".into(), Cell::Int(2))], set: vec![("name".into(), Cell::Text("Two".into()))] },
                ],
                false,
            )
            .await
            .unwrap();
        assert_eq!(rep.updated, 2);
        // Null-safe whole-row matching.
        c.apply_changes(&db, "hr.staff", &[RowChange::Update { key: vec![("id".into(), Cell::Int(2)), ("name".into(), Cell::Text("Two".into()))], set: vec![("name".into(), Cell::Null)] }], true)
            .await
            .unwrap();
        c.apply_changes(&db, "hr.staff", &[RowChange::Delete { key: vec![("id".into(), Cell::Int(2)), ("name".into(), Cell::Null)] }], true)
            .await
            .unwrap();
        // A change matching 0 rows rolls everything back.
        let err = c
            .apply_changes(
                &db,
                "hr.staff",
                &[
                    RowChange::Insert { values: vec![("id".into(), Cell::Int(3)), ("name".into(), Cell::Text("rolled back".into()))] },
                    RowChange::Delete { key: vec![("id".into(), Cell::Int(999))] },
                ],
                false,
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("matched 0 rows"), "{err}");
        let after = c.browse(&BrowseRequest { db: db.clone(), table: "hr.staff".into(), limit: 10, ..Default::default() }).await.unwrap();
        assert_eq!(after.total, 1, "the failed batch must not leave rows behind");
        // A constraint violation rolls back and leaves the connection usable.
        assert!(c
            .apply_changes(&db, "hr.staff", &[RowChange::Insert { values: vec![("id".into(), Cell::Int(1))] }], false)
            .await
            .is_err());
        assert_eq!(c.current_database().await.unwrap().as_deref(), Some("master"));
        let preview = c.preview_changes(&db, "hr.staff", &[RowChange::Delete { key: vec![("id".into(), Cell::Text("7".into()))] }], false, &["id".to_string()]);
        assert_eq!(preview, format!("DELETE FROM [{db}].[hr].[staff] WHERE [id] = 7;\n"));

        // Designer round trip: load, no-op diff, edit, apply, reload.
        let design = c.table_design(&db, "users").await.unwrap();
        assert!(c.design_sql(&db, Some(&design), &design).unwrap().is_empty(), "unchanged design must produce no SQL");
        let mut edited = design.clone();
        edited.columns.iter_mut().find(|c| c.name == "email").unwrap().data_type = "nvarchar(300)".into();
        let born = edited.columns.iter_mut().find(|c| c.name == "born").unwrap();
        born.name = "birthday".into();
        edited.columns.push(sqlvanta_core::db::ddl::ColumnDef {
            name: "nick".into(),
            data_type: "nvarchar(30)".into(),
            nullable: true,
            default: sqlvanta_core::db::ddl::DefaultValue::Literal("n/a".into()),
            ..Default::default()
        });
        edited.columns.retain(|c| c.name != "blob");
        let stmts = c.design_sql(&db, Some(&design), &edited).unwrap();
        assert!(!stmts.is_empty());
        for st in &stmts {
            run(&mut c, st).await;
        }
        let reloaded = c.table_design(&db, "users").await.unwrap();
        let email = reloaded.columns.iter().find(|c| c.name == "email").unwrap();
        assert_eq!(email.data_type, "nvarchar(300)");
        assert!(reloaded.columns.iter().any(|c| c.name == "birthday"));
        assert!(!reloaded.columns.iter().any(|c| c.name == "blob" || c.name == "born"));
        let nick = reloaded.columns.iter().find(|c| c.name == "nick").unwrap();
        assert_eq!(nick.default, sqlvanta_core::db::ddl::DefaultValue::Literal("n/a".into()));
        assert!(reloaded.indexes.iter().any(|i| i.name == "ix_users_email"), "retyped column's index is recreated");
        assert!(reloaded.indexes.iter().any(|i| i.kind == sqlvanta_core::db::ddl::IndexKind::Primary));
        assert!(c.design_sql(&db, Some(&reloaded), &reloaded).unwrap().is_empty());
        // Default change on an existing column.
        let mut edited = reloaded.clone();
        edited.columns.iter_mut().find(|c| c.name == "nick").unwrap().default = sqlvanta_core::db::ddl::DefaultValue::Literal("none".into());
        for st in c.design_sql(&db, Some(&reloaded), &edited).unwrap() {
            run(&mut c, &st).await;
        }
        let again = c.table_design(&db, "users").await.unwrap();
        assert_eq!(again.columns.iter().find(|c| c.name == "nick").unwrap().default, sqlvanta_core::db::ddl::DefaultValue::Literal("none".into()));
        // Create a brand new table from a design.
        let mut newt = sqlvanta_core::db::ddl::TableDesign { name: "hr.audit".into(), ..Default::default() };
        newt.columns.push(sqlvanta_core::db::ddl::ColumnDef { name: "id".into(), data_type: "bigint".into(), nullable: false, auto_increment: true, ..Default::default() });
        newt.columns.push(sqlvanta_core::db::ddl::ColumnDef { name: "what".into(), data_type: "nvarchar(100)".into(), nullable: false, ..Default::default() });
        newt.indexes.push(sqlvanta_core::db::ddl::IndexDef { name: "PRIMARY".into(), kind: sqlvanta_core::db::ddl::IndexKind::Primary, parts: vec![sqlvanta_core::db::ddl::IndexPart { column: "id".into(), length: None, descending: false }], ..Default::default() });
        newt.indexes.push(sqlvanta_core::db::ddl::IndexDef { name: "ix_what".into(), kind: sqlvanta_core::db::ddl::IndexKind::Index, parts: vec![sqlvanta_core::db::ddl::IndexPart { column: "what".into(), length: None, descending: false }], ..Default::default() });
        for st in c.design_sql(&db, None, &newt).unwrap() {
            run(&mut c, &st).await;
        }
        assert_eq!(c.table_design(&db, "hr.audit").await.unwrap().indexes.len(), 2);

        // Explain (estimated plan; the statement is not executed).
        let plan = c.explain(&format!("SELECT * FROM [{db}].dbo.users WHERE id = 1")).await.unwrap();
        assert!(plan.column_index("PhysicalOp").is_some() && !plan.rows.is_empty());
        // The connection works normally afterwards (SHOWPLAN is off again).
        assert_eq!(run(&mut c, "SELECT 5 AS five").await[0].result_sets[0].rows[0][0], Cell::Int(5));
        assert!(c.explain_json("SELECT 1").await.is_err());

        // Process list and status.
        let pl = c.processlist().await.unwrap();
        assert!(pl.rows.iter().any(|r| r[0] == Cell::Int(c.id() as i64)), "own session must be listed");
        assert!(pl.column_index("INFO").is_some());
        let status = c.status().await.unwrap();
        assert!(status.iter().any(|(k, _)| k == "Uptime"));

        // Cancel from another connection kills the whole session.
        let mut victim = session.dedicated(0).await.unwrap();
        let vid = victim.id();
        let killer = session.cancel(vid);
        let (outcome, kr) = tokio::join!(
            async {
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                victim
                    .execute_script("WAITFOR DELAY '00:00:30'", &ExecOptions::default(), &CancelToken::new(), |_, _| {})
                    .await
            },
            async {
                tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
                killer.await
            }
        );
        kr.expect("kill");
        assert!(outcome[0].error.is_some(), "the killed statement must fail");

        // Client-side statement timeout.
        let mut timed = session.dedicated(1).await.unwrap();
        let t = timed
            .execute_script("WAITFOR DELAY '00:00:20'", &ExecOptions::default(), &CancelToken::new(), |_, _| {})
            .await;
        assert!(t[0].error.as_deref().unwrap_or("").contains("timed out"), "{:?}", t[0].error);
        let t2 = timed.execute_script("SELECT 1", &ExecOptions::default(), &CancelToken::new(), |_, _| {}).await;
        assert!(t2[0].error.is_some(), "a timed-out connection must be reopened");
    })
    .catch_unwind()
    .await;

    // Always drop the test database, then re-raise a failed assertion.
    let mut cleanup = session.conn().await.expect("cleanup connection");
    let _ = cleanup
        .execute_script(
            &format!("ALTER DATABASE [{db}] SET SINGLE_USER WITH ROLLBACK IMMEDIATE\nGO\nDROP DATABASE IF EXISTS [{db}]"),
            &ExecOptions::default(),
            &CancelToken::new(),
            |_, _| {},
        )
        .await;
    session.disconnect().await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

/// Which columns of a query result can be saved, and saving them.
#[tokio::test]
async fn sql_server_query_results_know_their_columns() {
    let Some((profile, password)) = target() else {
        eprintln!("SQLVANTA_TEST_MSSQL_URL not set: skipping");
        return;
    };
    let session = Session::connect(profile, password.as_deref()).await.expect("connect");
    let mut c = session.dedicated(0).await.expect("connection");
    let db = format!("sqlvanta_edit_{}", std::process::id());
    let _ = c.execute_script(&format!("DROP DATABASE IF EXISTS [{db}]"), &ExecOptions::default(), &CancelToken::new(), |_, _| {}).await;
    run(&mut c, &format!("CREATE DATABASE [{db}]")).await;

    let result = AssertUnwindSafe(async {
        run(
            &mut c,
            &format!(
                "USE [{db}]\nGO\n\
                 CREATE TABLE emp (id INT IDENTITY PRIMARY KEY, name NVARCHAR(20), mgr INT, up AS UPPER(name), rv ROWVERSION)\n\
                 CREATE TABLE other (id INT PRIMARY KEY, name NVARCHAR(20))\n\
                 CREATE TABLE pairs (a INT, b INT, v INT, PRIMARY KEY (a, b))\nGO\n\
                 CREATE VIEW v AS SELECT id, name AS label FROM emp\nGO\n\
                 INSERT INTO emp (name, mgr) VALUES (N'ada', NULL), (N'bob', 1)\n\
                 INSERT INTO other VALUES (1, N'one'), (2, N'two')"
            ),
        )
        .await;
        c.describe_results(true);

        // `org_name*` marks a key column; an empty string one that is read only.
        async fn columns(c: &mut Connection, sql: &str) -> Vec<String> {
            let out = run(c, sql).await;
            let cols = &out[0].result_sets[0].columns;
            cols.iter()
                .map(|m| match m.org_name.is_empty() {
                    true => String::new(),
                    false => format!("{}.{}{}", m.org_table, m.org_name, if m.primary_key { "*" } else { "" }),
                })
                .collect()
        }
        assert_eq!(columns(&mut c, "SELECT id, name AS n, name + N'!' AS loud, up FROM emp e").await, ["emp.id*", "emp.name", "", ""]);
        assert_eq!(columns(&mut c, "SELECT * FROM v ORDER BY id").await, ["emp.id*", "emp.name"]);
        assert_eq!(
            columns(&mut c, "SELECT e.id, e.name, o.name FROM emp e JOIN other o ON o.id = e.id").await,
            ["emp.id*", "emp.name", ""]
        );
        // Joined to itself: a value could belong to either row.
        assert_eq!(columns(&mut c, "SELECT e.id, m.name FROM emp e JOIN emp m ON m.id = e.mgr").await, ["", ""]);
        // A key that is only partly there, a union and a temporary table.
        assert_eq!(columns(&mut c, "SELECT a, v FROM pairs UNION ALL SELECT 1, 2").await, ["", ""]);
        assert_eq!(columns(&mut c, "SELECT v FROM pairs UNION SELECT 1").await, [""]);
        run(&mut c, "INSERT INTO pairs VALUES (1, 2, 3)").await;
        assert_eq!(columns(&mut c, "SELECT a, v FROM pairs").await, ["", ""]);
        assert_eq!(columns(&mut c, "SELECT b, v, a FROM pairs").await, ["pairs.b*", "pairs.v", "pairs.a*"]);
        assert_eq!(columns(&mut c, "SELECT * INTO #t FROM emp; SELECT id FROM #t").await, [""]);

        // What the grid would save hits exactly one row, inside a transaction
        // that stays usable after a query the server cannot describe.
        run(&mut c, "SET XACT_ABORT ON; BEGIN TRANSACTION").await;
        run(&mut c, "SELECT id FROM #t").await;
        let out = run(&mut c, "SELECT id, name FROM emp ORDER BY id").await;
        let meta = out[0].result_sets[0].columns[0].clone();
        let change = RowChange::Update { key: vec![("id".into(), Cell::Int(2))], set: vec![("name".into(), Cell::Text("bea".into()))] };
        let report = c.apply_changes_nested(&meta.schema, &meta.org_table, std::slice::from_ref(&change), false).await.expect("save");
        assert_eq!(report.updated, 1);
        run(&mut c, "COMMIT").await;
        let out = run(&mut c, "SELECT name FROM emp ORDER BY id").await;
        let names: Vec<String> = out[0].result_sets[0].rows.iter().map(|r| text(&r[0])).collect();
        assert_eq!(names, ["ada", "bea"]);
    })
    .catch_unwind()
    .await;

    let _ = run(&mut c, "IF @@TRANCOUNT > 0 ROLLBACK; USE master").await;
    run(&mut c, &format!("ALTER DATABASE [{db}] SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE [{db}]")).await;
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
}

/// The dashboard's packet figures follow real traffic, and a login without
/// VIEW SERVER STATE still gets them.
#[tokio::test]
async fn sql_server_dashboard_packets_and_permissions() {
    let Some((profile, password)) = target() else {
        eprintln!("SQLVANTA_TEST_MSSQL_URL not set: skipping");
        return;
    };
    let session = Session::connect(profile.clone(), password.as_deref()).await.expect("connect");
    let mut c = session.dedicated(0).await.expect("connection");

    let mut sampler = Sampler::new(4);
    let first = Snapshot::now(&c.status().await.unwrap());
    sampler.feed(first.clone());
    // 8 MB back to the client: about 2,000 packets of 4 KB.
    run(&mut c, "SELECT REPLICATE(CAST('x' AS VARCHAR(MAX)), 8000000)").await;
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    let now = Snapshot::now(&c.status().await.unwrap());
    let secs = now.elapsed_since(&first);
    let metrics = sampler.feed(now).to_vec();
    for m in &metrics {
        println!("{}: {}", m.name, m.display());
    }
    let get = |name: &str| metrics.iter().find(|m| m.name == name).unwrap_or_else(|| panic!("{name}: {metrics:?}")).value;
    assert!(get(names::PACKETS_OUT_PER_SEC) * secs >= 240.0);
    assert!(get(names::PACKETS_IN_PER_SEC) > 0.0);
    assert!(get(names::CONNECTIONS) >= 1.0);
    assert!(get(names::TRANSACTIONS_PER_SEC) >= 0.0);
    get(names::BUFFER_HIT_RATIO);
    get(names::QUERIES_PER_SEC);

    let login = format!("sqlvanta_dash_{}", std::process::id());
    let secret = format!("Aa1!{}", uuid::Uuid::new_v4().simple());
    run(&mut c, &format!("CREATE LOGIN [{login}] WITH PASSWORD = '{secret}'")).await;
    let result = AssertUnwindSafe(async {
        let mut low = profile.clone();
        low.username = login.clone();
        let low = Session::connect(low, Some(&secret)).await.expect("connect");
        let status = low.dedicated(0).await.expect("connection").status().await.expect("status without VIEW SERVER STATE");
        low.disconnect().await;
        status
    })
    .catch_unwind()
    .await;
    // The login's session takes a moment to go.
    for _ in 0..20 {
        let out = c.execute_script(&format!("DROP LOGIN [{login}]"), &ExecOptions::default(), &CancelToken::new(), |_, _| {}).await;
        if out.iter().all(|o| o.ok()) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    let status = result.unwrap_or_else(|p| std::panic::resume_unwind(p));
    let has = |name: &str| status.iter().any(|(k, _)| k == name);
    assert!(has("Packets_received") && has("Packets_sent") && has(NOTE), "{status:?}");
    assert!(!has("Uptime") && !has("Connections") && !has("User Connections"), "{status:?}");
    session.disconnect().await;
}
