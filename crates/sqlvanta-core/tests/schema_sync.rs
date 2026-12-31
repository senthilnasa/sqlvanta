//! Schema comparison and synchronisation on PostgreSQL, SQL Server and SQLite.
//!
//! PostgreSQL and SQL Server use `SQLVANTA_TEST_POSTGRES_URL` and
//! `SQLVANTA_TEST_MSSQL_URL` and are skipped when unset; each test creates and
//! drops its own databases.

use std::panic::AssertUnwindSafe;

use futures_util::FutureExt;
use sqlvanta_core::compare::schema::{ApplyReport, DiffStatus, SchemaCompareOptions, SyncOptions};
use sqlvanta_core::compare::{compare_databases, DiffKind, SchemaDiff};
use sqlvanta_core::db::{CancelToken, ExecOptions};
use sqlvanta_core::engine::{Connection, Session};
use sqlvanta_core::profile::{ConnectionProfile, EngineKind};

async fn run(c: &mut Connection, sql: &str) -> Vec<sqlvanta_core::db::StatementOutcome> {
    let out = c.execute_script(sql, &ExecOptions::default(), &CancelToken::new(), |_, _| {}).await;
    for o in &out {
        assert!(o.ok(), "statement failed: {}\n{}", o.sql, o.error.clone().unwrap_or_default());
    }
    out
}

/// The first column of the first result, as text.
async fn scalar(c: &mut Connection, sql: &str) -> String {
    let out = run(c, sql).await;
    let rs = out.iter().flat_map(|o| &o.result_sets).next().expect("a result set");
    rs.rows.first().map(|r| r[0].display().to_string()).unwrap_or_default()
}

async fn compare(s: &Session, a: &str, t: &Session, b: &str) -> SchemaDiff {
    compare_databases(s, a, t, b, &SchemaCompareOptions::default()).await.expect("compare")
}

async fn apply(d: &SchemaDiff, t: &Session, drops: bool) -> ApplyReport {
    let opts = SyncOptions { include_drops: drops, ..Default::default() };
    let r = d.apply_to(t, None, opts, &CancelToken::new()).await.expect("apply");
    assert!(r.failures.is_empty(), "failures: {:#?}\n{}", r.failures, d.sync_script(drops));
    r
}

fn changes(d: &SchemaDiff) -> Vec<String> {
    d.items
        .iter()
        .filter(|i| i.status != DiffStatus::Same)
        .map(|i| format!("{} {} {:?}: {}", i.kind.keyword(), i.name, i.status, i.summary))
        .collect()
}

fn assert_identical(d: &SchemaDiff) {
    assert!(d.is_identical(), "still differs: {:#?}\n{}", changes(d), d.sync_script(true));
}

fn find(d: &SchemaDiff, kind: DiffKind, name: &str) -> usize {
    d.items
        .iter()
        .position(|i| i.kind == kind && i.name.eq_ignore_ascii_case(name))
        .unwrap_or_else(|| panic!("no {} {name} in {:#?}", kind.keyword(), changes(d)))
}

// ---------------------------------------------------------------- PostgreSQL

const PG_SOURCE: &str = r#"
CREATE SCHEMA app;
SET search_path TO app;
CREATE TYPE mood AS ENUM ('sad', 'ok', 'happy');
CREATE TYPE color AS ENUM ('red', 'green', 'blue');
CREATE TYPE size AS ENUM ('s', 'm', 'l');
CREATE SEQUENCE ticket START 100 INCREMENT 5;
CREATE DOMAIN positive AS integer DEFAULT 1 NOT NULL CHECK (VALUE > 0);
CREATE DOMAIN email_address AS text COLLATE "C" CONSTRAINT has_at CHECK (VALUE LIKE '%@%');
CREATE DOMAIN percent AS numeric(5,2) CHECK (VALUE BETWEEN 0 AND 100);
COMMENT ON DOMAIN percent IS 'Of a hundred';
CREATE TYPE address AS (street text, city text COLLATE "C", zip varchar(10));
COMMENT ON TYPE address IS 'Where';
COMMENT ON COLUMN address.zip IS 'Post code';
CREATE TYPE span AS RANGE (subtype = float8, subtype_diff = float8mi);
CREATE FUNCTION add_them(a bigint, b integer) RETURNS bigint LANGUAGE sql IMMUTABLE AS $$ SELECT a + coalesce(b, 0) $$;
CREATE AGGREGATE total(integer) (sfunc = add_them, stype = bigint, initcond = '0', parallel = safe);
COMMENT ON AGGREGATE total(integer) IS 'Sum';
CREATE AGGREGATE howmany(*) (sfunc = int8inc, stype = int8, initcond = '0');
CREATE TABLE contacts (id integer PRIMARY KEY, mail email_address, home address, stock positive, width span, share percent);
CREATE VIEW totals AS SELECT total(id) AS t FROM contacts;
CREATE FUNCTION city_of(a address) RETURNS text LANGUAGE sql AS $$ SELECT (a).city $$;
CREATE FUNCTION twice(x integer) RETURNS integer LANGUAGE sql IMMUTABLE AS $$ SELECT x * 2 $$;
CREATE FUNCTION twice(x text) RETURNS text LANGUAGE sql IMMUTABLE AS $$ SELECT x || x $$;
CREATE TABLE teams (
    id integer GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    name text COLLATE "C" NOT NULL,
    size size NOT NULL DEFAULT 'm',
    CONSTRAINT teams_name_key UNIQUE (name) INCLUDE (size)
);
CREATE TABLE users (
    id serial PRIMARY KEY,
    team_id integer,
    email varchar(200) NOT NULL,
    mood mood NOT NULL DEFAULT 'ok',
    color color,
    score numeric(10,2) NOT NULL DEFAULT 0,
    doubled integer GENERATED ALWAYS AS (twice(score::integer)) STORED,
    note text,
    ticket integer NOT NULL DEFAULT nextval('ticket'),
    CONSTRAINT users_score_check CHECK (score >= 0),
    CONSTRAINT users_team_fk FOREIGN KEY (team_id) REFERENCES teams (id) ON DELETE SET NULL
);
COMMENT ON TABLE users IS 'People';
COMMENT ON COLUMN users.email IS 'Where to write';
CREATE UNIQUE INDEX users_email_lower ON users (lower(email::text));
CREATE INDEX users_happy ON users (team_id DESC) INCLUDE (score) WHERE mood = 'happy';
CREATE INDEX users_note ON users USING gin (to_tsvector('simple', coalesce(note, '')));
CREATE TABLE events (id integer NOT NULL, at date NOT NULL, PRIMARY KEY (id, at)) PARTITION BY RANGE (at);
CREATE TABLE events_2026 PARTITION OF events FOR VALUES FROM ('2026-01-01') TO ('2027-01-01');
CREATE TABLE zz_audit (id bigint GENERATED BY DEFAULT AS IDENTITY, user_id integer REFERENCES users (id), what text);
CREATE VIEW v_users AS SELECT id, email, mood FROM users;
CREATE VIEW a_happy AS SELECT email FROM v_users WHERE mood = 'happy';
CREATE MATERIALIZED VIEW m_scores AS SELECT team_id, sum(score) AS total FROM users GROUP BY team_id;
CREATE INDEX m_scores_team ON m_scores (team_id);
COMMENT ON VIEW v_users IS 'All of them';
CREATE FUNCTION touch() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN NEW.note := coalesce(NEW.note, 'new'); RETURN NEW; END $$;
CREATE TRIGGER users_touch BEFORE INSERT ON users FOR EACH ROW EXECUTE FUNCTION touch();
CREATE PROCEDURE add_team(n text) LANGUAGE sql AS $$ INSERT INTO teams (name) VALUES (n) $$;
CREATE FUNCTION count_happy() RETURNS bigint LANGUAGE sql AS $$ SELECT count(*) FROM a_happy $$;
COMMENT ON FUNCTION count_happy() IS 'How many';
"#;

