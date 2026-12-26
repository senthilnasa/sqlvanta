//! Copying an Oracle schema, or tables of it, into another schema: the copy is
//! compared with the source, and what must be refused is refused.
//!
//! Needs `SQLVANTA_TEST_ORACLE_URL` (a user that may create and drop users);
//! without it the tests are skipped. Every test makes its own users
//! `SV_OCPY_*` and drops them again.

use sqlvanta_core::backup::DumpObject;
use sqlvanta_core::compare::compare_databases;
use sqlvanta_core::compare::data::{Range, TablePlan, TableSpec};
use sqlvanta_core::compare::schema::SchemaCompareOptions;
use sqlvanta_core::copy::{copy_session, CopyOptions, CopyProgress, CopyStats};
use sqlvanta_core::db::meta::ObjectKind;
use sqlvanta_core::db::{CancelToken, Cell, ExecOptions};
use sqlvanta_core::engine::{Connection, Session};
use sqlvanta_core::profile::{ConnectionProfile, SslMode};

fn profile() -> Option<(ConnectionProfile, String)> {
    let Some(url) = std::env::var("SQLVANTA_TEST_ORACLE_URL").ok().filter(|u| !u.is_empty()) else {
        println!("SQLVANTA_TEST_ORACLE_URL not set: skipping");
        return None;
    };
    let (mut p, pw) = ConnectionProfile::from_url("oracle-copy-test", &url).expect("oracle:// URL");
    p.ssl_mode = SslMode::Disabled;
    Some((p, pw.expect("password in the URL")))
}

async fn try_run(c: &mut Connection, sql: &str) -> Result<(), String> {
    let out = c.execute_script(sql, &ExecOptions::default(), &CancelToken::new(), |_, _| {}).await;
    match out.iter().find(|o| o.error.is_some()) {
        Some(o) => Err(format!("{}: {}", o.sql, o.error.clone().unwrap_or_default())),
        None => Ok(()),
    }
}

async fn run(c: &mut Connection, sql: &str) {
    if let Err(e) = try_run(c, sql).await {
        panic!("{e}");
    }
}

async fn table(c: &mut Connection, sql: &str) -> Vec<Vec<String>> {
    let out = c.execute_script(sql, &ExecOptions::default(), &CancelToken::new(), |_, _| {}).await;
    let o = &out[out.len() - 1];
    assert!(o.error.is_none(), "{sql}: {:?}", o.error);
    o.result_sets[0].rows.iter().map(|r| r.iter().map(Cell::display).collect()).collect()
}

async fn scalar(c: &mut Connection, sql: &str) -> String {
    table(c, sql).await.first().map(|r| r[0].clone()).unwrap_or_default()
}

/// The users of one test, and the administrator that made them.
struct Users {
    profile: ConnectionProfile,
    secret: String,
    _admin: Session,
    a: Connection,
    names: Vec<String>,
}

const RIGHTS: &str = "CREATE SESSION, CREATE TABLE, CREATE VIEW, CREATE SEQUENCE, CREATE PROCEDURE, CREATE TRIGGER, \
                      CREATE SYNONYM, CREATE MATERIALIZED VIEW, CREATE TYPE";

impl Users {
    async fn new(names: &[&str]) -> Option<Users> {
        let (profile, pw) = profile()?;
        let admin = Session::connect(profile.clone(), Some(&pw)).await.expect("connect");
        let a = admin.conn().await.expect("admin connection");
        let secret = format!("Sv{}{}x1", std::process::id(), uuid::Uuid::new_v4().simple().to_string().get(..12).unwrap());
        let mut users = Users { profile, secret, _admin: admin, a, names: Vec::new() };
        for name in names {
            let _ = try_run(&mut users.a, &format!("DROP USER \"{name}\" CASCADE")).await;
            let secret = &users.secret;
            run(
                &mut users.a,
                &format!(
                    "CREATE USER \"{name}\" IDENTIFIED BY \"{secret}\" DEFAULT TABLESPACE users QUOTA UNLIMITED ON users;\n\
                     GRANT {RIGHTS} TO \"{name}\""
                ),
            )
            .await;
            users.names.push(name.to_string());
        }
        Some(users)
    }

