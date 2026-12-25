//! Roles, logins and users against real servers
//! (`SQLVANTA_TEST_{POSTGRES,MSSQL}_URL`, skipped when unset). Everything is
//! called `sv_users_*`, and it is all dropped again: roles and logins belong
//! to the whole server.

use sqlvanta_core::db::{CancelToken, ExecOptions};
use sqlvanta_core::engine::{Connection, Session};
use sqlvanta_core::profile::ConnectionProfile;
use sqlvanta_core::users::mssql::{self as ms, Access, DbState, LoginState, UserKind};
use sqlvanta_core::users::postgres::{self as pg, Membership, Owned, RoleState};
use sqlvanta_core::users::{self, DefaultKind, Kind, Permissions, Securable, State, States, Stmt};

const PW: &str = "Sv!1aaaa'QQ_zz9";
const PW2: &str = "Sv!2bbbb\"QQ_zz9";

fn unique(tag: &str) -> String {
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos() % 1_000_000_000;
    format!("sv_users_{tag}_{t}")
}

/// Run a script; the error, if any.
async fn attempt(c: &mut Connection, sql: &str) -> Option<String> {
    let out = c.execute_script(sql, &ExecOptions::default(), &CancelToken::new(), |_, _| {}).await;
    out.into_iter().find_map(|o| o.error)
}

async fn exec(c: &mut Connection, sql: &str) {
    if let Some(e) = attempt(c, sql).await {
        panic!("{sql}\n=> {e}");
    }
}

async fn run(session: &Session, statements: Vec<Stmt>) {
    if let Err(e) = users::run(session, &statements).await {
        panic!("{e}\n{}", users::preview(session.dialect(), &statements));
    }
}

fn states(v: &[(&str, State)]) -> States {
    v.iter().map(|(p, s)| (p.to_string(), *s)).collect()
}

fn granted(v: &[&str]) -> States {
    v.iter().map(|p| (p.to_string(), State::Grant)).collect()
}

async fn open(var: &str, edit: impl Fn(&mut ConnectionProfile)) -> Option<(Session, ConnectionProfile, Option<String>)> {
    let url = std::env::var(var).ok().filter(|s| !s.is_empty())?;
    let (mut p, pw) = ConnectionProfile::from_url("principals-test", &url).expect("url");
    edit(&mut p);
    let session = Session::connect(p.clone(), pw.as_deref()).await.expect("connect");
    Some((session, p, pw))
}