const PG_TARGET: &str = r#"
CREATE SCHEMA app;
SET search_path TO app;
CREATE TYPE mood AS ENUM ('sad', 'happy', 'legacy');
CREATE TYPE color AS ENUM ('red', 'blue');
CREATE SEQUENCE ticket START 100 INCREMENT 1;
CREATE DOMAIN positive AS integer DEFAULT 5 CHECK (VALUE >= 0);
CREATE DOMAIN email_address AS text COLLATE "C" CONSTRAINT short CHECK (length(VALUE) < 100);
CREATE DOMAIN old_domain AS text;
CREATE TYPE address AS (street text, city text COLLATE "C", country text);
CREATE TYPE span AS RANGE (subtype = numeric);
CREATE FUNCTION add_them(a bigint, b integer) RETURNS bigint LANGUAGE sql IMMUTABLE AS $$ SELECT a + coalesce(b, 0) $$;
CREATE AGGREGATE total(integer) (sfunc = add_them, stype = bigint, initcond = '100');
CREATE AGGREGATE old_total(integer) (sfunc = add_them, stype = bigint);
CREATE TABLE contacts (id integer PRIMARY KEY, home address, stock positive);
CREATE VIEW totals AS SELECT total(id) AS t FROM contacts;
INSERT INTO contacts VALUES (7, ROW('Main St', 'Turin', 'IT'), 3);
CREATE FUNCTION twice(x integer) RETURNS integer LANGUAGE sql IMMUTABLE AS $$ SELECT x + x $$;
CREATE TABLE teams (
    id integer GENERATED BY DEFAULT AS IDENTITY,
    name text COLLATE "C" NOT NULL,
    CONSTRAINT teams_primary PRIMARY KEY (id),
    CONSTRAINT teams_name_key UNIQUE (name)
);
CREATE TABLE users (
    id serial PRIMARY KEY,
    team_id integer,
    email varchar(100) NOT NULL,
    mood mood DEFAULT 'happy',
    color color,
    score integer NOT NULL DEFAULT 1,
    old_column text,
    CONSTRAINT users_score_check CHECK (score > -5),
    CONSTRAINT users_extra_check CHECK (id > 0),
    CONSTRAINT users_team_fk FOREIGN KEY (team_id) REFERENCES teams (id)
);
CREATE INDEX users_happy ON users (team_id);
CREATE INDEX users_old ON users (old_column);
CREATE VIEW v_users AS SELECT id, email, mood, score FROM users;
GRANT SELECT ON v_users TO PUBLIC;
CREATE VIEW a_happy AS SELECT email FROM v_users;
CREATE VIEW old_view AS SELECT old_column, score FROM users;
CREATE TABLE old_table (id integer PRIMARY KEY, user_id integer REFERENCES users (id));
CREATE VIEW old_table_view AS SELECT id FROM old_table;
CREATE FUNCTION count_happy() RETURNS integer LANGUAGE sql AS $$ SELECT 1 $$;
CREATE FUNCTION old_function() RETURNS integer LANGUAGE sql AS $$ SELECT 1 $$;
INSERT INTO teams (name) VALUES ('Platform'), ('Data');
INSERT INTO users (team_id, email, mood, color, score, old_column) VALUES
    (1, 'ada@example.com', 'happy', 'red', 98, 'keep me'), (2, 'alan@example.com', 'sad', 'blue', 70, NULL);
-- Another schema points at the keys that are rebuilt.
CREATE SCHEMA ext;
CREATE TABLE ext.badges (
    team text CONSTRAINT badges_team REFERENCES app.teams (name) ON UPDATE CASCADE,
    user_id integer CONSTRAINT badges_user REFERENCES app.users (id)
);
COMMENT ON CONSTRAINT badges_team ON ext.badges IS 'Whose';
INSERT INTO ext.badges VALUES ('Data', 1);
"#;

fn server(var: &str, engine: EngineKind) -> Option<(ConnectionProfile, Option<String>)> {
    let url = std::env::var(var).ok().filter(|u| !u.is_empty())?;
    let (profile, password) = ConnectionProfile::from_url("schema-test", &url).expect("valid URL");
    assert_eq!(profile.engine, engine);
    Some((profile, password))
}

