//! User and privilege management against real servers
//! (`SQLVANTA_TEST_{MYSQL,MARIADB,POSTGRES,MSSQL}_URL`, skipped when unset).
//! Accounts and databases are called `sv_u_*` and are dropped again.

use std::collections::BTreeSet;

use sqlvanta_core::db::users::{self as um, Account, Grants, Object, Server, Settings, GRANT_OPTION};
use sqlvanta_core::db::{CancelToken, ExecOptions};
use sqlvanta_core::engine::{Connection, Dialect, Session};
use sqlvanta_core::profile::ConnectionProfile;

fn unique(tag: &str) -> String {
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos() % 1_000_000_000;
    format!("sv_u_{tag}_{t}")
}

async fn exec(c: &mut Connection, statements: &[String]) {
    for sql in statements {
        let out = c.execute_script(sql, &ExecOptions::default(), &CancelToken::new(), |_, _| {}).await;
        if let Some(e) = out.iter().find_map(|o| o.error.clone()) {
            panic!("{sql}\n=> {e}");
        }
    }
}

fn set(v: &[&str]) -> BTreeSet<String> {
    v.iter().map(|s| s.to_string()).collect()
}

/// Save `new`, read the grants back and compare.
async fn apply(c: &mut Connection, s: &Server, a: &Account, new: &Grants) -> Grants {
    let old = um::grants(c, s, a).await.expect("grants");
    let sql = um::changes(s, a, &old, new).expect("changes");
    exec(c, &sql).await;
    let mut got = um::grants(c, s, a).await.expect("grants");
    got.retain(|_, v| !v.is_empty());
    let mut want = new.clone();
    want.retain(|_, v| !v.is_empty());
    assert_eq!(got, want, "after {sql:#?}");
    got
}

struct Ctx {
    session: Session,
    db: String,
    user: Account,
    renamed: Account,
    copy: Account,
}

async fn cases(x: &Ctx) {
    let mut c = x.session.conn().await.expect("connection");
    let s = um::server(&mut c, x.session.info()).await.expect("server");
    let d = x.session.dialect();
    let db = &x.db;
    let pw = "Sv!1aaaaQQ_zz9";
    let mut start = Settings { user_connections: 0, ..Default::default() };
    if s.has_limits() {
        start.queries_per_hour = 100;
        start.plugin =
            if x.session.info().flavor == sqlvanta_core::db::Flavor::MariaDb { "mysql_native_password" } else { "caching_sha2_password" }
                .into();
    }
    exec(&mut c, &um::create_sql(&s, &x.user, pw, &start).unwrap()).await;
    assert!(um::list_accounts(&mut c).await.unwrap().contains(&x.user));

    // Limits, lock and expiry are read back and changed.
    let now = um::settings(&mut c, &s, &x.user).await.unwrap();
    if s.has_limits() {
        assert_eq!(now.queries_per_hour, 100);
        assert_eq!(now.plugin, start.plugin);
    }
    let mut next = now.clone();
    next.locked = s.has_lock();
    next.expired = s.has_expire();
    if s.has_limits() {
        next.updates_per_hour = 7;
        next.queries_per_hour = 0;
    }
    if s.has_limits() || s.has_connection_limit() {
        next.user_connections = 3;
    }
    exec(&mut c, &um::alter_sql(&s, &x.user, Some("Sv!2bbbbQQ_zz9"), &now, &next).unwrap()).await;
    let got = um::settings(&mut c, &s, &x.user).await.unwrap();
    assert_eq!(
        (got.updates_per_hour, got.user_connections, got.locked, got.expired),
        (next.updates_per_hour, next.user_connections, next.locked, next.expired),
        "{got:?}"
    );

    // Every level, then changes on top of it.
    let database = Object::Database(um::database_key(&s, &Grants::new(), db));
    let table = Object::Table(db.clone(), "t".into());
    let column = |n: &str| Object::Column(db.clone(), "t".into(), n.into());
    let routines = um::routines(&mut c, db).await.unwrap();
    let (routine, procedure) = routines.iter().find(|r| r.0.starts_with("sv_p")).cloned().expect("procedure");
    let routine = Object::Routine { database: db.clone(), name: routine, procedure };
    let mut g = um::grants(&mut c, &s, &x.user).await.unwrap();
    let base = g.clone();
    g.insert(
        database.clone(),
        match d {
            Dialect::Postgres => set(&["USAGE"]),
            Dialect::SqlServer => set(&["CONNECT", "SELECT"]),
            _ => set(&["SELECT", "CREATE VIEW"]),
        },
    );
    g.insert(table.clone(), set(&["INSERT", "DELETE"]));
    g.insert(column("a"), set(&["UPDATE"]));
    g.insert(column("b"), set(&["SELECT", "UPDATE"]));
    g.insert(routine.clone(), set(&["EXECUTE"]));
    apply(&mut c, &s, &x.user, &g).await;

    // Remove some, add some, add GRANT OPTION.
    g.insert(table.clone(), set(&["DELETE", "SELECT", GRANT_OPTION]));
    // SQL Server drops column grants once the whole table is granted.
    g.insert(column("a"), set(&[if d == Dialect::SqlServer { "UPDATE" } else { "SELECT" }]));
    g.remove(&column("b"));
    apply(&mut c, &s, &x.user, &g).await;
    g.get_mut(&table).unwrap().remove(GRANT_OPTION);
    apply(&mut c, &s, &x.user, &g).await;

    // Everything the dialog offers at each level can be saved and read back.
    for o in [Object::Global, database.clone(), table.clone(), column("a"), routine.clone()] {
        let mut all: BTreeSet<String> = um::privileges(&s, &o).into_iter().collect();
        // Attributes that would change what the other checks see.
        if d == Dialect::Postgres && o == Object::Global {
            all = set(&["LOGIN", "CREATE DATABASE", "CREATE ROLE", "INHERIT"]);
        }
        if d == Dialect::SqlServer && o == Object::Global {
            all = set(&["CONNECT SQL", "VIEW SERVER STATE", "VIEW ANY DATABASE", "ALTER TRACE"]);
        }
        // CONTROL implies the others and SQL Server reports them as held.
        if d == Dialect::SqlServer {
            all.remove("CONTROL");
        }
        let mut t = g.clone();
        t.insert(o.clone(), all);
        if d == Dialect::SqlServer && matches!(o, Object::Table(..)) {
            t.retain(|k, _| !matches!(k, Object::Column(..)));
        }
        // Nor does it record a column grant the table grant already covers.
        if d == Dialect::SqlServer && matches!(o, Object::Column(..)) {
            t.insert(table.clone(), set(&["DELETE"]));
        }
        apply(&mut c, &s, &x.user, &t).await;
        apply(&mut c, &s, &x.user, &g).await;
    }

    // Clone and rename.
    let held = um::grants(&mut c, &s, &x.user).await.unwrap();
    exec(&mut c, &um::clone_sql(&s, &x.copy, pw, &Settings::default(), &held).unwrap()).await;
    let mut copied = um::grants(&mut c, &s, &x.copy).await.unwrap();
    for (o, v) in &held {
        assert_eq!(copied.remove(o).as_ref(), Some(v), "{o:?}");
    }
    exec(&mut c, &[um::rename_sql(&s, &x.user, &x.renamed).unwrap()]).await;
    let list = um::list_accounts(&mut c).await.unwrap();
    assert!(list.contains(&x.renamed) && !list.contains(&x.user));
    assert_eq!(um::grants(&mut c, &s, &x.renamed).await.unwrap(), held);

    // Revoking everything leaves only what a new account has.
    let mut none = base.clone();
    none.retain(|o, _| *o == Object::Global);
    apply(&mut c, &s, &x.renamed, &none).await;
    for a in [&x.renamed, &x.copy] {
        let held = um::grants(&mut c, &s, a).await.unwrap();
        exec(&mut c, &um::drop_sql(&s, a, &held).unwrap()).await;
    }
    let list = um::list_accounts(&mut c).await.unwrap();
    assert!(!list.contains(&x.renamed) && !list.contains(&x.copy));
}