/// A session signed in as someone else.
async fn login_as(base: &ConnectionProfile, user: &str, password: &str, database: &str) -> Result<Session, String> {
    let mut p = base.clone();
    p.username = user.into();
    p.database = database.into();
    Session::connect(p, Some(password)).await.map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------
// PostgreSQL
// ---------------------------------------------------------------------------

struct Pg {
    admin: Session,
    profile: ConnectionProfile,
    db: String,
    other: String,
    group: String,
    user: String,
    renamed: String,
    copy: String,
}

async fn pg_read(x: &Pg, s: &pg::Server, name: &str) -> RoleState {
    let mut c = x.admin.conn().await.unwrap();
    pg::role(&mut c, s, name, false).await.expect("role")
}

/// Save `new` over `old`, read it back and compare.
async fn pg_apply(x: &Pg, s: &pg::Server, old: &RoleState, new: &RoleState) -> RoleState {
    let statements = pg::changes(s, old, new, None).expect("changes");
    let shown = users::preview(x.admin.dialect(), &statements);
    run(&x.admin, statements).await;
    let got = pg_read(x, s, &new.name).await;
    assert_eq!(users::pruned(&got.perms), users::pruned(&new.perms), "after\n{shown}");
    assert_eq!((&got.attributes, &got.member_of, &got.members), (&new.attributes, &new.member_of, &new.members), "after\n{shown}");
    got
}

fn object(name: &str, kind: Kind) -> Securable {
    Securable::Object { db: String::new(), schema: "app".into(), name: name.into(), kind }
}

fn column(name: &str) -> Securable {
    Securable::Column { db: String::new(), schema: "app".into(), table: "t".into(), column: name.into() }
}

async fn pg_cases(x: &Pg) {
    let mut c = x.admin.conn().await.unwrap();
    let s = pg::server(&mut c).await.unwrap();
    assert_eq!(s.database, x.db);
    assert!(s.schemas.contains(&"app".to_string()) && s.databases.contains(&x.other));
    exec(
        &mut c,
        "CREATE TABLE app.t (a int, b int, c int); INSERT INTO app.t VALUES (1, 2, 3); CREATE VIEW app.v AS SELECT a FROM app.t; \
         CREATE SEQUENCE app.q; CREATE FUNCTION app.f(x integer) RETURNS integer LANGUAGE sql AS 'SELECT x'; \
         CREATE PROCEDURE app.p() LANGUAGE sql AS 'SELECT 1'; CREATE TYPE app.mood AS ENUM ('ok')",
    )
    .await;
    let found = pg::schema_objects(&mut c, "app").await.unwrap();
    let name_of = |kind| found.iter().find(|o| o.0 == kind).map(|o| o.1.clone()).expect("object");
    let function = object(&name_of(Kind::Function), Kind::Function);
    let procedure = object(&name_of(Kind::Procedure), Kind::Procedure);
    for o in [(Kind::Table, "t"), (Kind::View, "v"), (Kind::Sequence, "q"), (Kind::Type, "mood")] {
        assert!(found.contains(&(o.0, o.1.to_string())), "{found:?}");
    }
    assert_eq!(pg::columns(&mut c, "app", "t").await.unwrap(), ["a", "b", "c"]);

    // A group and a login role.
    let mut group = RoleState { name: x.group.clone(), ..Default::default() };
    group.attributes.login = false;
    run(&x.admin, pg::create(&s, &group, None).unwrap()).await;

    let mut new = RoleState { name: x.user.clone(), ..Default::default() };
    new.attributes.connection_limit = 7;
    new.attributes.valid_until = "2099-01-01 00:00:00+00".into();
    let statements = pg::create(&s, &new, Some(PW)).unwrap();
    assert!(!users::preview(x.admin.dialect(), &statements).contains("Sv!"), "password in the preview");
    assert!(!statements.iter().any(|s| s.sql.contains("Sv!")), "clear text password sent");
    run(&x.admin, statements).await;
    let base = pg_read(x, &s, &x.user).await;
    assert_eq!(base.attributes.connection_limit, 7);
    assert!(base.attributes.valid_until.starts_with("2099-01-01"), "{}", base.attributes.valid_until);
    assert!(base.perms.is_empty(), "{:?}", base.perms);
    assert!(pg::list_roles(&mut c).await.unwrap().iter().any(|r| r.name == x.user && r.login));
    // The SCRAM verifier lets the password in.
    login_as(&x.profile, &x.user, PW, &x.db).await.expect("sign in with the new password");

    // Every level of grant, membership included.
    let database = Securable::Database(x.db.clone());
    let other = Securable::Database(x.other.clone());
    let schema = Securable::Schema { db: String::new(), schema: "app".into() };
    let table = object("t", Kind::Table);
    let admin = x.admin.info().current_user.clone();
    let default = |kind| Securable::Default { owner: admin.clone(), schema: "app".into(), kind };
    let mut g = base.clone();
    g.attributes.createdb = true;
    g.attributes.connection_limit = -1;
    g.attributes.valid_until = String::new();
    g.member_of.insert(x.group.clone(), Membership::default());
    g.perms.insert(database.clone(), granted(&["CONNECT", "CREATE", "TEMPORARY"]));
    g.perms.insert(other.clone(), granted(&["CONNECT"]));
    g.perms.insert(schema.clone(), states(&[("USAGE", State::Grant), ("CREATE", State::GrantOption)]));
    g.perms.insert(table.clone(), states(&[("SELECT", State::GrantOption), ("INSERT", State::Grant)]));
    g.perms.insert(object("v", Kind::View), granted(&["SELECT"]));
    g.perms.insert(column("b"), states(&[("UPDATE", State::Grant), ("REFERENCES", State::GrantOption)]));
    g.perms.insert(column("c"), granted(&["UPDATE"]));
    g.perms.insert(object("q", Kind::Sequence), granted(&["USAGE", "SELECT"]));
    g.perms.insert(function.clone(), granted(&["EXECUTE"]));
    g.perms.insert(procedure.clone(), states(&[("EXECUTE", State::GrantOption)]));
    g.perms.insert(object("mood", Kind::Type), granted(&["USAGE"]));
    g.perms.insert(default(DefaultKind::Tables), states(&[("SELECT", State::Grant), ("INSERT", State::GrantOption)]));
    g.perms.insert(default(DefaultKind::Sequences), granted(&["USAGE"]));
    g.perms.insert(default(DefaultKind::Functions), granted(&["EXECUTE"]));
    g.perms.insert(default(DefaultKind::Types), granted(&["USAGE"]));
    let any = Securable::Default { owner: admin.clone(), schema: String::new(), kind: DefaultKind::Schemas };
    g.perms.insert(any, granted(&["USAGE"]));
    let g = pg_apply(x, &s, &base, &g).await;

    // Everything the dialog offers can be saved and read back.
    let mut all = g.clone();
    for (on, held) in all.perms.iter_mut() {
        *held = pg::privileges(&s, on).iter().map(|p| (p.to_string(), State::Grant)).collect();
    }
    let all = pg_apply(x, &s, &g, &all).await;
    let g = pg_apply(x, &s, &all, &g).await;

    // What was granted works, and nothing else does.
    let as_user = login_as(&x.profile, &x.user, PW, &x.db).await.unwrap();
    let mut u = as_user.conn().await.unwrap();
    exec(&mut u, "SELECT * FROM app.t; SELECT * FROM app.v; INSERT INTO app.t (a) VALUES (9); UPDATE app.t SET b = 1, c = 1").await;
    exec(&mut u, "SELECT nextval('app.q'); SELECT app.f(1); CALL app.p(); SELECT 'ok'::app.mood; CREATE TEMP TABLE tt (i int)").await;
    for denied in ["UPDATE app.t SET a = 1", "DELETE FROM app.t", "SELECT setval('app.q', 5)", "DROP TABLE app.t"] {
        assert!(attempt(&mut u, denied).await.is_some(), "{denied} should fail");
    }
    // Default privileges reach objects created afterwards.
    exec(&mut c, "CREATE TABLE app.later (i int)").await;
    exec(&mut u, "SELECT * FROM app.later; INSERT INTO app.later VALUES (1)").await;
    exec(&mut c, "DROP TABLE app.later").await;
    drop(u);

    // Revoke some, take an option away, keep the column grants.
    let mut less = g.clone();
    less.member_of.get_mut(&x.group).unwrap().admin = true;
    less.perms.insert(table.clone(), granted(&["SELECT"]));
    less.perms.remove(&column("c"));
    less.perms.insert(column("b"), granted(&["UPDATE", "REFERENCES"]));
    less.perms.remove(&function);
    less.perms.insert(procedure.clone(), granted(&["EXECUTE"]));
    less.perms.insert(default(DefaultKind::Tables), granted(&["SELECT"]));
    let less = pg_apply(x, &s, &g, &less).await;
    let mut u = as_user.conn().await.unwrap();
    assert!(attempt(&mut u, "INSERT INTO app.t (a) VALUES (9)").await.is_some());
    assert!(attempt(&mut u, "UPDATE app.t SET c = 2").await.is_some());
    exec(&mut u, "UPDATE app.t SET b = 2").await;
    drop(u);

    // PUBLIC holds functions and types by default, and can be changed.
    let public = pg::role(&mut c, &s, pg::PUBLIC, true).await.unwrap();
    assert!(public.perms.get(&function).is_some_and(|p| p.contains_key("EXECUTE")), "{:?}", public.perms.get(&function));
    assert!(public.perms[&object("mood", Kind::Type)].contains_key("USAGE"));
    assert!(public.perms[&Securable::Database(x.db.clone())].contains_key("CONNECT"));
    let mut closed = public.clone();
    closed.perms.remove(&function);
    run(&x.admin, pg::changes(&s, &public, &closed, None).unwrap()).await;
    let now = pg::role(&mut c, &s, pg::PUBLIC, true).await.unwrap();
    assert!(!now.perms.contains_key(&function));
    let mut u = as_user.conn().await.unwrap();
    assert!(attempt(&mut u, "SELECT app.f(1)").await.is_some(), "no longer through PUBLIC");
    drop(u);
    run(&x.admin, pg::changes(&s, &now, &public, None).unwrap()).await;

    // Clone, with its own password.
    let mut copy = less.clone();
    copy.name = x.copy.clone();
    run(&x.admin, pg::create(&s, &copy, Some(PW2)).unwrap()).await;
    let got = pg_read(x, &s, &x.copy).await;
    assert_eq!(users::pruned(&got.perms), users::pruned(&less.perms));
    assert_eq!(got.member_of, less.member_of);
    let as_copy = login_as(&x.profile, &x.copy, PW2, &x.db).await.unwrap();
    exec(&mut as_copy.conn().await.unwrap(), "SELECT * FROM app.t").await;

    // Rename, then a new password.
    let mut renamed = less.clone();
    renamed.name = x.renamed.clone();
    pg_apply(x, &s, &less, &renamed).await;
    run(&x.admin, pg::changes(&s, &renamed, &renamed, Some(PW2)).unwrap()).await;
    let names: Vec<String> = pg::list_roles(&mut c).await.unwrap().into_iter().map(|r| r.name).collect();
    assert!(names.contains(&x.renamed) && !names.contains(&x.user));
    assert!(login_as(&x.profile, &x.renamed, PW, &x.db).await.is_err());
    let as_user = login_as(&x.profile, &x.renamed, PW2, &x.db).await.unwrap();

    // It owns things here, in another database, and a database.
    exec(&mut as_user.conn().await.unwrap(), "CREATE TABLE app.mine (i int)").await;
    let there = x.admin.as_postgres().unwrap().conn_to(&x.other).await.unwrap();
    exec(&mut Connection::Postgres(there), &format!("CREATE SCHEMA theirs AUTHORIZATION {}", x.renamed)).await;
    let owned_db = format!("{}_owned", x.db);
    exec(&mut c, &format!("CREATE DATABASE {owned_db} OWNER {}", x.renamed)).await;
    drop(as_user);

    let deps = pg::dependencies(&mut c, &x.renamed).await.unwrap();
    assert!(deps.owns_anything());
    assert!(deps.owned_databases.contains(&owned_db), "{deps:?}");
    let here = deps.databases.iter().find(|d| d.database == x.db).expect("this database");
    assert!(here.objects.iter().any(|o| o.contains("app.mine")), "{here:?}");
    assert!(deps.databases.iter().any(|d| d.database == x.other && d.owned == 1), "{deps:?}");
    // A plain DROP ROLE is refused.
    assert!(attempt(&mut c, &format!("DROP ROLE {}", x.renamed)).await.is_some());
    run(&x.admin, pg::drop_role(&s, &x.renamed, &deps, &Owned::Reassign(admin.clone())).unwrap()).await;
    exec(&mut c, "SELECT * FROM app.mine; DROP TABLE app.mine").await;
    exec(&mut c, &format!("DROP DATABASE {owned_db}")).await;

    // The clone's objects are deleted with it instead.
    let as_copy = login_as(&x.profile, &x.copy, PW2, &x.db).await.unwrap();
    exec(&mut as_copy.conn().await.unwrap(), "CREATE TABLE app.theirs (i int)").await;
    drop(as_copy);
    let deps = pg::dependencies(&mut c, &x.copy).await.unwrap();
    run(&x.admin, pg::drop_role(&s, &x.copy, &deps, &Owned::Drop).unwrap()).await;
    assert!(attempt(&mut c, "SELECT * FROM app.theirs").await.is_some());

    // The group has no objects and no grants left.
    let deps = pg::dependencies(&mut c, &x.group).await.unwrap();
    assert!(!deps.owns_anything());
    run(&x.admin, pg::drop_role(&s, &x.group, &deps, &Owned::Drop).unwrap()).await;
    let left = pg::list_roles(&mut c).await.unwrap();
    assert!(!left.iter().any(|r| [&x.group, &x.user, &x.renamed, &x.copy].contains(&&r.name)));
}

#[tokio::test]
async fn postgres() {
    let Some((setup, ..)) = open("SQLVANTA_TEST_POSTGRES_URL", |_| {}).await else { return };
    let (db, other) = (unique("db"), unique("other"));
    let mut c = setup.conn().await.unwrap();
    for name in [&db, &other] {
        exec(&mut c, &format!("CREATE DATABASE {name}")).await;
    }
    let (admin, profile, _) = open("SQLVANTA_TEST_POSTGRES_URL", |p| p.database = db.clone()).await.unwrap();
    exec(&mut admin.conn().await.unwrap(), "CREATE SCHEMA app").await;
    let x = std::sync::Arc::new(Pg {
        admin,
        profile,
        db: db.clone(),
        other: other.clone(),
        group: unique("g"),
        user: unique("a"),
        renamed: unique("b"),
        copy: unique("c"),
    });
    let y = x.clone();
    let result = tokio::spawn(async move { pg_cases(&y).await }).await;
    // Clean up whatever is left, also after a failure.
    for database in [format!("{db}_owned"), db.clone(), other.clone()] {
        if let Ok(there) = x.admin.as_postgres().unwrap().conn_to(&database).await {
            let mut there = Connection::Postgres(there);
            for role in [&x.user, &x.renamed, &x.copy, &x.group] {
                let _ = attempt(&mut there, &format!("DROP OWNED BY {role}")).await;
            }
        }
        exec(&mut c, &format!("DROP DATABASE IF EXISTS {database} WITH (FORCE)")).await;
    }
    for role in [&x.user, &x.renamed, &x.copy, &x.group] {
        exec(&mut c, &format!("DROP ROLE IF EXISTS {role}")).await;
    }
    result.expect("PostgreSQL role cases");
}

// ---------------------------------------------------------------------------
// SQL Server
// ---------------------------------------------------------------------------

struct Ms {
    admin: Session,
    profile: ConnectionProfile,
    db: String,
    user: String,
    renamed: String,
    copy: String,
    other: String,
}

async fn ms_login(x: &Ms, s: &ms::Server, name: &str) -> LoginState {
    let mut c = x.admin.conn().await.unwrap();
    let mut state = ms::login(&mut c, s, name).await.expect("login");
    // Only the test database matters.
    state.databases.retain(|db, _| *db == x.db);
    state
}

fn ms_perms(p: &Permissions) -> Permissions {
    users::pruned(p)
}

/// Save `new` over `old`, read it back and compare.
async fn ms_apply(x: &Ms, s: &ms::Server, old: &LoginState, new: &LoginState) -> LoginState {
    let statements = ms::login_changes(s, old, new, None, false).expect("changes");
    let shown = users::preview(x.admin.dialect(), &statements);
    run(&x.admin, statements).await;
    let got = ms_login(x, s, &new.name).await;
    let (a, b) = (&got.databases[&x.db], &new.databases[&x.db]);
    assert_eq!(ms_perms(&a.perms), ms_perms(&b.perms), "after\n{shown}");
    assert_eq!((&a.name, &a.default_schema, &a.member_of), (&b.name, &b.default_schema, &b.member_of), "after\n{shown}");
    assert_eq!(ms_perms(&got.perms), ms_perms(&new.perms), "after\n{shown}");
    assert_eq!(
        (&got.server_roles, &got.default_database, got.disabled, got.check_policy, got.check_expiration),
        (&new.server_roles, &new.default_database, new.disabled, new.check_policy, new.check_expiration),
        "after\n{shown}"
    );
    got
}

async fn ms_cases(x: &Ms) {
    let mut c = x.admin.conn().await.unwrap();
    let s = ms::server(&mut c).await.unwrap();
    assert_eq!(s.logins, Access::Full);
    assert!(!s.azure && s.server_roles.contains(&"dbcreator".to_string()));
    let db = x.db.clone();
    let inside = |sql: &str| format!("EXEC [{db}].sys.sp_executesql N'{}'", sql.replace('\'', "''"));
    for sql in [
        "CREATE SCHEMA app",
        "CREATE TABLE app.t (a INT, b INT, c INT)",
        "CREATE TABLE dbo.secret (i INT)",
        "CREATE VIEW app.v AS SELECT a FROM app.t",
        "CREATE PROCEDURE app.p AS SELECT 1 AS x",
        "CREATE FUNCTION app.f() RETURNS INT AS BEGIN RETURN 1 END",
        "CREATE FUNCTION app.tf() RETURNS TABLE AS RETURN SELECT 1 AS x",
    ] {
        exec(&mut c, &inside(sql)).await;
    }
    assert!(ms::schemas(&mut c, &db).await.unwrap().contains(&"app".to_string()));
    let found = ms::schema_objects(&mut c, &db, "app").await.unwrap();
    for o in [(Kind::Table, "t"), (Kind::View, "v"), (Kind::Procedure, "p"), (Kind::Function, "f"), (Kind::TableFunction, "tf")] {
        assert!(found.contains(&(o.0, o.1.to_string())), "{found:?}");
    }
    assert_eq!(ms::columns(&mut c, &db, "app", "t").await.unwrap(), ["a", "b", "c"]);

    // A new login with a user.
    let mut new = LoginState { name: x.user.clone(), default_database: db.clone(), ..Default::default() };
    let user = DbState { db: db.clone(), name: x.user.clone(), login: x.user.clone(), default_schema: "app".into(), ..Default::default() };
    new.databases.insert(db.clone(), user);
    new.databases.get_mut(&db).unwrap().perms.insert(Securable::Database(db.clone()), granted(&["CONNECT"]));
    let statements = ms::create_login(&s, &new, Some(PW), false).unwrap();
    assert!(!users::preview(x.admin.dialect(), &statements).contains("Sv!"), "password in the preview");
    run(&x.admin, statements).await;
    let base = ms_login(x, &s, &x.user).await;
    assert_eq!(ms_perms(&base.databases[&db].perms), ms_perms(&new.databases[&db].perms));
    assert_eq!(base.databases[&db].default_schema, "app");
    assert!(base.check_policy && !base.disabled);
    assert!(ms::list_logins(&mut c).await.unwrap().iter().any(|l| l.name == x.user));
    login_as(&x.profile, &x.user, PW, "master").await.expect("sign in");

    // A role of our own.
    let role = DbState { db: db.clone(), ..Default::default() };
    let mut wanted = DbState { db: db.clone(), name: "sv_users_readers".into(), role: true, ..Default::default() };
    let schema = Securable::Schema { db: db.clone(), schema: "app".into() };
    wanted.perms.insert(schema.clone(), granted(&["EXECUTE"]));
    run(&x.admin, ms::principal_changes(&s, &role, &wanted, None).unwrap()).await;
    let got = ms::principal(&mut c, &s, &db, "sv_users_readers").await.unwrap().expect("role");
    assert!(got.role);
    assert_eq!(ms_perms(&got.perms), ms_perms(&wanted.perms));

    // Every level, with grant, grant option and deny.
    let on = |name: &str, kind| Securable::Object { db: db.clone(), schema: "app".into(), name: name.into(), kind };
    let column = |n: &str| Securable::Column { db: db.clone(), schema: "app".into(), table: "t".into(), column: n.into() };
    let database = Securable::Database(db.clone());
    let table = on("t", Kind::Table);
    let mut g = base.clone();
    g.server_roles.insert("dbcreator".into());
    g.perms.insert(
        Securable::Server,
        states(&[("CONNECT SQL", State::Grant), ("VIEW SERVER STATE", State::GrantOption), ("ALTER TRACE", State::Deny)]),
    );
    let u = g.databases.get_mut(&db).unwrap();
    u.member_of.insert("sv_users_readers".into());
    u.perms.insert(database.clone(), states(&[("CONNECT", State::Grant), ("CREATE TABLE", State::Grant), ("SHOWPLAN", State::Deny)]));
    u.perms.insert(schema.clone(), states(&[("SELECT", State::GrantOption), ("INSERT", State::Grant), ("ALTER", State::Grant)]));
    u.perms.insert(table.clone(), states(&[("DELETE", State::Deny), ("UPDATE", State::Grant)]));
    u.perms.insert(on("v", Kind::View), states(&[("SELECT", State::Grant)]));
    u.perms.insert(column("a"), states(&[("SELECT", State::Deny), ("REFERENCES", State::Grant)]));
    u.perms.insert(column("b"), states(&[("SELECT", State::GrantOption)]));
    u.perms.insert(on("p", Kind::Procedure), states(&[("EXECUTE", State::GrantOption)]));
    u.perms.insert(on("f", Kind::Function), states(&[("EXECUTE", State::Deny)]));
    u.perms.insert(on("tf", Kind::TableFunction), granted(&["SELECT"]));
    let g = ms_apply(x, &s, &base, &g).await;

    // What was granted works, what was denied does not.
    let as_user = login_as(&x.profile, &x.user, PW, &db).await.unwrap();
    let mut uc = as_user.conn().await.unwrap();
    for allowed in [
        "SELECT b FROM app.t",
        "SELECT a FROM app.v",
        "INSERT INTO app.t (a, b) VALUES (1, 2)",
        "UPDATE app.t SET c = 3",
        "EXEC app.p",
        "SELECT * FROM app.tf()",
        "SELECT session_id FROM sys.dm_exec_sessions",
    ] {
        exec(&mut uc, allowed).await;
    }
    for denied in ["SELECT a FROM app.t", "DELETE FROM app.t", "SELECT app.f()", "SELECT * FROM dbo.secret"] {
        assert!(attempt(&mut uc, denied).await.is_some(), "{denied} should fail");
    }
    drop(uc);
    drop(as_user);

    // Grant to deny, deny to grant, take options away, revoke.
    let mut less = g.clone();
    less.perms.insert(Securable::Server, states(&[("CONNECT SQL", State::Grant), ("VIEW SERVER STATE", State::Grant)]));
    less.server_roles.clear();
    let u = less.databases.get_mut(&db).unwrap();
    u.default_schema = "dbo".into();
    u.perms.insert(database.clone(), states(&[("CONNECT", State::Grant), ("SHOWPLAN", State::Grant)]));
    u.perms.insert(schema.clone(), states(&[("SELECT", State::Grant), ("INSERT", State::Deny)]));
    u.perms.insert(table.clone(), states(&[("DELETE", State::Grant), ("UPDATE", State::GrantOption)]));
    u.perms.remove(&column("b"));
    u.perms.insert(column("a"), states(&[("REFERENCES", State::Grant)]));
    u.perms.insert(on("p", Kind::Procedure), states(&[("EXECUTE", State::Deny)]));
    u.perms.remove(&on("f", Kind::Function));
    let less = ms_apply(x, &s, &g, &less).await;
    let as_user = login_as(&x.profile, &x.user, PW, &db).await.unwrap();
    let mut uc = as_user.conn().await.unwrap();
    exec(&mut uc, "DELETE FROM app.t; SELECT a FROM app.t; SELECT app.f()").await;
    for denied in ["INSERT INTO app.t (a) VALUES (1)", "EXEC app.p"] {
        assert!(attempt(&mut uc, denied).await.is_some(), "{denied} should fail");
    }
    drop(uc);
    drop(as_user);

    // Rename, disable, enable, a new password.
    let mut renamed = less.clone();
    renamed.name = x.renamed.clone();
    renamed.disabled = true;
    renamed.default_database = "master".into();
    renamed.check_policy = false;
    let renamed = ms_apply(x, &s, &less, &renamed).await;
    assert!(login_as(&x.profile, &x.renamed, PW, &db).await.is_err(), "disabled");
    let mut enabled = renamed.clone();
    enabled.disabled = false;
    enabled.check_policy = true;
    enabled.check_expiration = true;
    run(&x.admin, ms::login_changes(&s, &renamed, &enabled, Some(PW2), false).unwrap()).await;
    let state = ms_login(x, &s, &x.renamed).await;
    assert!(state.check_policy && state.check_expiration && !state.disabled);
    assert!(login_as(&x.profile, &x.renamed, PW, &db).await.is_err());
    login_as(&x.profile, &x.renamed, PW2, &db).await.expect("sign in with the new password");

    // Clone: same roles and permissions, a user of its own.
    let copy = ms::clone_login(&state, &x.copy);
    run(&x.admin, ms::create_login(&s, &copy, Some(PW), false).unwrap()).await;
    let got = ms_login(x, &s, &x.copy).await;
    assert_eq!(got.databases[&db].name, x.copy);
    assert_eq!(ms_perms(&got.databases[&db].perms), ms_perms(&state.databases[&db].perms));
    assert_eq!(got.databases[&db].member_of, state.databases[&db].member_of);
    assert_eq!(ms_perms(&got.perms), ms_perms(&state.perms));
    let as_copy = login_as(&x.profile, &x.copy, PW, &db).await.unwrap();
    exec(&mut as_copy.conn().await.unwrap(), "SELECT a FROM app.v").await;
    drop(as_copy);

    // Orphan a user by dropping only its login, then point it at another.
    let mut other = LoginState { name: x.other.clone(), ..Default::default() };
    other.databases.insert(db.clone(), DbState { db: db.clone(), name: x.other.clone(), login: x.other.clone(), ..Default::default() });
    other.databases.get_mut(&db).unwrap().perms.insert(database.clone(), granted(&["CONNECT", "SELECT"]));
    run(&x.admin, ms::create_login(&s, &other, Some(PW), false).unwrap()).await;
    exec(&mut c, &format!("DROP LOGIN [{}]", x.other)).await;
    let listed = ms::list_principals(&mut c, &s, &db).await.unwrap();
    assert!(listed.iter().any(|p| p.name == x.other && p.orphaned), "{listed:?}");
    assert!(listed.iter().any(|p| p.name == x.copy && !p.orphaned));
    assert!(listed.iter().any(|p| p.name == "db_datareader" && p.role && p.fixed));
    let orphan = ms::principal(&mut c, &s, &db, &x.other).await.unwrap().unwrap();
    assert!(orphan.orphaned);
    exec(&mut c, &format!("CREATE LOGIN [{}] WITH PASSWORD = N'{}'", x.other, PW.replace('\'', "''"))).await;
    run(&x.admin, ms::remap(&orphan, &x.other).unwrap()).await;
    let mapped = ms::principal(&mut c, &s, &db, &x.other).await.unwrap().unwrap();
    assert!(!mapped.orphaned && mapped.login == x.other, "{mapped:?}");
    login_as(&x.profile, &x.other, PW, &db).await.expect("remapped");

    // The renamed login owns a schema, a role and a database, and passed a
    // permission on; all of that stands in the way of dropping it.
    exec(&mut c, &inside(&format!("CREATE SCHEMA owned AUTHORIZATION [{}]", x.user))).await;
    exec(&mut c, &inside(&format!("CREATE ROLE sv_users_owned AUTHORIZATION [{}]", x.user))).await;
    exec(&mut c, &inside(&format!("GRANT SELECT ON SCHEMA::app TO [{}] WITH GRANT OPTION", x.user))).await;
    exec(&mut c, &inside(&format!("EXECUTE AS USER = '{}'; GRANT SELECT ON SCHEMA::app TO sv_users_owned; REVERT", x.user))).await;
    let owned_db = format!("{db}_owned");
    exec(&mut c, &format!("CREATE DATABASE [{owned_db}]")).await;
    exec(&mut c, &format!("ALTER AUTHORIZATION ON DATABASE::[{owned_db}] TO [{}]", x.renamed)).await;
    let owned = ms::owned_databases(&mut c, &x.renamed).await.unwrap();
    assert_eq!(owned, std::slice::from_ref(&owned_db));
    let state = ms_login(x, &s, &x.renamed).await;
    let held = &state.databases[&db];
    assert_eq!((&held.owned_schemas[..], &held.owned_roles[..]), (&["owned".to_string()][..], &["sv_users_owned".to_string()][..]));
    run(&x.admin, ms::drop_login(&state, &owned, true)).await;
    exec(&mut c, &format!("ALTER DATABASE [{owned_db}] SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE [{owned_db}]")).await;
    for name in [&x.copy, &x.other] {
        let state = ms_login(x, &s, name).await;
        run(&x.admin, ms::drop_login(&state, &[], true)).await;
    }
    let readers = ms::principal(&mut c, &s, &db, "sv_users_readers").await.unwrap().unwrap();
    run(&x.admin, ms::drop_principal(&readers)).await;
    let left = ms::list_principals(&mut c, &s, &db).await.unwrap();
    assert!(!left.iter().any(|p| p.name.starts_with("sv_users_") && !p.role), "{left:?}");
    assert!(!ms::list_logins(&mut c).await.unwrap().iter().any(|l| [&x.user, &x.renamed, &x.copy, &x.other].contains(&&l.name)));

    // Users without a login, and contained users where the server takes them.
    let blank = DbState { db: db.clone(), ..Default::default() };
    let mut lone = DbState { db: db.clone(), name: "sv_users_nologin".into(), kind: UserKind::WithoutLogin, ..Default::default() };
    lone.perms.insert(database.clone(), granted(&["CONNECT", "SELECT"]));
    run(&x.admin, ms::principal_changes(&s, &blank, &lone, None).unwrap()).await;
    let got = ms::principal(&mut c, &s, &db, "sv_users_nologin").await.unwrap().unwrap();
    assert_eq!((got.kind, ms_perms(&got.perms)), (UserKind::WithoutLogin, ms_perms(&lone.perms)));
    let mut moved = got.clone();
    moved.name = "sv_users_nologin2".into();
    run(&x.admin, ms::principal_changes(&s, &got, &moved, None).unwrap()).await;
    let got = ms::principal(&mut c, &s, &db, "sv_users_nologin2").await.unwrap().unwrap();
    run(&x.admin, ms::drop_principal(&got)).await;

    if s.databases.iter().any(|d| d.name == db && d.contained) {
        let mut own = DbState { db: db.clone(), name: "sv_users_contained".into(), kind: UserKind::Contained, ..Default::default() };
        own.perms.insert(database.clone(), granted(&["CONNECT"]));
        let statements = ms::principal_changes(&s, &blank, &own, Some(PW)).unwrap();
        assert!(!users::preview(x.admin.dialect(), &statements).contains("Sv!"));
        run(&x.admin, statements).await;
        login_as(&x.profile, "sv_users_contained", PW, &db).await.expect("contained sign in");
        let got = ms::principal(&mut c, &s, &db, "sv_users_contained").await.unwrap().unwrap();
        assert_eq!(got.kind, UserKind::Contained);
        run(&x.admin, ms::principal_changes(&s, &got, &got, Some(PW2)).unwrap()).await;
        login_as(&x.profile, "sv_users_contained", PW2, &db).await.expect("new password");
        run(&x.admin, ms::drop_principal(&got)).await;
    } else {
        eprintln!("contained database authentication is off: contained users not tried");
    }
}

/// A login that may not see the others still manages what it can, and says so.
async fn ms_limited(x: &Ms) {
    let mut c = x.admin.conn().await.unwrap();
    exec(&mut c, &format!("CREATE LOGIN [{}] WITH PASSWORD = N'{}'", x.other, PW.replace('\'', "''"))).await;
    let session = login_as(&x.profile, &x.other, PW, "master").await.unwrap();
    let mut u = session.conn().await.unwrap();
    let s = ms::server(&mut u).await.expect("server");
    assert_eq!(s.logins, Access::Limited);
    let logins = ms::list_logins(&mut u).await.unwrap();
    assert!(logins.iter().any(|l| l.name == x.other), "{logins:?}");
    drop(u);
    drop(session);
    // The killed pool may linger; the drop waits for the session to end.
    for _ in 0..20 {
        if attempt(&mut c, &format!("DROP LOGIN [{}]", x.other)).await.is_none() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    panic!("could not drop {}", x.other);
}

#[tokio::test]
async fn sql_server() {
    let Some((admin, profile, _)) = open("SQLVANTA_TEST_MSSQL_URL", |_| {}).await else { return };
    let db = unique("db");
    let mut c = admin.conn().await.unwrap();
    let contained = "SELECT 1 FROM sys.configurations WHERE name = 'contained database authentication' AND value_in_use = 1";
    let out = c.execute_script(contained, &ExecOptions::default(), &CancelToken::new(), |_, _| {}).await;
    let on = out.first().and_then(|o| o.result_sets.first()).is_some_and(|r| !r.rows.is_empty());
    let containment = if on { " CONTAINMENT = PARTIAL" } else { "" };
    exec(&mut c, &format!("CREATE DATABASE [{db}]{containment}")).await;
    let x = std::sync::Arc::new(Ms {
        admin,
        profile,
        db: db.clone(),
        user: unique("a"),
        renamed: unique("b"),
        copy: unique("c"),
        other: unique("d"),
    });
    let y = x.clone();
    let result = tokio::spawn(async move {
        ms_cases(&y).await;
        ms_limited(&y).await;
    })
    .await;
    // Clean up whatever is left, also after a failure.
    for database in [format!("{db}_owned"), db.clone()] {
        let sql = format!(
            "IF DB_ID(N'{database}') IS NOT NULL BEGIN ALTER DATABASE [{database}] SET SINGLE_USER WITH ROLLBACK IMMEDIATE; \
             DROP DATABASE [{database}] END"
        );
        exec(&mut c, &sql).await;
    }
    for login in [&x.user, &x.renamed, &x.copy, &x.other] {
        let _ = attempt(&mut c, &format!("IF SUSER_ID(N'{login}') IS NOT NULL DROP LOGIN [{login}]")).await;
    }
    result.expect("SQL Server login cases");
}