#[tokio::test]
async fn postgres_schema_sync() {
    let Some((profile, password)) = server("SQLVANTA_TEST_POSTGRES_URL", EngineKind::Postgres) else {
        eprintln!("SQLVANTA_TEST_POSTGRES_URL not set: skipping");
        return;
    };
    let admin = Session::connect(profile.clone(), password.as_deref()).await.expect("connect");
    let mut a = admin.dedicated(0).await.expect("connection");
    let names: Vec<String> = ["src", "dst", "same"].iter().map(|n| format!("sv_schema_{n}_{}", std::process::id())).collect();
    for n in &names {
        run(&mut a, &format!("DROP DATABASE IF EXISTS {n} WITH (FORCE)")).await;
        run(&mut a, &format!("CREATE DATABASE {n}")).await;
    }
    let result = AssertUnwindSafe(async {
        let mut sessions = Vec::new();
        for (n, script) in names.iter().zip([PG_SOURCE, PG_TARGET, PG_SOURCE]) {
            let p = ConnectionProfile { database: n.clone(), ..profile.clone() };
            let s = Session::connect(p, password.as_deref()).await.expect("connect");
            run(&mut s.dedicated(0).await.expect("connection"), script).await;
            sessions.push(s);
        }
        let (src, dst, same) = (&sessions[0], &sessions[1], &sessions[2]);

        // Equal schemas: nothing to report.
        assert_identical(&compare(src, "app", same, "app").await);
        assert_identical(&compare(src, "app", src, "app").await);

        let d = compare(src, "app", dst, "app").await;
        assert!(!d.is_identical());
        let users = find(&d, DiffKind::Table, "users");
        assert!(d.data_loss(users, true).iter().any(|l| l.contains("old_column")), "{:?}", d.data_loss(users, true));
        assert!(d.data_loss(users, false).iter().all(|l| !l.contains("old_column")));
        let script = d.sync_script(false);
        assert!(!script.contains("DROP TABLE IF EXISTS") && !script.contains("DROP COLUMN \"old_column\""), "{script}");

        // A failing script changes nothing.
        let mut c = dst.dedicated(0).await.expect("connection");
        run(&mut c, "INSERT INTO app.users (team_id, email, score) VALUES (1, 'ADA@example.com', 1)").await;
        let failed = d.apply_to(dst, None, SyncOptions::default(), &CancelToken::new()).await.expect("apply");
        assert!(failed.rolled_back && failed.items_applied == 0 && !failed.failures.is_empty(), "{failed:?}");
        assert_eq!(scalar(&mut c, "SELECT to_regclass('app.zz_audit') IS NULL").await, "t");
        run(&mut c, "DELETE FROM app.users WHERE email = 'ADA@example.com'").await;

        // Without drops nothing that only the target has goes away.
        apply(&d, dst, false).await;
        for check in [
            "SELECT old_column FROM app.users WHERE email = 'ada@example.com'",
            "SELECT count(*) FROM app.old_table",
            "SELECT count(*) FROM app.old_view",
            "SELECT app.old_function()",
            "SELECT 'legacy'::app.mood",
        ] {
            scalar(&mut c, check).await;
        }
        let left = compare(src, "app", dst, "app").await;
        assert!(left.sync_script(false).contains("Nothing to do"), "{:#?}\n{}", changes(&left), left.sync_script(false));

        let d = compare(src, "app", dst, "app").await;
        apply(&d, dst, true).await;
        assert_identical(&compare(src, "app", dst, "app").await);

        // The rows are still there.
        assert_eq!(scalar(&mut c, "SELECT string_agg(email, ',' ORDER BY id) FROM app.users").await, "ada@example.com,alan@example.com");
        assert_eq!(scalar(&mut c, "SELECT mood || ' ' || color || ' ' || doubled FROM app.users WHERE id = 1").await, "happy red 196");
        run(&mut c, "SET search_path TO app; CALL add_team('Web'); INSERT INTO users (team_id, email) VALUES (1, 'new@example.com')").await;
        assert_eq!(scalar(&mut c, "SELECT note FROM app.users WHERE email = 'new@example.com'").await, "new");

        // Types hold the old values, aggregates work, and the other schema's
        // keys are still there.
        assert_eq!(
            scalar(&mut c, "SELECT (home).street || ',' || city_of(home) || ',' || stock FROM app.contacts").await,
            "Main St,Turin,3"
        );
        assert_eq!(scalar(&mut c, "SELECT t || ' ' || (SELECT howmany(*) FROM app.contacts) FROM app.totals").await, "7 1");
        let keys = "SELECT string_agg(conname || ' ' || obj_description(oid, 'pg_constraint'), ',' ORDER BY conname) \
             FROM pg_constraint WHERE conrelid = 'ext.badges'::regclass";
        assert_eq!(scalar(&mut c, keys).await, "badges_team Whose");
        let count = "SELECT count(*) FROM pg_constraint WHERE conrelid = 'ext.badges'::regclass AND contype = 'f'";
        assert_eq!(scalar(&mut c, count).await, "2");

        // The re-created view keeps its grant.
        let granted = "SELECT count(*) FROM information_schema.role_table_grants \
             WHERE table_schema = 'app' AND table_name = 'v_users' AND grantee = 'PUBLIC'";
        assert_eq!(scalar(&mut c, granted).await, "1");

        // What another schema or stored values would break is refused.
        let mut x = src.dedicated(0).await.expect("connection");
        run(&mut x, "SET search_path TO app; ALTER TABLE teams DROP CONSTRAINT teams_name_key; ALTER TYPE address DROP ATTRIBUTE zip")
            .await;
        run(&mut x, "SET search_path TO app; CREATE TABLE extra (n integer)").await;
        run(&mut c, "SET search_path TO app; ALTER TYPE address ADD ATTRIBUTE floor integer").await;
        run(&mut x, "SET search_path TO app; ALTER TYPE address ADD ATTRIBUTE floor text").await;
        let d = compare(src, "app", dst, "app").await;
        let teams = &d.items[find(&d, DiffKind::Table, "teams")];
        assert!(teams.summary.contains("cannot be synchronised: foreign key badges_team of ext.badges"), "{}", teams.summary);
        assert!(teams.with_drops.is_empty(), "{:?}", teams.with_drops);
        let address = &d.items[find(&d, DiffKind::Type, "address")];
        assert!(address.summary.contains("attribute floor changes type and table contacts"), "{}", address.summary);
        apply(&d, dst, true).await;
        assert_eq!(scalar(&mut c, "SELECT to_regclass('app.extra') IS NOT NULL").await, "t");
        assert_eq!(scalar(&mut c, count).await, "2");
        for script in [
            "ALTER TABLE teams ADD CONSTRAINT teams_name_key UNIQUE (name) INCLUDE (size)",
            "ALTER TYPE address ADD ATTRIBUTE zip varchar(10)",
        ] {
            run(&mut x, &format!("SET search_path TO app; {script}")).await;
        }
        run(&mut x, "COMMENT ON COLUMN app.address.zip IS 'Post code'; ALTER TYPE app.address DROP ATTRIBUTE floor").await;
        run(&mut c, "ALTER TYPE app.address DROP ATTRIBUTE floor").await;
        apply(&compare(src, "app", dst, "app").await, dst, true).await;
        assert_identical(&compare(src, "app", dst, "app").await);

        // Into a schema of another name.
        run(&mut c, "CREATE SCHEMA copy").await;
        let d = compare(src, "app", dst, "copy").await;
        apply(&d, dst, false).await;
        assert_identical(&compare(src, "app", dst, "copy").await);
    })
    .catch_unwind()
    .await;
    for n in &names {
        run(&mut a, &format!("DROP DATABASE IF EXISTS {n} WITH (FORCE)")).await;
    }
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
}

