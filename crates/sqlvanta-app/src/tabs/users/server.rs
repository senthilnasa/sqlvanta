//! PostgreSQL roles and SQL Server logins, users and roles: the principal on
//! top, the object tree on the left, and on the right its settings, its
//! membership or what it may do with the selected object. "Save changes"
//! writes only the difference and shows the SQL first.

mod dialogs;
mod oracle;
mod panes;

use crate::i18n::{mark, tr};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::hash::Hash;
use std::sync::Arc;

use egui::RichText;
use sqlvanta_core::engine::Dialect;
use sqlvanta_core::users::mssql::{self as ms, Access, DbState, LoginState, PrincipalEntry};
use sqlvanta_core::users::oracle as ora;
use sqlvanta_core::users::postgres::{self as pg, RoleEntry, RoleState};
use sqlvanta_core::users::{self, Kind, Permissions, Securable, State, States, Stmt};
use uuid::Uuid;
use zeroize::Zeroizing;

use super::common::{self, Line};
use crate::explorer::ObjCmd;
use crate::icons::Icon;
use crate::runtime::{self, Task};
use crate::tabs::{AppCtx, ServerHandle};
use crate::theme;

/// The role, login, user or database role being edited.
#[derive(Clone, PartialEq, Eq)]
enum Who {
    Role { name: String, public: bool },
    Login(String),
    Principal { db: String, name: String },
}

