//! MySQL / MariaDB user and privilege management against real servers
//! (`SQLVANTA_TEST_{MYSQL,MARIADB}_URL`, skipped when unset). PostgreSQL and
//! SQL Server are in `principals.rs`.
//! Accounts and databases are called `sv_u_*` and are dropped again.

use std::collections::BTreeSet;

use sqlvanta_core::db::users::{self as um, Account, Grants, Object, Server, Settings, GRANT_OPTION};
use sqlvanta_core::db::{CancelToken, ExecOptions};
use sqlvanta_core::engine::{Connection, Session};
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
    let db = &x.db;
    let pw = "Sv!1aaaaQQ_zz9";
    let plugin =
        if x.session.info().flavor == sqlvanta_core::db::Flavor::MariaDb { "mysql_native_password" } else { "caching_sha2_password" };
    let start = Settings { queries_per_hour: 100, plugin: plugin.into(), ..Default::default() };
    exec(&mut c, &um::create_sql(&s, &x.user, pw, &start).unwrap()).await;
    assert!(um::list_accounts(&mut c).await.unwrap().contains(&x.user));

    // Limits, lock and expiry are read back and changed.
    let now = um::settings(&mut c, &s, &x.user).await.unwrap();
    assert_eq!(now.queries_per_hour, 100);
    assert_eq!(now.plugin, start.plugin);
    let mut next = now.clone();
    next.locked = s.has_lock();
    next.expired = s.has_expire();
    next.updates_per_hour = 7;
    next.queries_per_hour = 0;
    next.user_connections = 3;
    exec(&mut c, &um::alter_sql(&s, &x.user, Some("Sv!2bbbbQQ_zz9"), &now, &next).unwrap()).await;
    let got = um::settings(&mut c, &s, &x.user).await.unwrap();
    assert_eq!(
        (got.updates_per_hour, got.user_connections, got.locked, got.expired),
        (next.updates_per_hour, next.user_connections, next.locked, next.expired),
        "{got:?}"
    );

    // Every level, then changes on top of it.
    let database = Object::Database(um::database_key(&Grants::new(), db));
    let table = Object::Table(db.clone(), "t".into());
    let column = |n: &str| Object::Column(db.clone(), "t".into(), n.into());
    let routines = um::routines(&mut c, db).await.unwrap();
    let (routine, procedure) = routines.iter().find(|r| r.0.starts_with("sv_p")).cloned().expect("procedure");
    let routine = Object::Routine { database: db.clone(), name: routine, procedure };
    let mut g = um::grants(&mut c, &s, &x.user).await.unwrap();
    let base = g.clone();
    g.insert(database.clone(), set(&["SELECT", "CREATE VIEW"]));
    g.insert(table.clone(), set(&["INSERT", "DELETE"]));
    g.insert(column("a"), set(&["UPDATE"]));
    g.insert(column("b"), set(&["SELECT", "UPDATE"]));
    g.insert(routine.clone(), set(&["EXECUTE"]));
    apply(&mut c, &s, &x.user, &g).await;

    // Remove some, add some, add GRANT OPTION.
    g.insert(table.clone(), set(&["DELETE", "SELECT", GRANT_OPTION]));
    g.insert(column("a"), set(&["SELECT"]));
    g.remove(&column("b"));
    apply(&mut c, &s, &x.user, &g).await;
    g.get_mut(&table).unwrap().remove(GRANT_OPTION);
    apply(&mut c, &s, &x.user, &g).await;

    // Everything the dialog offers at each level can be saved and read back.
    for o in [Object::Global, database.clone(), table.clone(), column("a"), routine.clone()] {
        let all: BTreeSet<String> = um::privileges(&s, &o).into_iter().collect();
        let mut t = g.clone();
        t.insert(o.clone(), all);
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
        exec(&mut c, &[um::drop_sql(&s, a)]).await;
    }
    let list = um::list_accounts(&mut c).await.unwrap();
    assert!(!list.contains(&x.renamed) && !list.contains(&x.copy));
}