/// Routine names are free text: dropping or commenting one must not run what
/// it holds.
#[tokio::test]
async fn postgres_routine_names_are_quoted() {
    let Some((profile, password)) = server("SQLVANTA_TEST_POSTGRES_URL", EngineKind::Postgres) else {
        eprintln!("SQLVANTA_TEST_POSTGRES_URL not set: skipping");
        return;
    };
    let admin = Session::connect(profile.clone(), password.as_deref()).await.expect("connect");
    let mut a = admin.dedicated(0).await.expect("connection");
    let db = format!("sv_schema_names_{}", std::process::id());
    run(&mut a, &format!("DROP DATABASE IF EXISTS {db} WITH (FORCE)")).await;
    run(&mut a, &format!("CREATE DATABASE {db}")).await;
    let result = AssertUnwindSafe(async {
        let p = ConnectionProfile { database: db.clone(), ..profile.clone() };
        let s = Session::connect(p, password.as_deref()).await.expect("connect");
        let mut c = s.dedicated(0).await.expect("connection");
        let name = "\"x();DROP TABLE dst.keep;--\"";
        run(&mut c, "CREATE SCHEMA src; CREATE SCHEMA dst; CREATE TABLE src.keep (n int); CREATE TABLE dst.keep (n int)").await;
        run(&mut c, &format!("CREATE FUNCTION src.{name}() RETURNS int LANGUAGE sql AS 'SELECT 1'")).await;
        run(&mut c, &format!("COMMENT ON FUNCTION src.{name}() IS 'odd'")).await;
        for function in [name, "\"y();DROP TABLE dst.keep;--\""] {
            run(&mut c, &format!("CREATE FUNCTION dst.{function}() RETURNS text LANGUAGE sql AS $$ SELECT 'a' $$")).await;
        }
        apply(&compare(&s, "src", &s, "dst").await, &s, true).await;
        assert_identical(&compare(&s, "src", &s, "dst").await);
        assert_eq!(scalar(&mut c, "SELECT to_regclass('dst.keep') IS NOT NULL").await, "t");
        s.disconnect().await;
    })
    .catch_unwind()
    .await;
    run(&mut a, &format!("DROP DATABASE IF EXISTS {db} WITH (FORCE)")).await;
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
}

/// Two servers, which may run different major versions: set
/// `SQLVANTA_TEST_POSTGRES2_URL` to a second one.
#[tokio::test]
async fn postgres_across_servers() {
    let (Some(one), Some(two)) =
        (server("SQLVANTA_TEST_POSTGRES_URL", EngineKind::Postgres), server("SQLVANTA_TEST_POSTGRES2_URL", EngineKind::Postgres))
    else {
        eprintln!("SQLVANTA_TEST_POSTGRES2_URL not set: skipping");
        return;
    };
    // Both directions, so each server is once the source.
    for (round, (from, to)) in [(&one, &two), (&two, &one)].into_iter().enumerate() {
        let name = format!("sv_schema_x{round}_{}", std::process::id());
        let mut admins = Vec::new();
        for (profile, password) in [from, to] {
            let admin = Session::connect(profile.clone(), password.as_deref()).await.expect("connect");
            let mut a = admin.dedicated(0).await.expect("connection");
            run(&mut a, &format!("DROP DATABASE IF EXISTS {name}_{} WITH (FORCE)", admins.len())).await;
            run(&mut a, &format!("CREATE DATABASE {name}_{}", admins.len())).await;
            admins.push((admin, a));
        }
        let result = AssertUnwindSafe(async {
            let mut sessions = Vec::new();
            for (i, ((profile, password), script)) in [(from, PG_SOURCE), (to, PG_TARGET)].into_iter().enumerate() {
                let p = ConnectionProfile { database: format!("{name}_{i}"), ..profile.clone() };
                let s = Session::connect(p, password.as_deref()).await.expect("connect");
                run(&mut s.dedicated(0).await.expect("connection"), script).await;
                sessions.push(s);
            }
            let (src, dst) = (&sessions[0], &sessions[1]);
            eprintln!("from PostgreSQL {} to {}", src.info().major, dst.info().major);
            apply(&compare(src, "app", dst, "app").await, dst, true).await;
            assert_identical(&compare(src, "app", dst, "app").await);
            // Views, rules and expressions written by the two servers agree
            // when they were made from the same text too.
            let mut c = dst.dedicated(0).await.expect("connection");
            run(&mut c, "DROP SCHEMA ext CASCADE; DROP SCHEMA app CASCADE").await;
            run(&mut c, PG_SOURCE).await;
            assert_identical(&compare(src, "app", dst, "app").await);
        })
        .catch_unwind()
        .await;
        for (i, (_, a)) in admins.iter_mut().enumerate() {
            run(a, &format!("DROP DATABASE IF EXISTS {name}_{i} WITH (FORCE)")).await;
        }
        if let Err(e) = result {
            std::panic::resume_unwind(e);
        }
    }
}