    /// Another session of the administrator.
    async fn administrator(&self) -> Session {
        Session::connect(self.profile.clone(), Some(&profile().expect("URL").1)).await.expect("connect")
    }

    /// A connection as one of the users.
    async fn session(&self, name: &str) -> Session {
        let mut p = self.profile.clone();
        p.username = format!("\"{name}\"");
        Session::connect(p, Some(&self.secret)).await.expect("connect as the test user")
    }

    async fn drop_all(mut self) {
        for name in &self.names {
            let mut last = Ok(());
            for _ in 0..100 {
                last = try_run(&mut self.a, &format!("DROP USER \"{name}\" CASCADE")).await;
                // ORA-01940: closed sessions take a moment to go.
                if last.is_ok() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            }
            last.expect("drop the test user");
        }
    }
}

async fn try_copy(s: &Session, a: &str, t: &Session, b: &str, opts: &CopyOptions) -> sqlvanta_core::Result<CopyStats> {
    copy_session(s, a, t, b, opts, &mut |_| {}, &CancelToken::new()).await
}

async fn copy(s: &Session, a: &str, t: &Session, b: &str, opts: &CopyOptions) -> CopyStats {
    let stats = try_copy(s, a, t, b, opts).await.expect("copy");
    assert!(stats.ok() && !stats.aborted, "{:#?}\n{:?}", stats.failed, stats.warnings);
    stats
}

async fn refused(s: &Session, a: &str, t: &Session, b: &str, opts: &CopyOptions) -> String {
    match try_copy(s, a, t, b, opts).await {
        Err(e) => e.to_string(),
        Ok(stats) => panic!("the copy ran: {stats:?}"),
    }
}

fn pick(objects: &[(ObjectKind, &str)]) -> CopyOptions {
    CopyOptions {
        objects: Some(objects.iter().map(|(kind, n)| DumpObject { kind: *kind, name: n.to_string() }).collect()),
        ..Default::default()
    }
}

async fn assert_same_structure(s: &Session, a: &str, t: &Session, b: &str) {
    let diff = compare_databases(s, a, t, b, &SchemaCompareOptions::default()).await.expect("compare");
    assert!(diff.is_identical(), "structure differs:\n{}", diff.sync_script(true));
}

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

const SOURCE: &str = r#"
CREATE TYPE money_t AS OBJECT (amount NUMBER, currency VARCHAR2(3));
/
CREATE SEQUENCE ticket START WITH 100 INCREMENT BY 5;
CREATE TABLE "Odd Parent" (
  "Id" NUMBER GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  "Na me" VARCHAR2(80 CHAR) DEFAULT 'none' NOT NULL,
  "order" NUMBER(38,10) CONSTRAINT amount_small CHECK ("order" > -1e20),
  nat NVARCHAR2(80),
  born DATE DEFAULT DATE '2000-01-02',
  seen TIMESTAMP(9),
  zoned TIMESTAMP(6) WITH TIME ZONE,
  here TIMESTAMP(6) WITH LOCAL TIME ZONE,
  span INTERVAL DAY(3) TO SECOND(6),
  months INTERVAL YEAR(4) TO MONTH,
  token RAW(16),
  notes CLOB,
  wide NCLOB,
  photo BLOB,
  bin BINARY_DOUBLE,
  doubled NUMBER GENERATED ALWAYS AS ("order" * 2) VIRTUAL,
  secret VARCHAR2(20) INVISIBLE,
  ticket NUMBER DEFAULT ticket.NEXTVAL
);
CREATE TABLE child (
  id NUMBER GENERATED BY DEFAULT ON NULL AS IDENTITY (START WITH 7 INCREMENT BY 3) PRIMARY KEY,
  parent_id NUMBER CONSTRAINT child_parent REFERENCES "Odd Parent" ("Id") ON DELETE CASCADE,
  boss_id NUMBER REFERENCES child (id),
  code VARCHAR2(10),
  CONSTRAINT child_code UNIQUE (parent_id, code)
);
CREATE TABLE plain (n NUMBER, "n" VARCHAR2(5));
CREATE TABLE strict (
  a NUMBER CONSTRAINT strict_a NOT NULL,
  b VARCHAR2(5) DEFAULT 'x' NOT NULL,
  c NUMBER,
  d NUMBER CONSTRAINT strict_d CHECK (d IS NOT NULL),
  e NUMBER NOT NULL DISABLE,
  k NUMBER PRIMARY KEY
);
CREATE INDEX "idx na me" ON "Odd Parent" (LOWER("Na me"));
CREATE INDEX child_down ON child (code DESC, boss_id);
COMMENT ON TABLE "Odd Parent" IS 'The ''odd'' one: Zoë';
COMMENT ON COLUMN "Odd Parent"."Na me" IS 'name; with a semicolon';
CREATE VIEW "Family" AS SELECT p."Na me", c.code FROM "Odd Parent" p JOIN child c ON c.parent_id = p."Id";
COMMENT ON TABLE "Family" IS 'a view';
CREATE MATERIALIZED VIEW names AS SELECT "Na me" FROM "Odd Parent";
CREATE SYNONYM kids FOR child;
CREATE OR REPLACE FUNCTION twice(n NUMBER) RETURN NUMBER AS BEGIN RETURN n * 2; END;
/
CREATE OR REPLACE PROCEDURE add_plain(v NUMBER) AS BEGIN INSERT INTO plain (n) VALUES (twice(v)); END;
/
CREATE OR REPLACE PACKAGE tools AS FUNCTION one RETURN NUMBER; END tools;
/
CREATE OR REPLACE PACKAGE BODY tools AS
  FUNCTION one RETURN NUMBER IS BEGIN RETURN 1; END;