async fn on_server(var: &str) {
    let Some(url) = std::env::var(var).ok().filter(|s| !s.is_empty()) else { return };
    let (p, pw) = ConnectionProfile::from_url("users-test", &url).expect("url");
    let session = Session::connect(p, pw.as_deref()).await.expect("connect");
    let d = session.dialect();
    let db = unique("db");
    let mut c = session.conn().await.expect("connection");
    let setup: Vec<String> = match d {
        Dialect::MySql => vec![
            format!("CREATE DATABASE `{db}`"),
            format!("CREATE TABLE `{db}`.t (a INT, b INT)"),
            format!("CREATE PROCEDURE `{db}`.sv_p() SELECT 1"),
        ],
        Dialect::Postgres => vec![
            format!("CREATE SCHEMA {db}"),
            format!("CREATE TABLE {db}.t (a INT, b INT)"),
            format!("CREATE PROCEDURE {db}.sv_p(x integer) LANGUAGE sql AS 'SELECT 1'"),
        ],
        _ => vec![
            format!("CREATE DATABASE [{db}]"),
            format!("EXEC [{db}].sys.sp_executesql N'CREATE TABLE dbo.t (a INT, b INT)'"),
            format!("EXEC [{db}].sys.sp_executesql N'CREATE PROCEDURE dbo.sv_p AS SELECT 1'"),
        ],
    };
    exec(&mut c, &setup).await;
    let host = if d == Dialect::MySql { "%" } else { "" };
    let account = |tag| Account { user: unique(tag), host: host.into() };
    let x = std::sync::Arc::new(Ctx { db: db.clone(), user: account("a"), renamed: account("b"), copy: account("c"), session });
    let y = x.clone();
    let result = tokio::spawn(async move { cases(&y).await }).await;
    // Clean up whatever is left, also after a failure.
    for a in [&x.user, &x.renamed, &x.copy] {
        let sql = match d {
            Dialect::MySql => format!("DROP USER IF EXISTS '{}'@'%'", a.user),
            Dialect::Postgres => format!("DO $$ BEGIN IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = '{0}') THEN DROP OWNED BY {0}; DROP ROLE {0}; END IF; END $$", a.user),
            _ => format!("IF SUSER_ID(N'{0}') IS NOT NULL DROP LOGIN [{0}]", a.user),
        };
        let _ = c.execute_script(&sql, &ExecOptions::default(), &CancelToken::new(), |_, _| {}).await;
    }
    let drop = match d {
        Dialect::MySql => format!("DROP DATABASE `{db}`"),
        Dialect::Postgres => format!("DROP SCHEMA {db} CASCADE"),
        _ => format!("DROP DATABASE [{db}]"),
    };
    exec(&mut c, &[drop]).await;
    result.expect("user management cases");
}

#[tokio::test]
async fn mysql() {
    on_server("SQLVANTA_TEST_MYSQL_URL").await;
}

#[tokio::test]
async fn mariadb() {
    on_server("SQLVANTA_TEST_MARIADB_URL").await;
}

#[tokio::test]
async fn postgres() {
    on_server("SQLVANTA_TEST_POSTGRES_URL").await;
}

#[tokio::test]
async fn sql_server() {
    on_server("SQLVANTA_TEST_MSSQL_URL").await;
}