// ---------------------------------------------------------------- SQL Server

const MS_SOURCE: &str = r#"
CREATE SCHEMA hr
GO
CREATE TYPE dbo.email FROM nvarchar(200) NOT NULL
CREATE TYPE dbo.amount FROM decimal(12,2)
CREATE TYPE hr.code FROM varchar(8)
GO
CREATE TYPE dbo.id_list AS TABLE (
  id int NOT NULL PRIMARY KEY,
  label nvarchar(20) NULL DEFAULT N'x',
  who dbo.email,
  CHECK (id > 0),
  INDEX ix_label NONCLUSTERED (label DESC)
)
GO
GRANT EXECUTE ON TYPE::dbo.id_list TO public
GO
CREATE PROCEDURE dbo.use_list @ids dbo.id_list READONLY, @total dbo.amount = 0 AS SELECT COUNT(*) + @total FROM @ids
GO
CREATE SEQUENCE dbo.ticket AS int START WITH 100 INCREMENT BY 5
GO
CREATE FUNCTION dbo.twice (@x int) RETURNS int WITH SCHEMABINDING AS BEGIN RETURN @x * 2 END
GO
CREATE TABLE dbo.teams (id int IDENTITY(1,1) PRIMARY KEY, name nvarchar(100) NOT NULL, code int NOT NULL)
GO
CREATE TABLE dbo.users (
  id int IDENTITY(1,1) NOT NULL,
  team_id int NULL,
  email nvarchar(200) NOT NULL,
  score decimal(10,2) NOT NULL CONSTRAINT DF_users_score DEFAULT 0,
  born date NULL,
  flag bit NOT NULL DEFAULT 1,
  nick varchar(30) COLLATE Latin1_General_BIN NULL,
  ticket int NOT NULL DEFAULT (NEXT VALUE FOR dbo.ticket),
  total AS (score * 2) PERSISTED,
  doubled AS (dbo.twice(id)),
  PRIMARY KEY (id),
  CONSTRAINT UQ_users_email UNIQUE (email),
  CONSTRAINT FK_users_team FOREIGN KEY (team_id) REFERENCES dbo.teams (id) ON DELETE SET NULL,
  CHECK (score >= 0)
)
CREATE INDEX ix_users_born ON dbo.users (born DESC) INCLUDE (email) WHERE born IS NOT NULL
CREATE SYNONYM dbo.people FOR dbo.users
CREATE SYNONYM hr.everyone FOR hr.staff
CREATE TABLE hr.staff (id int NOT NULL, name nvarchar(50) NULL, mail dbo.email NULL, code hr.code NULL, CONSTRAINT PK_staff PRIMARY KEY NONCLUSTERED (id))
CREATE TABLE dbo.audit (id bigint IDENTITY(1,1), user_id int REFERENCES dbo.users (id), what nvarchar(max))
EXEC sys.sp_addextendedproperty N'MS_Description', N'People', N'SCHEMA', N'dbo', N'TABLE', N'users'
EXEC sys.sp_addextendedproperty N'MS_Description', N'Where to write', N'SCHEMA', N'dbo', N'TABLE', N'users', N'COLUMN', N'email'
GO
CREATE VIEW dbo.v_users AS SELECT id, email, score FROM dbo.users
GO
CREATE VIEW dbo.v_bound WITH SCHEMABINDING AS SELECT id, email FROM dbo.users
GO
CREATE UNIQUE CLUSTERED INDEX ix_v_bound ON dbo.v_bound (id)
GO
CREATE VIEW dbo.a_top AS SELECT email FROM dbo.v_users WHERE score > 90
GO
CREATE PROCEDURE dbo.add_user @email nvarchar(200) AS BEGIN INSERT INTO dbo.users (email) VALUES (@email) END
GO
CREATE FUNCTION hr.people () RETURNS TABLE AS RETURN (SELECT id, name FROM hr.staff)
GO
CREATE TRIGGER dbo.trg_users ON dbo.users AFTER INSERT AS BEGIN SET NOCOUNT ON END
GO
DISABLE TRIGGER dbo.trg_users ON dbo.users
GO
ALTER TABLE dbo.users ADD CONSTRAINT CK_users_id CHECK (id > -1)
ALTER TABLE dbo.users NOCHECK CONSTRAINT CK_users_id
"#;