async fn on_server(var: &str) {
    let Some(url) = std::env::var(var).ok().filter(|s| !s.is_empty()) else { return };
    let (p, pw) = ConnectionProfile::from_url("users-test", &url).expect("url");
    let session = Session::connect(p, pw.as_deref()).await.expect("connect");
    let db = unique("db");
    let mut c = session.conn().await.expect("connection");
    let setup = [
        format!("CREATE DATABASE `{db}`"),
        format!("CREATE TABLE `{db}`.t (a INT, b INT)"),
        format!("CREATE PROCEDURE `{db}`.sv_p() SELECT 1"),
    ];
    exec(&mut c, &setup).await;
    let account = |tag| Account { user: unique(tag), host: "%".into() };
    let x = std::sync::Arc::new(Ctx { db: db.clone(), user: account("a"), renamed: account("b"), copy: account("c"), session });
    let y = x.clone();
    let result = tokio::spawn(async move { cases(&y).await }).await;
    // Clean up whatever is left, also after a failure.
    for a in [&x.user, &x.renamed, &x.copy] {
        let sql = format!("DROP USER IF EXISTS '{}'@'%'", a.user);
        let _ = c.execute_script(&sql, &ExecOptions::default(), &CancelToken::new(), |_, _| {}).await;
    }
    exec(&mut c, &[format!("DROP DATABASE `{db}`")]).await;
    result.expect("user management cases");
}

/// A PostgreSQL function name is free text: granting on it must not run what
/// it holds, and the grant reads back under the same name.
#[tokio::test]
async fn postgres_routine_names_are_quoted() {
    use sqlvanta_core::users::postgres as pg;
    use sqlvanta_core::users::{Kind, Securable, State};

    let Some(url) = std::env::var("SQLVANTA_TEST_POSTGRES_URL").ok().filter(|s| !s.is_empty()) else { return };
    let (p, pw) = ConnectionProfile::from_url("users-test", &url).expect("url");
    let session = Session::connect(p, pw.as_deref()).await.expect("connect");
    let (schema, role) = (unique("s"), unique("r"));
    let mut c = session.conn().await.expect("connection");
    let setup = [
        format!("CREATE ROLE {role}"),
        format!("CREATE SCHEMA {schema}"),
        format!("CREATE TABLE {schema}.keep (n int)"),
        format!("CREATE FUNCTION {schema}.\"x();DROP TABLE {schema}.keep;--\"() RETURNS int LANGUAGE sql AS 'SELECT 1'"),
    ];
    exec(&mut c, &setup).await;
    let result: sqlvanta_core::Result<_> = async {
        let server = pg::server(&mut c).await?;
        let objects = pg::schema_objects(&mut c, &schema).await?;
        let (kind, name) = objects.into_iter().find(|o| o.0 == Kind::Function).expect("function");
        let on = Securable::Object { db: String::new(), schema: schema.clone(), name, kind };
        let old = pg::role(&mut c, &server, &role, false).await?;
        let mut new = old.clone();
        new.perms.insert(on.clone(), [("EXECUTE".to_string(), State::Grant)].into());
        let sql: Vec<String> = pg::changes(&server, &old, &new, None)?.into_iter().map(|s| s.shown).collect();
        exec(&mut c, &sql).await;
        let got = pg::role(&mut c, &server, &role, false).await?;
        exec(&mut c, &[format!("SELECT n FROM {schema}.keep")]).await;
        Ok((got.perms.get(&on).cloned(), new.perms.get(&on).cloned()))
    }
    .await;
    for sql in [format!("DROP SCHEMA {schema} CASCADE"), format!("DROP ROLE {role}")] {
        let _ = c.execute_script(&sql, &ExecOptions::default(), &CancelToken::new(), |_, _| {}).await;
    }
    let (got, want) = result.expect("grant");
    assert_eq!(got, want);
}

#[tokio::test]
async fn mysql() {
    on_server("SQLVANTA_TEST_MYSQL_URL").await;
}

#[tokio::test]
async fn mariadb() {
    on_server("SQLVANTA_TEST_MARIADB_URL").await;
}