impl Who {
    fn name(&self) -> &str {
        match self {
            Who::Role { name, .. } | Who::Login(name) | Who::Principal { name, .. } => name,
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
enum Edit {
    Role(RoleState),
    Login(Box<LoginState>),
    Principal(DbState),
    Oracle(Box<ora::Account>),
}

impl Edit {
    fn name(&self) -> &str {
        match self {
            Edit::Role(r) => &r.name,
            Edit::Login(l) => &l.name,
            Edit::Principal(p) => &p.name,
            Edit::Oracle(a) => &a.name,
        }
    }

    fn who(&self) -> Who {
        match self {
            Edit::Role(r) => Who::Role { name: r.name.clone(), public: r.public },
            Edit::Login(l) => Who::Login(l.name.clone()),
            Edit::Principal(p) => Who::Principal { db: p.db.clone(), name: p.name.clone() },
            Edit::Oracle(a) => Who::Role { name: a.name.clone(), public: a.public },
        }
    }

    /// Every set of permissions held.
    fn maps(&self) -> Vec<&Permissions> {
        match self {
            Edit::Role(r) => vec![&r.perms],
            Edit::Login(l) => std::iter::once(&l.perms).chain(l.databases.values().map(|d| &d.perms)).collect(),
            Edit::Principal(p) => vec![&p.perms],
            Edit::Oracle(a) => vec![&a.perms],
        }
    }

    fn get(&self, on: &Securable) -> Option<&States> {
        self.maps().into_iter().find_map(|m| m.get(on))
    }

    /// The database a securable belongs to (SQL Server).
    fn database_of(on: &Securable) -> Option<&str> {
        match on {
            Securable::Database(db) | Securable::Schema { db, .. } | Securable::Object { db, .. } | Securable::Column { db, .. } => {
                Some(db)
            }
            Securable::Server | Securable::Default { .. } => None,
        }
    }

    fn set(&mut self, on: &Securable, states: States) {
        let map = match self {
            Edit::Role(r) => &mut r.perms,
            Edit::Principal(p) => &mut p.perms,
            Edit::Oracle(a) => &mut a.perms,
            Edit::Login(l) => match Self::database_of(on) {
                None => &mut l.perms,
                Some(db) => {
                    let login = l.name.clone();
                    let Some(user) = l.databases.get_mut(db) else { return };
                    // Ticking a permission gives the login a user there.
                    if user.name.is_empty() && !states.is_empty() {
                        map_user(user, &login);
                    }
                    &mut user.perms
                }
            },
        };
        map.insert(on.clone(), states);
    }

    /// Without empty entries, so two states compare.
    fn normalized(&self) -> Edit {
        let mut e = self.clone();
        match &mut e {
            Edit::Role(r) => r.perms = users::pruned(&r.perms),
            Edit::Principal(p) => p.perms = users::pruned(&p.perms),
            Edit::Oracle(a) => a.perms = users::pruned(&a.perms),
            Edit::Login(l) => {
                l.perms = users::pruned(&l.perms);
                for u in l.databases.values_mut() {
                    if u.name.is_empty() {
                        *u = DbState { db: u.db.clone(), kind: u.kind, login: u.login.clone(), ..Default::default() };
                    }
                    u.perms = users::pruned(&u.perms);
                }
            }
        }
        e
    }
}

/// Give a login a user in a database, named like it.
fn map_user(user: &mut DbState, login: &str) {
    user.name = login.to_string();
    user.default_schema = "dbo".into();
    user.perms.entry(Securable::Database(user.db.clone())).or_default().insert("CONNECT".into(), State::Grant);
}

#[derive(Clone)]
enum Engine {
    Pg(Arc<pg::Server>),
    Ms(Arc<ms::Server>),
    Ora(Arc<ora::Server>),
}

impl Engine {
    fn privileges(&self, on: &Securable) -> Vec<String> {
        match self {
            Engine::Pg(s) => pg::privileges(s, on).into_iter().map(str::to_string).collect(),
            Engine::Ms(s) => ms::privileges(s, on),
            Engine::Ora(s) => ora::privileges(s, on),
        }
    }
    fn dialect(&self) -> Dialect {
        match self {
            Engine::Pg(_) => Dialect::Postgres,
            Engine::Ms(_) => Dialect::SqlServer,
            Engine::Ora(_) => Dialect::Oracle,
        }
    }
}

/// An entry of the list to choose from.
#[derive(Clone)]
struct Entry {
    who: Who,
    note: &'static str,
}

/// What the current scope offers.
#[derive(Default, Clone)]
struct Lists {
    entries: Vec<Entry>,
    /// PostgreSQL: every role, for membership and ownership.
    roles: Vec<RoleEntry>,
    logins: Vec<ms::LoginEntry>,
    /// Oracle: every user and role.
    oracle: Vec<ora::Principal>,
}

/// The selected principal as the server has it.
struct Held {
    state: Edit,
    /// What everyone holds (PostgreSQL).
    public: Permissions,
}

/// Values loaded on demand, once.
struct Lazy<K, V> {
    done: HashMap<K, V>,
    tasks: HashMap<K, Task<Result<V, String>>>,
}

impl<K, V> Default for Lazy<K, V> {
    fn default() -> Self {
        Self { done: HashMap::new(), tasks: HashMap::new() }
    }
}

impl<K: Clone + Eq + Hash, V: Clone + Default + Send + 'static> Lazy<K, V> {
    fn get<F>(&mut self, ctx: &egui::Context, key: &K, load: impl FnOnce() -> F) -> Option<V>
    where
        F: Future<Output = Result<V, String>> + Send + 'static,
    {
        if let Some(v) = self.done.get(key) {
            return Some(v.clone());
        }
        if !self.tasks.contains_key(key) {
            self.tasks.insert(key.clone(), runtime::spawn(ctx, load()));
        }
        None
    }

    fn poll(&mut self, errors: &mut Vec<String>) {
        let done = &mut self.done;
        self.tasks.retain(|key, task| match task.take() {
            Some(result) => {
                done.insert(
                    key.clone(),
                    result.unwrap_or_else(|e| {
                        errors.push(e);
                        V::default()
                    }),
                );
                false
            }
            None => true,
        });
    }

    fn clear(&mut self) {
        self.done.clear();
        self.tasks.clear();
    }
}

#[derive(Default)]
struct Cache {
    /// Schemas of a database (SQL Server).
    schemas: Lazy<String, Vec<String>>,
    /// Objects of `(database, schema)`.
    objects: Lazy<(String, String), Vec<(Kind, String)>>,
    /// Columns of `(database, schema, table)`.
    columns: Lazy<(String, String, String), Vec<String>>,
    /// Users and roles of a database (SQL Server).
    principals: Lazy<String, Vec<PrincipalEntry>>,
}

impl Cache {
    fn clear(&mut self) {
        self.schemas.clear();
        self.objects.clear();
        self.columns.clear();
        self.principals.clear();
    }
}

/// A node of the tree.
#[derive(Clone, PartialEq, Eq, Hash)]
enum Node {
    Account,
    Membership,
    /// The list of default privileges (PostgreSQL).
    Defaults,
    On(Securable),
}

/// Statements waiting for approval.
struct Pending {
    title: String,
    warnings: Vec<String>,
    statements: Vec<Stmt>,
    success: String,
    ok: &'static str,
    danger: bool,
    /// What to select afterwards.
    then: Option<Who>,
    /// The permissions that should be there afterwards.
    expect: Option<Edit>,
}

struct Row {
    depth: usize,
    node: Node,
    label: String,
    note: String,
    icon: Icon,
    open: Option<bool>,
}

struct Start {
    engine: Engine,
    lists: Lists,
}

/// What the running statements should leave behind.
#[derive(Default)]
struct After {
    message: String,
    then: Option<Who>,
    expect: Option<Edit>,
}

pub struct ServerUsers {
    handle: ServerHandle,
    id: Uuid,
    start: Task<Result<Start, String>>,
    engine: Option<Engine>,
    lists: Lists,
    /// SQL Server: `None` for the logins of the server, else a database.
    scope: Option<String>,
    error: Option<String>,
    filter: String,
    scope_filter: String,
    object_filter: String,
    held: Option<Held>,
    load: Task<Result<Held, String>>,
    edit: Option<Edit>,
    pw: Zeroizing<String>,
    pw2: Zeroizing<String>,
    must_change: bool,
    node: Node,
    expanded: HashSet<Securable>,
    defaults_open: bool,
    only_privileged: bool,
    cache: Cache,
    /// The "add default privileges" row.
    new_default: panes::NewDefault,
    remap_to: String,
    dialog: Option<dialogs::Dialog>,
    dialog_error: Option<String>,
    preparing: Task<Result<dialogs::Dialog, String>>,
    pending: Option<Pending>,
    run: Task<Result<(), String>>,
    after: After,
    intent: Option<ObjCmd>,
}

async fn lists(c: &mut sqlvanta_core::engine::Connection, engine: &Engine, scope: Option<&str>) -> sqlvanta_core::Result<Lists> {
    let mut out = Lists::default();
    match engine {
        Engine::Pg(_) => {
            out.roles = pg::list_roles(c).await?;
            out.entries.push(Entry { who: Who::Role { name: pg::PUBLIC.into(), public: true }, note: mark("everyone") });
            out.entries.extend(
                out.roles.iter().filter(|r| !r.builtin).map(|r| Entry {
                    who: Who::Role { name: r.name.clone(), public: false },
                    note: if r.login { "" } else { mark("group") },
                }),
            );
        }
        Engine::Ora(_) => {
            out.oracle = ora::list(c).await?;
            out.entries.push(Entry { who: Who::Role { name: ora::PUBLIC.into(), public: true }, note: mark("everyone") });
            out.entries.extend(
                out.oracle.iter().filter(|p| !p.builtin).map(|p| Entry {
                    who: Who::Role { name: p.name.clone(), public: false },
                    note: if p.role { mark("role") } else { "" },
                }),
            );
        }
        Engine::Ms(s) => {
            if s.logins != Access::Unavailable {
                out.logins = ms::list_logins(c).await?;
            }
            match scope {
                None => out.entries.extend(
                    out.logins
                        .iter()
                        .map(|l| Entry { who: Who::Login(l.name.clone()), note: if l.disabled { mark("disabled") } else { "" } }),
                ),
                Some(db) => out.entries.extend(ms::list_principals(c, s, db).await?.into_iter().map(|p| Entry {
                    who: Who::Principal { db: db.to_string(), name: p.name },
                    note: match (p.orphaned, p.role) {
                        (true, _) => mark("orphaned"),
                        (_, true) => mark("role"),
                        _ => "",
                    },
                })),
            }
        }
    }
    Ok(out)
}

impl ServerUsers {
    pub fn new(handle: ServerHandle) -> Self {
        Self {
            handle,
            id: Uuid::new_v4(),
            start: Task::idle(),
            engine: None,
            lists: Lists::default(),
            scope: None,
            error: None,
            filter: String::new(),
            scope_filter: String::new(),
            object_filter: String::new(),
            held: None,
            load: Task::idle(),
            edit: None,
            pw: Default::default(),
            pw2: Default::default(),
            must_change: false,
            node: Node::Account,
            expanded: HashSet::new(),
            defaults_open: true,
            only_privileged: false,
            cache: Cache::default(),
            new_default: Default::default(),
            remap_to: String::new(),
            dialog: None,
            dialog_error: None,
            preparing: Task::idle(),
            pending: None,
            run: Task::idle(),
            after: After::default(),
            intent: None,
        }
    }

    /// Read the server and the list of the scope again.
    pub fn reload(&mut self, egui_ctx: &egui::Context) {
        let session = self.handle.session.clone();
        let major = session.info().major;
        let scope = self.scope.clone();
        self.cache.clear();
        self.error = None;
        self.start = runtime::spawn(egui_ctx, async move {
            let err = |e: sqlvanta_core::Error| e.to_string();
            let mut c = session.conn().await.map_err(err)?;
            let engine = match session.dialect() {
                Dialect::Postgres => Engine::Pg(Arc::new(pg::server(&mut c).await.map_err(err)?)),
                Dialect::Oracle => Engine::Ora(Arc::new(ora::server(&mut c, major).await.map_err(err)?)),
                _ => Engine::Ms(Arc::new(ms::server(&mut c).await.map_err(err)?)),
            };
            // Without server logins only databases can be shown.
            let scope = match &engine {
                Engine::Ms(s) if s.logins == Access::Unavailable => scope.or_else(|| s.databases.first().map(|d| d.name.clone())),
                _ => scope,
            };
            let lists = lists(&mut c, &engine, scope.as_deref()).await.map_err(err)?;
            Ok(Start { engine, lists })
        });
    }

    fn select(&mut self, egui_ctx: &egui::Context, who: Who) {
        let Some(engine) = self.engine.clone() else { return };
        let session = self.handle.session.clone();
        self.held = None;
        self.edit = None;
        self.error = None;
        self.load = runtime::spawn(egui_ctx, async move {
            let err = |e: sqlvanta_core::Error| e.to_string();
            let mut c = session.conn().await.map_err(err)?;
            let mut public = Permissions::new();
            let state = match (&engine, &who) {
                (Engine::Pg(s), Who::Role { name, public: everyone }) => {
                    if !everyone {
                        public = pg::role(&mut c, s, pg::PUBLIC, true).await.map_err(err)?.perms;
                    }
                    Edit::Role(pg::role(&mut c, s, name, *everyone).await.map_err(err)?)
                }
                (Engine::Ora(_), Who::Role { name, .. }) => Edit::Oracle(Box::new(ora::state(&mut c, name).await.map_err(err)?)),
                (Engine::Ms(s), Who::Login(name)) => Edit::Login(Box::new(ms::login(&mut c, s, name).await.map_err(err)?)),
                (Engine::Ms(s), Who::Principal { db, name }) => {
                    let found = ms::principal(&mut c, s, db, name).await.map_err(err)?;
                    Edit::Principal(found.ok_or_else(|| tr!("{name} no longer exists in {db}", name = name, db = db))?)
                }
                _ => return Err(tr("Not available on this server").into()),
            };
            Ok(Held { state, public })
        });
    }

    /// Show the held values again.
    fn revert(&mut self) {
        self.edit = self.held.as_ref().map(|h| h.state.clone());
        self.pw = Default::default();
        self.pw2 = Default::default();
        self.must_change = false;
    }

    pub fn changed(&self) -> bool {
        match (&self.held, &self.edit) {
            (Some(h), Some(e)) => !self.pw.is_empty() || e.normalized() != h.state.normalized(),
            _ => false,
        }
    }

    fn save_plan(&self) -> Result<Pending, String> {
        let (Some(engine), Some(held), Some(edit)) = (&self.engine, &self.held, &self.edit) else {
            return Err(tr("Choose what to change first").into());
        };
        if *self.pw != *self.pw2 {
            return Err(tr("The passwords do not match").into());
        }
        let err = |e: sqlvanta_core::Error| e.to_string();
        let password = (!self.pw.is_empty()).then(|| self.pw.as_str());
        let statements = match (engine, &held.state, edit) {
            (Engine::Pg(s), Edit::Role(old), Edit::Role(new)) => pg::changes(s, old, new, password).map_err(err)?,
            (Engine::Ora(_), Edit::Oracle(old), Edit::Oracle(new)) => ora::changes(old, new, password).map_err(err)?,
            (Engine::Ms(s), Edit::Login(old), Edit::Login(new)) => {
                ms::login_changes(s, old, new, password, self.must_change).map_err(err)?
            }
            (Engine::Ms(s), Edit::Principal(old), Edit::Principal(new)) => ms::principal_changes(s, old, new, password).map_err(err)?,
            _ => return Err(tr("Not available on this server").into()),
        };
        if statements.is_empty() {
            return Err(tr("Nothing has changed").into());
        }
        let drops = statements.iter().any(|s| s.shown.starts_with("DROP USER"));
        Ok(Pending {
            title: tr!("Save changes for {name}", name = held.state.name()),
            warnings: drops.then(|| tr("This removes database users.").to_string()).into_iter().collect(),
            statements,
            success: tr("Changes saved").into(),
            ok: tr("Apply"),
            danger: drops,
            then: Some(edit.who()),
            expect: Some(edit.normalized()),
        })
    }

    pub fn save(&mut self) {
        match self.save_plan() {
            Ok(p) => {
                self.error = None;
                self.pending = Some(p);
            }
            Err(e) => self.error = Some(e),
        }
    }

    fn execute(&mut self, egui_ctx: &egui::Context, p: Pending) {
        let session = self.handle.session.clone();
        self.after = After { message: p.success, then: p.then, expect: p.expect };
        let statements = p.statements;
        self.run = runtime::spawn(egui_ctx, async move { users::run(&session, &statements).await.map_err(|e| e.to_string()) });
    }

    fn poll(&mut self, ctx: &mut AppCtx, egui_ctx: &egui::Context) {
        if let Some(r) = self.start.take() {
            match r {
                Ok(s) => self.started(egui_ctx, s),
                Err(e) => self.error = Some(e),
            }
        }
        if let Some(r) = self.load.take() {
            match r {
                Ok(h) => {
                    self.check_result(ctx, &h);
                    self.held = Some(h);
                    self.revert();
                    self.fit_node();
                }
                Err(e) => self.error = Some(e),
            }
        }
        if let Some(r) = self.preparing.take() {
            match r {
                Ok(d) => self.dialog = Some(d),
                Err(e) => self.error = Some(e),
            }
        }
        if let Some(r) = self.run.take() {
            match r {
                Ok(()) => {
                    ctx.toasts.success(std::mem::take(&mut self.after.message));
                    self.held = None;
                    self.reload(egui_ctx);
                }
                Err(e) => {
                    ctx.toasts.error(e.clone());
                    // Some statements may have run: show what the server has.
                    self.after = After::default();
                    if let Some(who) = self.held.as_ref().map(|h| h.state.who()) {
                        self.select(egui_ctx, who);
                    }
                    self.error = Some(e);
                }
            }
        }
        let mut errors = Vec::new();
        self.cache.schemas.poll(&mut errors);
        self.cache.objects.poll(&mut errors);
        self.cache.columns.poll(&mut errors);
        self.cache.principals.poll(&mut errors);
        for e in errors {
            ctx.toasts.error(e);
        }
    }

    fn started(&mut self, egui_ctx: &egui::Context, s: Start) {
        if let Engine::Ms(server) = &s.engine {
            if server.logins == Access::Unavailable && self.scope.is_none() {
                self.scope = server.databases.first().map(|d| d.name.clone());
            }
        }
        self.lists = s.lists;
        self.engine = Some(s.engine);
        // Keep the selection, else who we are connected as.
        let me = self.handle.session.info().current_user.clone();
        let listed = |w: &Who| self.lists.entries.iter().any(|e| e.who == *w);
        let wanted = self.after.then.take().or_else(|| self.held.as_ref().map(|h| h.state.who()));
        let pick = wanted
            .filter(|w| listed(w))
            .or_else(|| self.lists.entries.iter().find(|e| e.who.name() == me).map(|e| e.who.clone()))
            .or_else(|| self.lists.entries.first().map(|e| e.who.clone()));
        match pick {
            Some(who) => self.select(egui_ctx, who),
            None => {
                self.held = None;
                self.edit = None;
            }
        }
    }

    /// Say so when the server did not end up with what was asked for.
    fn check_result(&mut self, ctx: &mut AppCtx, held: &Held) {
        let Some(wanted) = self.after.expect.take() else { return };
        if wanted.who() != held.state.who() {
            return;
        }
        let got = held.state.normalized();
        let all: HashSet<&Securable> = wanted.maps().into_iter().chain(got.maps()).flat_map(|m| m.keys()).collect();
        let differ: Vec<String> = all.into_iter().filter(|on| wanted.get(on) != got.get(on)).map(Securable::label).collect();
        if let Some(first) = differ.first() {
            let more = if differ.len() > 1 { tr!(" and {len} more", len = differ.len() - 1) } else { String::new() };
            ctx.toasts.warn(tr!("The server holds something else on {first}{more}: a privilege granted by another role, or one covered by a wider grant, stays", first = first, more = more));
        }
    }

    /// Keep the selected node valid for the principal now shown.
    fn fit_node(&mut self) {
        let fits = match (&self.edit, &self.node) {
            (Some(Edit::Principal(p)), Node::On(on)) => Edit::database_of(on) == Some(&p.db),
            (Some(Edit::Principal(_)), Node::Defaults) => false,
            (Some(Edit::Login(_)), Node::Defaults) => false,
            (Some(Edit::Role(r)), Node::Membership) => !r.public,
            (Some(Edit::Oracle(a)), Node::Membership) => !a.public,
            (Some(Edit::Oracle(_)), Node::Defaults) => false,
            (Some(Edit::Role(_)), Node::On(Securable::Server)) => false,
            _ => true,
        };
        if !fits {
            self.node = Node::Account;
        }
        if let Some(Edit::Principal(p)) = &self.edit {
            self.expanded.insert(Securable::Database(p.db.clone()));
        }
    }

    fn marked(&self, on: &Securable) -> bool {
        let has = |e: &Edit| e.get(on).is_some_and(|s| !s.is_empty());
        self.edit.as_ref().is_some_and(has) || self.held.as_ref().is_some_and(|h| has(&h.state))
    }

    /// Whether anything is held on `on` or inside it.
    fn marked_within(&self, on: &Securable) -> bool {
        let current = match &self.engine {
            Some(Engine::Pg(s)) => s.database.clone(),
            _ => String::new(),
        };
        let inside = |other: &Securable| {
            let db = |d: &String| if d.is_empty() { current.clone() } else { d.clone() };
            match (on, other) {
                (a, b) if a == b => true,
                (Securable::Database(d), Securable::Schema { db: e, .. })
                | (Securable::Database(d), Securable::Object { db: e, .. })
                | (Securable::Database(d), Securable::Column { db: e, .. }) => *d == db(e),
                (Securable::Schema { db, schema }, Securable::Object { db: e, schema: t, .. })
                | (Securable::Schema { db, schema }, Securable::Column { db: e, schema: t, .. }) => db == e && schema == t,
                (
                    Securable::Object { db, schema, name, kind: Kind::Table | Kind::View },
                    Securable::Column { db: e, schema: t, table, .. },
                ) => db == e && schema == t && name == table,
                _ => false,
            }
        };
        let held = self.held.as_ref().map(|h| &h.state);
        self.edit.iter().chain(held).flat_map(Edit::maps).flat_map(|m| m.iter()).any(|(k, v)| !v.is_empty() && inside(k))
    }

    /// The object tree of the principal.
    fn rows(&mut self, egui_ctx: &egui::Context) -> Vec<Row> {
        let (Some(engine), Some(edit)) = (self.engine.clone(), self.edit.clone()) else { return Vec::new() };
        let line = |depth, node, label: &str, icon| Row { depth, node, label: label.into(), note: String::new(), icon, open: None };
        let mut out = Vec::new();
        match &edit {
            Edit::Role(r) => {
                out.push(line(0, Node::Account, if r.public { tr("About PUBLIC") } else { tr("Role and attributes") }, Icon::User));
                if !r.public {
                    out.push(line(0, Node::Membership, tr("Membership"), Icon::Folder));
                }
                let mut head = line(0, Node::Defaults, tr("Default privileges"), Icon::Key);
                head.open = Some(self.defaults_open);
                out.push(head);
                if self.defaults_open {
                    let held = self.held.as_ref().map(|h| h.state.maps());
                    let mut entries: Vec<&Securable> =
                        edit.maps().into_iter().chain(held.into_iter().flatten()).flat_map(|m| m.keys()).collect();
                    entries.sort();
                    entries.dedup();
                    for on in entries {
                        if let Securable::Default { owner, schema, kind } = on {
                            let place = if schema.is_empty() { tr("any schema") } else { schema };
                            let label = tr!(
                                "{to_ascii_lowercase} by {owner} in {place}",
                                to_ascii_lowercase = kind.sql().to_ascii_lowercase(),
                                owner = owner,
                                place = place
                            );
                            out.push(line(1, Node::On(on.clone()), &label, Icon::Key));
                        }
                    }
                }
            }
            Edit::Oracle(a) => {
                let what = match (a.public, a.role) {
                    (true, _) => tr("About PUBLIC"),
                    (_, true) => tr("Role"),
                    _ => tr("User and quotas"),
                };
                out.push(line(0, Node::Account, what, Icon::User));
                if !a.public {
                    out.push(line(0, Node::Membership, tr("Roles"), Icon::Folder));
                }
                out.push(line(0, Node::On(Securable::Server), tr("System privileges"), Icon::Server));
            }
            Edit::Login(_) => {
                out.push(line(0, Node::Account, tr("Login"), Icon::User));
                out.push(line(0, Node::Membership, tr("Server roles"), Icon::Folder));
                out.push(line(0, Node::On(Securable::Server), tr("Server permissions"), Icon::Server));
            }
            Edit::Principal(p) => {
                out.push(line(0, Node::Account, if p.role { tr("Database role") } else { tr("Database user") }, Icon::User));
                out.push(line(0, Node::Membership, if p.role { tr("Members and roles") } else { tr("Database roles") }, Icon::Folder));
            }
        }
        match &engine {
            Engine::Pg(s) => {
                let others = s.databases.iter().filter(|d| **d != s.database);
                for db in std::iter::once(&s.database).chain(others) {
                    let current = *db == s.database;
                    let on = Securable::Database(db.clone());
                    if self.only_privileged && !self.marked_within(&on) {
                        continue;
                    }
                    let mut row = line(0, Node::On(on.clone()), db, Icon::Database);
                    if current {
                        row.note = tr("connected").into();
                        row.open = Some(self.expanded.contains(&on));
                    }
                    out.push(row);
                    if current && self.expanded.contains(&on) {
                        for schema in &s.schemas {
                            self.schema_rows(egui_ctx, "", schema, &mut out);
                        }
                    }
                }
            }
            Engine::Ora(s) => {
                // Schemas of Oracle's own appear when something is held there.
                let mut schemas = s.schemas.clone();
                let held = self.held.as_ref().map(|h| h.state.maps()).unwrap_or_default();
                for on in edit.maps().into_iter().chain(held).flat_map(|m| m.keys()) {
                    if let Securable::Object { schema, .. } | Securable::Column { schema, .. } = on {
                        if !schemas.contains(schema) {
                            schemas.push(schema.clone());
                        }
                    }
                }
                schemas.sort();
                for schema in &schemas {
                    self.schema_rows(egui_ctx, "", schema, &mut out);
                }
            }
            Engine::Ms(s) => {
                let databases: Vec<String> = match &edit {
                    Edit::Principal(p) => vec![p.db.clone()],
                    _ => s.databases.iter().map(|d| d.name.clone()).collect(),
                };
                for db in databases {
                    let on = Securable::Database(db.clone());
                    if self.only_privileged && !self.marked_within(&on) {
                        continue;
                    }
                    let open = self.expanded.contains(&on);
                    let mut row = line(0, Node::On(on), &db, Icon::Database);
                    row.open = Some(open);
                    if let Edit::Login(l) = &edit {
                        row.note = match l.databases.get(&db) {
                            Some(u) if !u.name.is_empty() => tr!("user {name}", name = u.name),
                            _ => tr("no user").into(),
                        };
                    }
                    out.push(row);
                    if !open {
                        continue;
                    }
                    let (session, d) = (self.handle.session.clone(), db.clone());
                    let schemas = self.cache.schemas.get(egui_ctx, &db, move || async move {
                        let mut c = session.conn().await.map_err(|e| e.to_string())?;
                        ms::schemas(&mut c, &d).await.map_err(|e| e.to_string())
                    });
                    match schemas {
                        Some(schemas) => {
                            for schema in &schemas {
                                self.schema_rows(egui_ctx, &db, schema, &mut out);
                            }
                        }
                        None => out.push(line(1, Node::On(Securable::Database(db.clone())), tr("Loading…"), Icon::Refresh)),
                    }
                }
            }
        }
        out
    }

    fn schema_rows(&mut self, egui_ctx: &egui::Context, db: &str, schema: &str, out: &mut Vec<Row>) {
        let on = Securable::Schema { db: db.to_string(), schema: schema.to_string() };
        let filter = self.object_filter.to_lowercase();
        if self.only_privileged && !self.marked_within(&on) {
            return;
        }
        let open = self.expanded.contains(&on);
        let row = |depth, on: Securable, label: &str, icon, open| Row {
            depth,
            node: Node::On(on),
            label: label.into(),
            note: String::new(),
            icon,
            open,
        };
        out.push(row(1, on, schema, Icon::Folder, Some(open)));
        if !open {
            return;
        }
        let key = (db.to_string(), schema.to_string());
        let (session, k) = (self.handle.session.clone(), key.clone());
        let found = self.cache.objects.get(egui_ctx, &key, move || async move {
            let mut c = session.conn().await.map_err(|e| e.to_string())?;
            let r = match session.dialect() {
                Dialect::Postgres => pg::schema_objects(&mut c, &k.1).await,
                Dialect::Oracle => ora::schema_objects(&mut c, &k.1).await,
                _ => ms::schema_objects(&mut c, &k.0, &k.1).await,
            };
            r.map_err(|e| e.to_string())
        });
        let Some(found) = found else {
            out.push(row(2, Securable::Schema { db: db.into(), schema: schema.into() }, tr("Loading…"), Icon::Refresh, None));
            return;
        };
        for (kind, name) in &found {
            if !filter.is_empty() && !name.to_lowercase().contains(&filter) {
                continue;
            }
            let on = Securable::Object { db: db.into(), schema: schema.into(), name: name.clone(), kind: *kind };
            if self.only_privileged && !self.marked_within(&on) {
                continue;
            }
            let icon = match kind {
                Kind::Table => Icon::Table,
                Kind::View => Icon::View,
                Kind::Sequence => Icon::Index,
                Kind::Function | Kind::TableFunction => Icon::Function,
                Kind::Procedure => Icon::Procedure,
                Kind::Package => Icon::Function,
                Kind::Type => Icon::Text,
            };
            let table = matches!(kind, Kind::Table | Kind::View);
            let open = table.then(|| self.expanded.contains(&on));
            out.push(row(2, on, name, icon, open));
            if open != Some(true) {
                continue;
            }
            let key = (db.to_string(), schema.to_string(), name.clone());
            let (session, k) = (self.handle.session.clone(), key.clone());
            let columns = self.cache.columns.get(egui_ctx, &key, move || async move {
                let mut c = session.conn().await.map_err(|e| e.to_string())?;
                let r = match session.dialect() {
                    Dialect::Postgres => pg::columns(&mut c, &k.1, &k.2).await,
                    Dialect::Oracle => ora::columns(&mut c, &k.1, &k.2).await,
                    _ => ms::columns(&mut c, &k.0, &k.1, &k.2).await,
                };
                r.map_err(|e| e.to_string())
            });
            for column in columns.unwrap_or_default() {
                let on = Securable::Column { db: db.into(), schema: schema.into(), table: name.clone(), column: column.clone() };
                if !self.only_privileged || self.marked(&on) {
                    out.push(row(3, on, &column, Icon::Column, None));
                }
            }
        }
    }

    fn tree(&mut self, ui: &mut egui::Ui) {
        let rows = self.rows(ui.ctx());
        ui.checkbox(&mut self.only_privileged, tr("Show only objects with privileges"));
        ui.add(egui::TextEdit::singleline(&mut self.object_filter).hint_text(tr("Filter objects")).desired_width(f32::INFINITY));
        ui.separator();
        let h = common::row_height(ui);
        egui::ScrollArea::both().auto_shrink([false, false]).show_rows(ui, h, rows.len(), |ui, range| {
            for row in &rows[range] {
                let marked = match &row.node {
                    Node::On(on) => self.marked(on),
                    _ => false,
                };
                let line = Line {
                    depth: row.depth,
                    label: &row.label,
                    note: &row.note,
                    icon: row.icon,
                    open: row.open,
                    selected: self.node == row.node,
                    marked,
                };
                let clicked = common::tree_line(ui, h, line);
                if clicked.select {
                    self.node = row.node.clone();
                }
                if clicked.toggle {
                    self.toggle(&row.node);
                }
            }
        });
    }

    fn toggle(&mut self, node: &Node) {
        match node {
            Node::Defaults => self.defaults_open = !self.defaults_open,
            Node::On(on) if !self.expanded.remove(on) => {
                self.expanded.insert(on.clone());
            }
            _ => {}
        }
    }

    fn entry_text(&self, e: &Entry) -> String {
        match e.note {
            "" => e.who.name().to_string(),
            note => format!("{}  ({})", e.who.name(), crate::i18n::tr_or(note)),
        }
    }

    /// What the chooser calls its entries.
    fn noun(&self) -> &'static str {
        match (&self.engine, &self.scope) {
            (Some(Engine::Pg(_)), _) => tr("Role"),
            (Some(Engine::Ora(_)), _) => tr("User or role"),
            (_, None) => tr("Login"),
            _ => tr("User or role"),
        }
    }

    fn top(&mut self, ui: &mut egui::Ui, read_only: bool) {
        let Some(engine) = self.engine.clone() else { return };
        let egui_ctx = ui.ctx().clone();
        let mut pick = None;
        let mut scope = None;
        let can_add = !read_only && !self.run.is_running();
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            if let Engine::Ms(s) = &engine {
                ui.label(tr("Scope"));
                let shown = self.scope.clone().unwrap_or_else(|| tr("Server logins").into());
                let combo = egui::ComboBox::from_id_salt((self.id, "scope"))
                    .selected_text(shown)
                    .height(360.0)
                    .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside);
                combo.show_ui(ui, |ui| {
                    ui.add(egui::TextEdit::singleline(&mut self.scope_filter).hint_text(tr("Filter")));
                    let f = self.scope_filter.to_lowercase();
                    if s.logins != Access::Unavailable && ui.selectable_label(self.scope.is_none(), tr("Server logins")).clicked() {
                        scope = Some(None);
                        ui.close();
                    }
                    for d in s.databases.iter().filter(|d| d.name.to_lowercase().contains(&f)) {
                        if ui.selectable_label(self.scope.as_ref() == Some(&d.name), &d.name).clicked() {
                            scope = Some(Some(d.name.clone()));
                            ui.close();
                        }
                    }
                });
            }
            ui.label(self.noun());
            let current = self.held.as_ref().map(|h| h.state.name().to_string()).unwrap_or_else(|| tr("Choose…").into());
            egui::ComboBox::from_id_salt((self.id, "principal"))
                .width(220.0)
                .selected_text(current)
                .height(360.0)
                .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                .show_ui(ui, |ui| {
                    ui.add(egui::TextEdit::singleline(&mut self.filter).hint_text(tr("Filter")));
                    let f = self.filter.to_lowercase();
                    for e in self.lists.entries.iter().filter(|e| e.who.name().to_lowercase().contains(&f)) {
                        let selected = self.held.as_ref().is_some_and(|h| h.state.who() == e.who);
                        if ui.selectable_label(selected, self.entry_text(e)).clicked() {
                            pick = Some(e.who.clone());
                            ui.close();
                        }
                    }
                });
            let have = self.held.is_some();
            let fixed = self.fixed();
            if ui.add_enabled(can_add, egui::Button::new(tr("Add new…"))).on_hover_text(crate::icons::keys("Ctrl+U")).clicked() {
                self.open_add();
            }
            if ui.add_enabled(can_add && have, egui::Button::new(tr("Edit"))).on_hover_text(crate::icons::keys("Ctrl+Alt+U")).clicked() {
                self.node = Node::Account;
            }
            if ui.add_enabled(can_add && have && !fixed, egui::Button::new(tr("Clone…"))).clicked() {
                self.open_clone();
            }
            let delete = egui::Button::new(RichText::new(tr("Delete")).color(theme::danger()));
            if ui.add_enabled(can_add && have && !fixed, delete).clicked() {
                self.open_delete(&egui_ctx);
            }
            if ui.button(tr("Refresh")).clicked() {
                self.reload(&egui_ctx);
            }
            if self.start.is_running() || self.load.is_running() || self.run.is_running() || self.preparing.is_running() {
                ui.spinner();
            }
            if read_only {
                ui.colored_label(theme::warning(), tr("Read-only connection"));
            }
        });
        if let Engine::Ms(s) = &engine {
            match s.logins {
                Access::Unavailable => {
                    ui.colored_label(
                        theme::warning(),
                        tr("This server gives no access to server logins (as on Azure SQL Database). \
                         Database users and roles can be managed; logins are managed in the portal or in master."),
                    );
                }
                Access::Limited => {
                    ui.colored_label(
                        theme::warning(),
                        tr("This account lacks VIEW ANY DEFINITION: some logins are hidden, and orphaned users are not flagged."),
                    );
                }
                Access::Full => {}
            }
        }
        if let Some(scope) = scope.filter(|s| *s != self.scope) {
            if self.changed() {
                self.dialog = Some(dialogs::Dialog::DiscardScope(scope));
            } else {
                self.switch_scope(&egui_ctx, scope);
            }
        }
        if let Some(who) = pick {
            if self.changed() {
                self.dialog = Some(dialogs::Dialog::Discard(who));
            } else {
                self.select(&egui_ctx, who);
            }
        }
    }

    fn switch_scope(&mut self, egui_ctx: &egui::Context, scope: Option<String>) {
        self.scope = scope;
        self.held = None;
        self.edit = None;
        self.node = Node::Account;
        self.lists.entries.clear();
        self.reload(egui_ctx);
    }

    /// Built-in principals cannot be cloned, renamed or deleted.
    fn fixed(&self) -> bool {
        match self.held.as_ref().map(|h| &h.state) {
            Some(Edit::Role(r)) => r.public,
            Some(Edit::Principal(p)) => p.fixed,
            Some(Edit::Oracle(a)) => a.public || a.builtin,
            _ => false,
        }
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        let egui_ctx = ui.ctx().clone();
        if self.engine.is_none() && !self.start.is_running() && self.error.is_none() {
            self.reload(&egui_ctx);
        }
        self.poll(ctx, &egui_ctx);
        if let Some(i) = super::take_intent(&egui_ctx) {
            self.intent = Some(i);
        }
        let read_only = self.handle.session.profile().read_only;
        if self.engine.is_none() {
            match &self.error {
                Some(e) => {
                    ui.colored_label(theme::danger(), e);
                    if ui.button(tr("Retry")).clicked() {
                        self.reload(&egui_ctx);
                    }
                }
                None => {
                    ui.spinner();
                }
            }
            return;
        }
        match self.intent.take() {
            Some(ObjCmd::AddUser) if !read_only => self.open_add(),
            Some(ObjCmd::EditUser) => self.node = Node::Account,
            Some(ObjCmd::Privileges) => {
                if let Some(Engine::Pg(s)) = &self.engine {
                    let on = Securable::Database(s.database.clone());
                    self.expanded.insert(on.clone());
                    self.node = Node::On(on);
                } else {
                    // Server permissions, or Oracle's system privileges.
                    self.node = Node::On(Securable::Server);
                }
            }
            _ => {}
        }

        self.top(ui, read_only);
        ui.separator();
        egui::Panel::bottom(ui.scope_id().with(("users-save", self.id))).show(ui, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let changed = self.changed();
                if ui.add_enabled(changed && !read_only && !self.run.is_running(), egui::Button::new(tr("Save changes"))).clicked() {
                    self.save();
                }
                if ui.add_enabled(changed, egui::Button::new(tr("Cancel changes"))).clicked() {
                    self.revert();
                    self.error = None;
                }
                if let Some(e) = &self.error {
                    ui.colored_label(theme::danger(), e);
                }
            });
            ui.add_space(4.0);
        });
        egui::Panel::left(ui.scope_id().with(("users-tree", self.id))).resizable(true).default_size(250.0).show(ui, |ui| self.tree(ui));
        egui::CentralPanel::default().show(ui, |ui| {
            if self.edit.is_some() {
                self.pane(ui, read_only);
            } else if self.load.is_running() || self.start.is_running() {
                ui.spinner();
            } else {
                ui.label(RichText::new(tr("Choose one above, or add one.")).color(theme::muted(ui)));
            }
        });
        self.dialogs(&egui_ctx);
    }
}