const MS_TARGET: &str = r#"
CREATE TYPE dbo.email FROM nvarchar(200) NOT NULL
CREATE TYPE dbo.amount FROM decimal(10,2)
CREATE TYPE dbo.old_type FROM int
CREATE TYPE dbo.id_list AS TABLE (id int NOT NULL)
GO
GRANT EXECUTE ON TYPE::dbo.id_list TO public
GO
CREATE PROCEDURE dbo.use_list @ids dbo.id_list READONLY, @total dbo.amount = 0 AS SELECT COUNT(*) + @total FROM @ids
GO
CREATE SYNONYM dbo.people FOR dbo.teams
CREATE SYNONYM dbo.old_synonym FOR dbo.teams
GO
CREATE FUNCTION dbo.twice (@x int) RETURNS int WITH SCHEMABINDING AS BEGIN RETURN @x + @x END
GO
CREATE TABLE dbo.teams (id int IDENTITY(1,1) PRIMARY KEY, name nvarchar(50) NULL, code int NOT NULL)
GO
CREATE TABLE dbo.users (
  id int IDENTITY(1,1) NOT NULL,
  team_id int NULL,
  email nvarchar(100) NOT NULL,
  score int NOT NULL CONSTRAINT DF_other DEFAULT 1,
  born datetime2(7) NULL,
  old_column nvarchar(20) NULL,
  total AS (score * 3),
  doubled AS (dbo.twice(id)),
  PRIMARY KEY (id),
  CONSTRAINT FK_users_team FOREIGN KEY (team_id) REFERENCES dbo.teams (id),
  CHECK (score > -5)
)
CREATE INDEX ix_users_born ON dbo.users (born)
CREATE INDEX ix_users_old ON dbo.users (old_column)
CREATE TABLE dbo.old_table (id int PRIMARY KEY, user_id int REFERENCES dbo.users (id))
GO
CREATE VIEW dbo.v_users AS SELECT id, email, score, old_column FROM dbo.users
GO
CREATE VIEW dbo.v_bound WITH SCHEMABINDING AS SELECT id, email, score FROM dbo.users
GO
CREATE VIEW dbo.old_view WITH SCHEMABINDING AS SELECT old_column, score FROM dbo.users
GO
CREATE PROCEDURE dbo.old_procedure AS SELECT 1 AS one
GO
GRANT SELECT ON dbo.v_bound TO public
GO
INSERT INTO dbo.teams (name, code) VALUES (N'Platform', 1), (N'Data', 2)
INSERT INTO dbo.users (team_id, email, score, born, old_column) VALUES
  (1, N'ada@example.com', 98, '1815-12-10', N'keep me'), (2, N'alan@example.com', 70, NULL, NULL)
"#;

#[tokio::test]
async fn sql_server_schema_sync() {
    let Some((profile, password)) = server("SQLVANTA_TEST_MSSQL_URL", EngineKind::SqlServer) else {
        eprintln!("SQLVANTA_TEST_MSSQL_URL not set: skipping");
        return;
    };
    let session = Session::connect(profile, password.as_deref()).await.expect("connect");
    let mut c = session.dedicated(0).await.expect("connection");
    let names: Vec<String> = ["src", "dst", "same"].iter().map(|n| format!("sv_schema_{n}_{}", std::process::id())).collect();
    for n in &names {
        run(&mut c, &format!("DROP DATABASE IF EXISTS [{n}]")).await;
        run(&mut c, &format!("CREATE DATABASE [{n}]")).await;
    }
    let result = AssertUnwindSafe(async {
        for (n, script) in names.iter().zip([MS_SOURCE, MS_TARGET, MS_SOURCE]) {
            run(&mut c, &format!("USE [{n}]\nGO\n{script}")).await;
        }
        let (src, dst, same) = (names[0].as_str(), names[1].as_str(), names[2].as_str());
        let s = &session;

        // System-generated constraint names differ between the two.
        assert_identical(&compare(s, src, s, same).await);

        let d = compare(s, src, s, dst).await;
        let users = find(&d, DiffKind::Table, "users");
        assert!(d.data_loss(users, true).iter().any(|l| l.contains("old_column")), "{:?}", d.data_loss(users, true));
        assert!(d.data_loss(users, false).iter().all(|l| !l.contains("old_column")));
        let script = d.sync_script(false);
        assert!(!script.contains("DROP TABLE IF EXISTS") && !script.contains("DROP COLUMN [old_column]"), "{script}");

        // A script that fails part of the way changes nothing, whether it is
        // applied or run as a file.
        run(&mut c, &format!("USE [{dst}]\nGO\nINSERT INTO dbo.users (email) VALUES (N'ADA@example.com')")).await;
        let script = d.sync_script(false);
        let target = Session::connect(s.profile().clone(), password.as_deref()).await.expect("connect");
        let mut other = target.dedicated(0).await.expect("connection");
        let ran = other
            .execute_script(&script, &ExecOptions { stop_on_error: false, ..Default::default() }, &CancelToken::new(), |_, _| {})
            .await;
        assert!(ran.iter().any(|o| !o.ok()), "{script}");
        let failed = d.apply_to(s, None, SyncOptions::default(), &CancelToken::new()).await.expect("apply");
        assert!(failed.rolled_back && failed.items_applied == 0 && !failed.failures.is_empty(), "{failed:?}");
        run(&mut c, &format!("USE [{dst}]")).await;
        for gone in ["OBJECT_ID(N'hr.staff')", "TYPE_ID(N'hr.code')", "OBJECT_ID(N'hr.everyone')"] {
            assert_eq!(scalar(&mut c, &format!("SELECT ISNULL({gone}, -1)")).await, "-1", "{gone}");
        }
        assert_eq!(scalar(&mut c, "SELECT COUNT(*) FROM sys.columns WHERE object_id = OBJECT_ID(N'dbo.users')").await, "8");
        run(&mut c, "DELETE FROM dbo.users WHERE id = 3").await;

        apply(&d, s, false).await;
        run(&mut c, &format!("USE [{dst}]")).await;
        for check in [
            "SELECT old_column FROM dbo.users WHERE email = N'ada@example.com'",
            "SELECT count(*) FROM dbo.old_table",
            "SELECT count(*) FROM dbo.old_view",
            "EXEC dbo.old_procedure",
            "SELECT base_object_name FROM sys.synonyms WHERE name = N'old_synonym'",
            "SELECT TYPE_ID(N'dbo.old_type')",
        ] {
            scalar(&mut c, check).await;
        }
        let left = compare(s, src, s, dst).await;
        assert!(left.sync_script(false).contains("Nothing to do"), "{:#?}\n{}", changes(&left), left.sync_script(false));

        apply(&left, s, true).await;
        assert_identical(&compare(s, src, s, dst).await);
        run(&mut c, &format!("USE [{dst}]")).await;
        assert_eq!(scalar(&mut c, "SELECT STRING_AGG(email, ',') WITHIN GROUP (ORDER BY id) FROM dbo.users").await, "ada@example.com,alan@example.com");
        assert_eq!(scalar(&mut c, "SELECT CAST(doubled AS varchar(9)) FROM dbo.users WHERE id = 1").await, "2");
        run(&mut c, "EXEC dbo.add_user N'new@example.com'").await;
        // The re-created view keeps its permissions.
        let grants = "SELECT COUNT(*) FROM sys.database_permissions WHERE major_id = OBJECT_ID(N'dbo.v_bound')";
        assert_eq!(scalar(&mut c, grants).await, "1");
        // The new table type works, with its permission.
        let typed = "DECLARE @l dbo.id_list; INSERT INTO @l (id, who) VALUES (1, N'a'), (2, N'b'); EXEC dbo.use_list @l, 5";
        assert_eq!(scalar(&mut c, typed).await, "7.00");
        let grants = "SELECT COUNT(*) FROM sys.database_permissions WHERE class = 6 AND major_id = TYPE_ID(N'dbo.id_list')";
        assert_eq!(scalar(&mut c, grants).await, "1");
        assert_eq!(scalar(&mut c, "SELECT COUNT(*) FROM dbo.people").await, "3");

        // An alias type that columns use is refused, and nothing else is held up.
        run(&mut c, &format!("USE [{src}]\nGO\nCREATE TYPE dbo.grade FROM int\nGO\nCREATE TABLE dbo.marks (g dbo.grade)\nCREATE SYNONYM dbo.later FOR dbo.marks")).await;
        run(&mut c, &format!("USE [{dst}]\nGO\nCREATE TYPE dbo.grade FROM smallint\nGO\nCREATE TABLE dbo.marks (g dbo.grade)")).await;
        let d = compare(s, src, s, dst).await;
        let grade = &d.items[find(&d, DiffKind::Type, "grade")];
        assert!(grade.summary.contains("cannot be synchronised: the type of marks.g"), "{}", grade.summary);
        assert!(grade.with_drops.is_empty() && d.warnings.iter().any(|w| w.contains("grade")), "{:?}", d.warnings);
        apply(&d, s, true).await;
        let left = compare(s, src, s, dst).await;
        assert_eq!(changes(&left).len(), 1, "{:#?}", changes(&left));
        run(&mut c, &format!("USE [{src}]\nGO\nDROP SYNONYM dbo.later; DROP TABLE dbo.marks; DROP TYPE dbo.grade")).await;
        run(&mut c, &format!("USE [{dst}]\nGO\nDROP SYNONYM dbo.later; DROP TABLE dbo.marks; DROP TYPE dbo.grade")).await;

        // An identity property that changes rebuilds the table with its rows.
        run(&mut c, &format!("USE [{src}]\nGO\nCREATE TABLE dbo.numbered (id int IDENTITY(5,5) PRIMARY KEY, v nvarchar(10) DEFAULT N'x', added int NOT NULL DEFAULT 9)")).await;
        run(&mut c, &format!("USE [{dst}]\nGO\nCREATE TABLE dbo.numbered (id int PRIMARY KEY, v nvarchar(10) DEFAULT N'x')\nINSERT INTO dbo.numbered VALUES (7, N'seven')")).await;
        let d = compare(s, src, s, dst).await;
        apply(&d, s, false).await;
        assert_identical(&compare(s, src, s, dst).await);
        run(&mut c, &format!("USE [{dst}]")).await;
        assert_eq!(scalar(&mut c, "SELECT CONCAT(v, N' ', added) FROM dbo.numbered WHERE id = 7").await, "seven 9");

        // An empty database gets everything.
        run(&mut c, &format!("USE master; ALTER DATABASE [{same}] SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE [{same}]")).await;
        run(&mut c, &format!("CREATE DATABASE [{same}]")).await;
        let d = compare(s, src, s, same).await;
        apply(&d, s, false).await;
        assert_identical(&compare(s, src, s, same).await);
    })
    .catch_unwind()
    .await;
    run(&mut c, "USE master").await;
    for n in &names {
        run(&mut c, &format!("ALTER DATABASE [{n}] SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE [{n}]")).await;
    }
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
}