END tools;
/
CREATE OR REPLACE TRIGGER child_code_upper BEFORE INSERT ON child FOR EACH ROW
BEGIN
  :new.code := UPPER(:new.code);
END;
/
INSERT INTO "Odd Parent" ("Na me", "order", nat, born, seen, zoned, here, span, months, token, notes, wide, photo, bin, secret)
VALUES ('Zoë — 中文 😀 '' \ ; -- /', 1234567890123456789012345678.0123456789, N'中文 ñ', DATE '0001-01-01',
  TIMESTAMP '2026-01-02 03:04:05.123456789', TIMESTAMP '2026-01-02 03:04:05.5 Europe/Paris',
  TIMESTAMP '2026-06-02 03:04:05', INTERVAL '-123 04:05:06.000007' DAY(3) TO SECOND, INTERVAL '-99-11' YEAR TO MONTH,
  HEXTORAW('00FF27'), 'line one' || CHR(10) || '/' || CHR(10) || 'line three; &amp', N'wide 中', HEXTORAW('DEADBEEF'), 1.5, 'hidden');
INSERT INTO "Odd Parent" ("Na me", "order", notes, photo) VALUES ('empty lobs', -0.0000000001, EMPTY_CLOB(), EMPTY_BLOB());
INSERT INTO "Odd Parent" ("Na me", nat, notes, photo, born) VALUES ('nulls', '', '', NULL, NULL);
DECLARE c CLOB; b BLOB; BEGIN
  DBMS_LOB.CREATETEMPORARY(c, TRUE);
  DBMS_LOB.CREATETEMPORARY(b, TRUE);
  FOR i IN 1 .. 40 LOOP
    DBMS_LOB.APPEND(c, TO_CLOB(RPAD('é''x', 4000, 'é''x')));
    DBMS_LOB.APPEND(b, TO_BLOB(HEXTORAW(RPAD('AB', 4000, 'CD'))));
  END LOOP;
  INSERT INTO "Odd Parent" ("Na me", notes, photo) VALUES ('large', c, b);
END;
/
INSERT INTO child (parent_id, code) VALUES (1, 'a');
INSERT INTO child (parent_id, boss_id, code) VALUES (1, 7, 'b');
INSERT INTO plain VALUES (1, 'x');
COMMIT;
"#;