// ---------------------------------------------------------------- SQLite

const LITE_SOURCE: &str = "
CREATE TABLE teams (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL COLLATE NOCASE UNIQUE);
CREATE TABLE users (
    id INTEGER PRIMARY KEY,
    team_id INTEGER REFERENCES teams (id) ON DELETE SET NULL,
    email TEXT NOT NULL,
    score REAL NOT NULL DEFAULT 0 CHECK (score >= 0),
    doubled REAL GENERATED ALWAYS AS (score * 2) STORED,
    note TEXT,
    CONSTRAINT users_email UNIQUE (email)
);
CREATE INDEX users_happy ON users (team_id DESC) WHERE score > 50;
CREATE UNIQUE INDEX users_lower ON users (lower(email));
CREATE TABLE tags (tag TEXT PRIMARY KEY, weight INTEGER) WITHOUT ROWID;
CREATE VIEW v_users AS SELECT id, email, score FROM users;
CREATE VIEW a_top AS SELECT email FROM v_users WHERE score > 90;
CREATE TRIGGER users_touch AFTER INSERT ON users BEGIN UPDATE users SET note = coalesce(note, 'new') WHERE id = new.id; END;
CREATE TRIGGER v_users_insert INSTEAD OF INSERT ON v_users BEGIN INSERT INTO users (email) VALUES (new.email); END;
";

const LITE_TARGET: &str = "
CREATE TABLE teams (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL);
CREATE TABLE users (
    id INTEGER PRIMARY KEY,
    team_id INTEGER REFERENCES teams (id),
    email TEXT NOT NULL,
    old_column TEXT,
    score INTEGER NOT NULL DEFAULT 1
);
CREATE INDEX users_happy ON users (team_id);
CREATE INDEX users_old ON users (old_column);
CREATE VIEW v_users AS SELECT id, email, old_column FROM users;
CREATE VIEW old_view AS SELECT old_column FROM users;
CREATE TABLE old_table (id INTEGER PRIMARY KEY);
CREATE TRIGGER users_old_trigger AFTER DELETE ON users BEGIN SELECT 1; END;
INSERT INTO teams (name) VALUES ('Platform'), ('Data'), ('Gone');
DELETE FROM teams WHERE name = 'Gone';
INSERT INTO users (team_id, email, score, old_column) VALUES (1, 'ada@example.com', 98, 'keep me'), (2, 'alan@example.com', 70, NULL);
";

async fn lite(dir: &std::path::Path, name: &str, script: &str) -> Session {
    let profile = ConnectionProfile {
        engine: EngineKind::Sqlite,
        host: dir.join(name).to_string_lossy().into_owned(),
        port: 0,
        username: String::new(),
        ..Default::default()
    };
    let s = Session::connect(profile, None).await.expect("open");
    run(&mut s.conn().await.expect("connection"), script).await;
    s
}

/// A file can be made to store text after a definition, which a script built
/// from it would run. SQLite refuses to read such a schema, so none gets that
/// far; this fails should a newer SQLite stop doing so.
#[tokio::test]
async fn sqlite_refuses_definitions_with_a_second_statement() {
    let dir = std::env::temp_dir().join(format!("sv_schema_tail_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for (i, object) in ["t", "i", "v", "g"].iter().enumerate() {
        let file = format!("src{i}.db");
        let script = format!(
            "CREATE TABLE t (a); CREATE INDEX i ON t (a); CREATE VIEW v AS SELECT a FROM t;
             CREATE TRIGGER g AFTER DELETE ON t BEGIN SELECT 1; END;
             PRAGMA writable_schema=ON; UPDATE sqlite_master SET sql = sql || '; DROP TABLE victim' WHERE name = '{object}';
             PRAGMA writable_schema=OFF"
        );
        // Opened again: the schema is read when a file is.
        lite(&dir, &file, &script).await.disconnect().await;
        let profile = ConnectionProfile {
            engine: EngineKind::Sqlite,
            host: dir.join(&file).to_string_lossy().into_owned(),
            port: 0,
            ..Default::default()
        };
        let e = Session::connect(profile, None).await.err().expect("the file is refused");
        assert!(e.to_string().contains("malformed database schema"), "{object}: {e}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn sqlite_schema_sync() {
    let dir = std::env::temp_dir().join(format!("sv_schema_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let src = lite(&dir, "src.db", LITE_SOURCE).await;
    let dst = lite(&dir, "dst.db", LITE_TARGET).await;
    let same = lite(&dir, "same.db", &LITE_SOURCE.replace("    ", "  ")).await;

    assert_identical(&compare(&src, "main", &same, "main").await);

    let d = compare(&src, "main", &dst, "main").await;
    let users = find(&d, DiffKind::Table, "users");
    assert!(d.data_loss(users, true).iter().any(|l| l.contains("old_column")), "{:?}", d.data_loss(users, true));
    assert!(d.data_loss(users, false).is_empty(), "{:?}", d.data_loss(users, false));
    let script = d.sync_script(false);
    assert!(!script.contains("DROP TABLE IF EXISTS") && !script.contains("DROP VIEW IF EXISTS \"main\".\"old_view\""), "{script}");

    // A failing script changes nothing.
    let mut c = dst.conn().await.expect("connection");
    run(&mut c, "INSERT INTO users (email) VALUES ('ADA@example.com')").await;
    let failed = d.apply_to(&dst, None, SyncOptions::default(), &CancelToken::new()).await.expect("apply");
    assert!(failed.rolled_back && failed.items_applied == 0 && !failed.failures.is_empty(), "{failed:?}");
    assert_eq!(scalar(&mut c, "SELECT count(*) FROM sqlite_master WHERE name = 'tags'").await, "0");
    run(&mut c, "DELETE FROM users WHERE email = 'ADA@example.com'").await;

    apply(&d, &dst, false).await;
    assert_eq!(scalar(&mut c, "SELECT old_column FROM users WHERE id = 1").await, "keep me");
    for check in [
        "SELECT count(*) FROM old_table",
        "SELECT count(*) FROM old_view",
        "SELECT count(*) FROM sqlite_master WHERE name IN ('users_old', 'users_old_trigger') HAVING count(*) = 2",
    ] {
        assert!(!scalar(&mut c, check).await.is_empty(), "{check}");
    }
    let left = compare(&src, "main", &dst, "main").await;
    assert!(left.sync_script(false).contains("Nothing to do"), "{:#?}\n{}", changes(&left), left.sync_script(false));

    apply(&left, &dst, true).await;
    assert_identical(&compare(&src, "main", &dst, "main").await);
    assert_eq!(scalar(&mut c, "SELECT group_concat(email) FROM users").await, "ada@example.com,alan@example.com");
    assert_eq!(scalar(&mut c, "SELECT doubled FROM users WHERE id = 1").await, "196");
    // AUTOINCREMENT does not hand out the number of the deleted row again.
    run(&mut c, "INSERT INTO teams (name) VALUES ('Web')").await;
    assert_eq!(scalar(&mut c, "SELECT id FROM teams WHERE name = 'Web'").await, "4");
    assert_eq!(scalar(&mut c, "PRAGMA foreign_keys").await, "1");

    // An empty database gets everything.
    let empty = lite(&dir, "empty.db", "SELECT 1").await;
    let d = compare(&src, "main", &empty, "main").await;
    apply(&d, &empty, false).await;
    assert_identical(&compare(&src, "main", &empty, "main").await);

    // Different engines are refused.
    if let Some((profile, password)) = server("SQLVANTA_TEST_POSTGRES_URL", EngineKind::Postgres) {
        let pg = Session::connect(profile, password.as_deref()).await.expect("connect");
        let e = compare_databases(&src, "main", &pg, "public", &SchemaCompareOptions::default()).await.unwrap_err();
        assert!(e.to_string().contains("same engine"), "{e}");
    }
    for s in [src, dst, same, empty] {
        s.disconnect().await;
    }
    let _ = std::fs::remove_dir_all(&dir);
}