/// What has to hold in a copy of [`SOURCE`].
async fn check_copy(users: &mut Users, source: &Session, a: &str, target: &Session, b: &str) {
    assert_same_structure(source, a, target, b).await;
    assert_same_rows(source, a, target, b, &["Odd Parent", "CHILD"]).await;
    // What the comparison reads through the column list, read directly too.
    for sql in [
        r#"SELECT n, "n" FROM {s}.plain"#,
        "SELECT table_name, column_name, nullable FROM all_tab_cols WHERE owner = '{s}' AND hidden_column = 'NO' ORDER BY 1, 2",
        "SELECT table_name, constraint_type, search_condition_vc, status, validated, generated FROM all_constraints \
         WHERE owner = '{s}' AND table_name NOT LIKE 'BIN$%' ORDER BY 1, 2, 3, 4, 5, 6",
    ] {
        let from = table(&mut users.a, &sql.replace("{s}", a)).await;
        let to = table(&mut users.a, &sql.replace("{s}", b)).await;
        assert_eq!(from, to, "{sql}");
    }
    for sql in [
        r#"SELECT secret, born, zoned, span, months, ticket, doubled, NVL2(notes, DBMS_LOB.GETLENGTH(notes), -1),
           NVL2(photo, DBMS_LOB.GETLENGTH(photo), -1) FROM {s}."Odd Parent" ORDER BY "Id""#,
        "SELECT object_type, object_name, CASE WHEN object_type <> 'MATERIALIZED VIEW' THEN status END FROM all_objects WHERE owner = '{s}' AND object_name NOT LIKE 'ISEQ$$%' \
         AND object_name NOT LIKE 'SYS\\_%' ESCAPE '\\' ORDER BY 1, 2",
    ] {
        let from = table(&mut users.a, &sql.replace("{s}", a)).await;
        let to = table(&mut users.a, &sql.replace("{s}", b)).await;
        assert_eq!(from, to, "{sql}");
    }
    let mut c = target.conn().await.unwrap();
    run(&mut c, &format!("ALTER SESSION SET CURRENT_SCHEMA = {b}")).await;
    // Identity columns and the sequence carry on after the copied rows.
    run(&mut c, r#"INSERT INTO "Odd Parent" ("Na me") VALUES ('after')"#).await;
    let after = table(&mut c, r#"SELECT "Id", ticket, born FROM "Odd Parent" WHERE "Na me" = 'after'"#).await;
    assert!(after[0][0].parse::<u64>().unwrap() > 4, "{after:?}");
    assert!(after[0][1].parse::<u64>().unwrap() > 115, "{after:?}");
    assert!(after[0][2].starts_with("2000-01-02"), "{after:?}");
    run(&mut c, "INSERT INTO kids (parent_id, code) VALUES (1, 'z')").await;
    let kid = table(&mut c, "SELECT id, code FROM child WHERE parent_id = 1 AND code = 'Z'").await;
    assert!(kid[0][0].parse::<u64>().unwrap() > 10, "{kid:?}");
    run(&mut c, "BEGIN add_plain(tools.one); END;").await;
    assert_eq!(scalar(&mut c, "SELECT COUNT(*) FROM plain WHERE n = 2").await, "1");
    // The source did not change.
    assert_eq!(scalar(&mut users.a, &format!("SELECT COUNT(*) FROM {a}.plain")).await, "1");
    let identity = try_run(&mut c, r#"INSERT INTO "Odd Parent" ("Id") VALUES (999)"#).await;
    assert!(identity.unwrap_err().contains("ORA-32795"), "GENERATED ALWAYS comes back");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_whole_schema_by_an_administrator_and_by_its_users() {
    let Some(mut users) = Users::new(&["SV_OCPY_A", "SV_OCPY_B", "SV_OCPY_C"]).await else { return };
    let (a, b, c) = ("SV_OCPY_A", "SV_OCPY_B", "SV_OCPY_C");
    let own = users.session(a).await;
    run(&mut own.conn().await.unwrap(), SOURCE).await;
    let other = users.session(b).await;
    let admin = users.administrator().await;

    // Two users without any rights over each other's schemas.
    let stats = copy(&own, a, &other, b, &CopyOptions::default()).await;
    assert_eq!((stats.tables, stats.rows, stats.views, stats.triggers), (4, 7, 2, 1), "{stats:?}");
    assert!(stats.warnings.is_empty(), "{:?}", stats.warnings);
    check_copy(&mut users, &own, a, &other, b).await;

    // What is there is not overwritten.
    let taken = refused(&own, a, &other, b, &CopyOptions::default()).await;
    assert!(taken.contains("has these already") && taken.contains("Drop if exists"), "{taken}");
    run(&mut other.conn().await.unwrap(), "INSERT INTO plain (n) VALUES (77)").await;
    let replace = CopyOptions { drop_if_exists: true, ..Default::default() };
    copy(&own, a, &other, b, &replace).await;
    assert_eq!(scalar(&mut users.a, "SELECT COUNT(*) FROM sv_ocpy_b.plain WHERE n = 77").await, "0");
    assert_same_structure(&own, a, &other, b).await;

    // The administrator, over one connection, into an empty schema; the target
    // name is typed in lower case.
    let stats = copy(&admin, a, &admin, "sv_ocpy_c", &CopyOptions::default()).await;
    assert_eq!(stats.rows, 7, "{stats:?}");
    check_copy(&mut users, &admin, a, &admin, c).await;

    // Onto itself, also through another connection.
    for (s, t) in [(&own, &own), (&own, &admin), (&admin, &admin)] {
        let itself = refused(s, a, t, "sv_ocpy_a", &replace).await;
        assert!(itself.contains("same database"), "{itself}");
    }
    let missing = refused(&admin, a, &admin, "SV_OCPY_NOBODY", &CopyOptions::default()).await;
    assert!(missing.contains("does not exist"), "{missing}");
    let system = refused(&admin, a, &admin, "system", &CopyOptions::default()).await;
    assert!(system.contains("system"), "{system}");
    let mut closed = users.profile.clone();
    closed.read_only = true;
    let pw = profile().unwrap().1;
    let closed = Session::connect(closed, Some(&pw)).await.unwrap();
    let read_only = refused(&admin, a, &closed, b, &replace).await;
    assert!(read_only.contains("read-only"), "{read_only}");

    // Missing rights are named before anything happens.
    let cannot_write = refused(&own, a, &own, b, &replace).await;
    assert!(cannot_write.contains("may not create") && cannot_write.contains("CREATE ANY TABLE"), "{cannot_write}");
    let cannot_read = refused(&other, a, &other, b, &replace).await;
    assert!(cannot_read.contains("cannot read the definitions"), "{cannot_read}");

    // With exactly the named privileges, one user copies into another's schema.
    let missing = cannot_write.split("(missing: ").nth(1).and_then(|m| m.split(')').next()).expect("the list");
    run(&mut users.a, &format!("GRANT {missing} TO sv_ocpy_a")).await;
    let granted = users.session(a).await;
    copy(&granted, a, &granted, c, &replace).await;
    let kept = refused(&granted, a, &granted, c, &CopyOptions::default()).await;
    assert!(kept.contains("has these already") && kept.contains("table PLAIN") && kept.contains("function TWICE"), "{kept}");
    assert_same_structure(&admin, a, &admin, c).await;

    // And reads another's schema with the role and rights on its tables.
    run(
        &mut users.a,
        "GRANT SELECT_CATALOG_ROLE TO sv_ocpy_b;\nGRANT SELECT ON sv_ocpy_a.\"Odd Parent\" TO sv_ocpy_b;\n\
         GRANT SELECT ON sv_ocpy_a.child TO sv_ocpy_b;\nGRANT SELECT ON sv_ocpy_a.plain TO sv_ocpy_b;\n\
         GRANT SELECT ON sv_ocpy_a.strict TO sv_ocpy_b",
    )
    .await;
    let reader = users.session(b).await;
    let tables = pick(&[(ObjectKind::Table, "PLAIN")]);
    let stats = copy(&reader, a, &reader, b, &CopyOptions { drop_if_exists: true, ..tables }).await;
    assert_eq!((stats.tables, stats.rows), (1, 1), "{stats:?}");
    reader.disconnect().await;
    granted.disconnect().await;

    // A read-only source is fine.
    let mut source = users.profile.clone();
    source.read_only = true;
    let source = Session::connect(source, Some(&pw)).await.unwrap();
    copy(&source, a, &admin, c, &replace).await;

    for s in [own, other, admin, closed, source] {
        s.disconnect().await;
    }
    users.drop_all().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn chosen_tables_and_what_they_need() {
    let Some(mut users) = Users::new(&["SV_OCPY_D", "sv_ocpy_Mixed"]).await else { return };
    let (a, b) = ("SV_OCPY_D", "sv_ocpy_Mixed");
    let admin = users.administrator().await;
    let own = users.session(a).await;
    run(&mut own.conn().await.unwrap(), SOURCE).await;

    // The parent of a foreign key has to be there.
    let child = pick(&[(ObjectKind::Table, "CHILD")]);
    let alone = refused(&own, a, &admin, b, &child).await;
    assert!(alone.contains("CHILD refers to Odd Parent"), "{alone}");
    assert_eq!(scalar(&mut users.a, "SELECT COUNT(*) FROM all_objects WHERE owner = 'sv_ocpy_Mixed'").await, "0");

    // Its sequence and trigger come along.
    let parent = pick(&[(ObjectKind::Table, "Odd Parent")]);
    let stats = copy(&own, a, &admin, b, &parent).await;
    assert_eq!((stats.tables, stats.rows), (1, 4), "{stats:?}");
    assert_eq!(
        scalar(&mut users.a, "SELECT COUNT(*) FROM all_sequences WHERE sequence_owner = 'sv_ocpy_Mixed' AND sequence_name = 'TICKET'")
            .await,
        "1"
    );
    let stats = copy(&own, a, &admin, b, &child).await;
    assert_eq!((stats.tables, stats.rows, stats.triggers), (1, 2, 1), "{stats:?}");
    assert_same_rows(&admin, a, &admin, b, &["Odd Parent", "CHILD"]).await;

    // Structure only, without triggers.
    let shape = CopyOptions { data: false, triggers: false, drop_if_exists: true, ..pick(&[(ObjectKind::Table, "CHILD")]) };
    let stats = copy(&own, a, &admin, b, &shape).await;
    assert_eq!((stats.rows, stats.triggers), (0, 0), "{stats:?}");
    assert_eq!(scalar(&mut users.a, "SELECT COUNT(*) FROM \"sv_ocpy_Mixed\".child").await, "0");

    // Code of the target is not replaced unless asked for.
    let mine = "CREATE OR REPLACE FUNCTION \"sv_ocpy_Mixed\".twice(n NUMBER) RETURN NUMBER AS BEGIN RETURN n * 3; END;\n/";
    run(&mut users.a, mine).await;
    let twice = pick(&[(ObjectKind::Function, "TWICE")]);
    let kept = refused(&own, a, &admin, b, &twice).await;
    assert!(kept.contains("function TWICE"), "{kept}");
    assert_eq!(scalar(&mut users.a, "SELECT \"sv_ocpy_Mixed\".twice(2) FROM dual").await, "6");
    copy(&own, a, &admin, b, &CopyOptions { drop_if_exists: true, ..twice }).await;
    assert_eq!(scalar(&mut users.a, "SELECT \"sv_ocpy_Mixed\".twice(2) FROM dual").await, "4");

    // Code that names the source schema is pointed out.
    run(&mut users.a, "GRANT SELECT ON sv_ocpy_d.plain TO \"sv_ocpy_Mixed\"").await;
    run(&mut users.a, "CREATE VIEW sv_ocpy_d.spelled AS SELECT n FROM sv_ocpy_d.plain").await;
    let stats = copy(&admin, a, &admin, b, &pick(&[(ObjectKind::Table, "PLAIN"), (ObjectKind::View, "SPELLED")])).await;
    assert!(stats.warnings.iter().any(|w| w.contains("still use it") && w.contains("view SPELLED")), "{:?}", stats.warnings);

    own.disconnect().await;
    admin.disconnect().await;
    users.drop_all().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_that_stops_says_what_it_left() {
    let Some(mut users) = Users::new(&["SV_OCPY_E", "SV_OCPY_F"]).await else { return };
    let (a, b) = ("SV_OCPY_E", "SV_OCPY_F");
    let admin = users.administrator().await;
    run(
        &mut users.a,
        "CREATE TABLE sv_ocpy_e.first_one (id NUMBER PRIMARY KEY);\n\
         CREATE TABLE sv_ocpy_e.wide (id NUMBER PRIMARY KEY, t VARCHAR2(4000));\n\
         INSERT INTO sv_ocpy_e.wide SELECT ROWNUM, RPAD('x', 4000, 'x') FROM dual CONNECT BY ROWNUM <= 500;\nCOMMIT",
    )
    .await;
    // Room for the tables, not for the rows.
    run(&mut users.a, "ALTER USER sv_ocpy_f QUOTA 256K ON users").await;

    let stats = try_copy(&admin, a, &admin, b, &CopyOptions::default()).await.expect("copy");
    assert!(!stats.ok() && stats.aborted && !stats.rolled_back, "{stats:?}");
    assert!(stats.failed[0].error.contains("ORA-01536"), "{:?}", stats.failed);
    let left = stats.warnings.join("\n");
    assert!(left.contains("table FIRST_ONE, table WIDE") && left.contains("commits"), "{left}");

    // Stopped while writing.
    run(&mut users.a, "ALTER USER sv_ocpy_f QUOTA UNLIMITED ON users").await;
    let cancel = CancelToken::new();
    let stop = cancel.clone();
    let replace = CopyOptions { drop_if_exists: true, ..Default::default() };
    let stats = copy_session(
        &admin,
        a,
        &admin,
        b,
        &replace,
        &mut |p| {
            if matches!(p, CopyProgress::Writing(w) if w.statements > 20) {
                stop.cancel();
            }
        },
        &cancel,
    )
    .await
    .expect("copy");
    assert!(stats.cancelled && !stats.ok(), "{stats:?}");
    assert!(stats.warnings.iter().any(|w| w.contains("table WIDE")), "{:?}", stats.warnings);

    // Carrying on after errors reports each.
    run(&mut users.a, "ALTER USER sv_ocpy_f QUOTA 256K ON users").await;
    let on = CopyOptions { abort_on_error: false, ..replace.clone() };
    let stats = try_copy(&admin, a, &admin, b, &on).await.expect("copy");
    assert!(!stats.ok() && !stats.aborted && stats.failed.len() > 1, "{:?}", stats.failed.len());
    run(&mut users.a, "ALTER USER sv_ocpy_f QUOTA UNLIMITED ON users").await;
    copy(&admin, a, &admin, b, &replace).await;
    assert_same_rows(&admin, a, &admin, b, &["WIDE"]).await;

    admin.disconnect().await;
    users.drop_all().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn many_rows() {
    let Some(mut users) = Users::new(&["SV_OCPY_G", "SV_OCPY_H"]).await else { return };
    let (a, b) = ("SV_OCPY_G", "SV_OCPY_H");
    let admin = users.administrator().await;
    run(
        &mut users.a,
        "CREATE TABLE sv_ocpy_g.big (id NUMBER GENERATED ALWAYS AS IDENTITY PRIMARY KEY, name VARCHAR2(40), at DATE, n NUMBER);\n\
         INSERT INTO sv_ocpy_g.big (name, at, n) SELECT 'row ' || ROWNUM, DATE '2020-01-01' + MOD(ROWNUM, 900), ROWNUM / 7 \
         FROM dual CONNECT BY ROWNUM <= 100000;\nCOMMIT",
    )
    .await;
    let started = std::time::Instant::now();
    let stats = copy(&admin, a, &admin, b, &CopyOptions::default()).await;
    println!("100000 rows copied in {:.1}s", started.elapsed().as_secs_f32());
    assert_eq!(stats.rows, 100_000);
    let differ = "SELECT COUNT(*) FROM (SELECT * FROM sv_ocpy_g.big MINUS SELECT * FROM sv_ocpy_h.big)";
    assert_eq!(scalar(&mut users.a, differ).await, "0");
    assert_eq!(scalar(&mut users.a, "SELECT COUNT(*) FROM sv_ocpy_h.big").await, "100000");
    run(&mut users.a, "INSERT INTO sv_ocpy_h.big (name) VALUES ('next')").await;
    assert!(scalar(&mut users.a, "SELECT MIN(id) FROM sv_ocpy_h.big WHERE name = 'next'").await.parse::<u64>().unwrap() > 100_000);

    admin.disconnect().await;
    users.drop_all().await;
}
