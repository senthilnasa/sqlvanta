//! User manager: accounts on top, the object tree on the left and, on the
//! right, the account's settings or the privileges it holds on the selected
//! object. "Save changes" writes only the difference and shows the SQL first.

use std::collections::{BTreeSet, HashMap, HashSet};

use egui::{Key, RichText, Sense};
use sqlvanta_core::db::users::{self as um, Account, Grants, Object, Server, Settings};
use sqlvanta_core::db::{CancelToken, ExecOptions};
use sqlvanta_core::engine::{Connection, Dialect};
use uuid::Uuid;
use zeroize::Zeroizing;

use super::{AppCtx, Cmd, ServerHandle, TabView};
use crate::explorer::ObjCmd;
use crate::icons::{self, Icon};
use crate::runtime::{self, Task};
use crate::theme;

fn intent_id() -> egui::Id {
    egui::Id::unique("user-manager-intent")
}

/// Ask the user manager to open on "add user", "edit user" or "privileges".
pub fn request(ctx: &egui::Context, what: ObjCmd) {
    ctx.data_mut(|d| d.insert_temp(intent_id(), what));
}

/// A node of the object tree.
#[derive(Clone, PartialEq, Eq, Hash)]
enum Node {
    /// Name, password and limits.
    Account,
    Global,
    Database(String),
    Table(String, String),
    Column(String, String, String),
    Routine(String, String, bool),
}

#[derive(Default, Clone)]
struct DbObjects {
    tables: Vec<String>,
    views: Vec<String>,
    routines: Vec<(String, bool)>,
}

/// The selected account as the server has it.
struct Held {
    account: Account,
    grants: Grants,
    settings: Settings,
}

#[derive(Default)]
struct Form {
    user: String,
    host: String,
    pw: Zeroizing<String>,
    pw2: Zeroizing<String>,
    settings: Settings,
}

enum Dialog {
    Add(Form),
    Clone(Form),
    /// Leave unsaved changes to select another account.
    Discard(Account),
}

/// Statements waiting for approval. `run` may contain passwords.
struct Pending {
    title: String,
    preview: Vec<String>,
    run: Vec<Zeroizing<String>>,
    success: String,
    danger: bool,
    /// Account to select afterwards.
    then: Option<Account>,
}

struct Start {
    server: Server,
    accounts: Vec<Account>,
    databases: Vec<String>,
}

pub struct UsersTab {
    handle: ServerHandle,
    id: Uuid,
    start: Task<Result<Start, String>>,
    server: Option<Server>,
    accounts: Vec<Account>,
    databases: Vec<String>,
    error: Option<String>,
    filter: String,
    held: Option<Held>,
    load: Task<Result<Held, String>>,
    /// Edited copy of the held privileges and account fields.
    edit: Grants,
    form: Form,
    node: Node,
    expanded: HashSet<String>,
    only_privileged: bool,
    objects: HashMap<String, DbObjects>,
    object_tasks: HashMap<String, Task<Result<DbObjects, String>>>,
    columns: HashMap<(String, String), Vec<String>>,
    column_tasks: HashMap<(String, String), Task<Vec<String>>>,
    dialog: Option<Dialog>,
    dialog_error: Option<String>,
    pending: Option<Pending>,
    run: Task<Result<(), String>>,
    running: Option<(String, Option<Account>)>,
    intent: Option<ObjCmd>,
}

async fn run_all(conn: &mut Connection, statements: &[Zeroizing<String>]) -> Result<(), String> {
    for (i, s) in statements.iter().enumerate() {
        let out = conn.execute_script(s.as_str(), &ExecOptions::default(), &CancelToken::new(), |_, _| {}).await;
        if let Some(e) = out.iter().find_map(|o| o.error.clone()) {
            return Err(format!("Statement {} of {}: {e}", i + 1, statements.len()));
        }
    }
    Ok(())
}

impl UsersTab {
    pub fn new(server: ServerHandle) -> Self {
        Self {
            handle: server,
            id: Uuid::new_v4(),
            start: Task::idle(),
            server: None,
            accounts: Vec::new(),
            databases: Vec::new(),
            error: None,
            filter: String::new(),
            held: None,
            load: Task::idle(),
            edit: Grants::new(),
            form: Form::default(),
            node: Node::Account,
            expanded: HashSet::new(),
            only_privileged: false,
            objects: HashMap::new(),
            object_tasks: HashMap::new(),
            columns: HashMap::new(),
            column_tasks: HashMap::new(),
            dialog: None,
            dialog_error: None,
            pending: None,
            run: Task::idle(),
            running: None,
            intent: None,
        }
    }

    fn reload(&mut self, egui_ctx: &egui::Context) {
        let session = self.handle.session.clone();
        self.objects.clear();
        self.columns.clear();
        self.error = None;
        self.start = runtime::spawn(egui_ctx, async move {
            let mut c = session.conn().await.map_err(|e| e.to_string())?;
            let server = um::server(&mut c, session.info()).await.map_err(|e| e.to_string())?;
            let accounts = um::list_accounts(&mut c).await.map_err(|e| match e.to_string() {
                m if m.contains("mysql.user") => "You need the SELECT privilege on mysql.user to manage users".into(),
                m => m,
            })?;
            let databases = c.list_databases().await.map_err(|e| e.to_string())?.into_iter().map(|d| d.name).collect();
            Ok(Start { server, accounts, databases })
        });
    }

    fn select(&mut self, egui_ctx: &egui::Context, account: Account) {
        let Some(server) = self.server.clone() else { return };
        let session = self.handle.session.clone();
        self.held = None;
        self.edit.clear();
        self.error = None;
        self.load = runtime::spawn(egui_ctx, async move {
            let mut c = session.conn().await.map_err(|e| e.to_string())?;
            let grants = um::grants(&mut c, &server, &account).await.map_err(|e| e.to_string())?;
            let settings = um::settings(&mut c, &server, &account).await.map_err(|e| e.to_string())?;
            Ok(Held { account, grants, settings })
        });
    }

    /// Show the held values again.
    fn revert(&mut self) {
        if let Some(h) = &self.held {
            self.edit = h.grants.clone();
            self.form =
                Form { user: h.account.user.clone(), host: h.account.host.clone(), settings: h.settings.clone(), ..Default::default() };
        }
    }

    fn changed(&self) -> bool {
        let Some(h) = &self.held else { return false };
        let filled = |g: &Grants| g.iter().filter(|(_, v)| !v.is_empty()).map(|(k, v)| (k.clone(), v.clone())).collect::<Grants>();
        filled(&self.edit) != filled(&h.grants)
            || self.form.user != h.account.user
            || self.form.host != h.account.host
            || self.form.settings != h.settings
            || !self.form.pw.is_empty()
    }

    /// The statements of "Save changes".
    fn save_plan(&self) -> Result<Pending, String> {
        let (Some(s), Some(h)) = (&self.server, &self.held) else { return Err("Select a user first".into()) };
        let f = &self.form;
        if *f.pw != *f.pw2 {
            return Err("The passwords do not match".into());
        }
        let err = |e: sqlvanta_core::Error| e.to_string();
        let to = Account { user: f.user.trim().to_string(), host: f.host.trim().to_string() };
        let mut run = Vec::new();
        let mut preview = Vec::new();
        // Privileges and settings first, under the old name; rename last.
        for sql in um::changes(s, &h.account, &h.grants, &self.edit).map_err(err)? {
            preview.push(sql.clone());
            run.push(Zeroizing::new(sql));
        }
        let password = (!f.pw.is_empty()).then(|| f.pw.as_str());
        let masked = password.map(|_| "********");
        for sql in um::alter_sql(s, &h.account, password, &h.settings, &f.settings).map_err(err)? {
            run.push(Zeroizing::new(sql));
        }
        preview.extend(um::alter_sql(s, &h.account, masked, &h.settings, &f.settings).map_err(err)?);
        if to != h.account {
            let sql = um::rename_sql(s, &h.account, &to).map_err(err)?;
            preview.push(sql.clone());
            run.push(Zeroizing::new(sql));
        }
        if run.is_empty() {
            return Err("Nothing has changed".into());
        }
        Ok(Pending {
            title: format!("Save changes for {}", s.label(&h.account)),
            preview,
            run,
            success: "Changes saved".into(),
            danger: false,
            then: Some(to),
        })
    }

    /// Statements of the Add and Clone dialogs.
    fn new_user_plan(&self, f: &Form, clone: bool) -> Result<Pending, String> {
        let Some(s) = &self.server else { return Err("Not loaded yet".into()) };
        if *f.pw != *f.pw2 {
            return Err("The passwords do not match".into());
        }
        let a = Account { user: f.user.trim().to_string(), host: if s.has_hosts() { f.host.trim().to_string() } else { String::new() } };
        if self.accounts.contains(&a) {
            return Err(format!("{} exists already", s.label(&a)));
        }
        let held = match (&self.held, clone) {
            (Some(h), true) => h.grants.clone(),
            (None, true) => return Err("Select the user to clone first".into()),
            _ => Grants::new(),
        };
        let build = |pw: &str| um::clone_sql(s, &a, pw, &f.settings, &held).map_err(|e| e.to_string());
        let run = build(&f.pw)?.into_iter().map(Zeroizing::new).collect();
        Ok(Pending {
            title: format!("{} {}", if clone { "Clone to" } else { "Create user" }, s.label(&a)),
            preview: build("********")?,
            run,
            success: format!("Created {}", s.label(&a)),
            danger: false,
            then: Some(a),
        })
    }

    fn delete_plan(&self) -> Result<Pending, String> {
        let (Some(s), Some(h)) = (&self.server, &self.held) else { return Err("Select a user first".into()) };
        let preview = um::drop_sql(s, &h.account, &h.grants).map_err(|e| e.to_string())?;
        Ok(Pending {
            title: format!("Delete user {}? This cannot be undone.", s.label(&h.account)),
            run: preview.iter().cloned().map(Zeroizing::new).collect(),
            preview,
            success: format!("Deleted {}", s.label(&h.account)),
            danger: true,
            then: None,
        })
    }

    fn execute(&mut self, egui_ctx: &egui::Context, p: Pending) {
        let session = self.handle.session.clone();
        let run = p.run;
        self.running = Some((p.success, p.then));
        self.run = runtime::spawn(egui_ctx, async move {
            let mut c = session.conn().await.map_err(|e| e.to_string())?;
            run_all(&mut c, &run).await
        });
    }

    fn poll(&mut self, ctx: &mut AppCtx, egui_ctx: &egui::Context) {
        if let Some(r) = self.start.take() {
            match r {
                Ok(s) => {
                    self.accounts = s.accounts;
                    self.databases = s.databases;
                    self.server = Some(s.server);
                    // Keep the selection, else the account we are connected as.
                    let current = self.handle.session.info().current_user.clone();
                    let pick = self
                        .held
                        .as_ref()
                        .map(|h| h.account.clone())
                        .or_else(|| self.running.as_ref().and_then(|r| r.1.clone()))
                        .filter(|a| self.accounts.contains(a))
                        .or_else(|| self.accounts.iter().find(|a| format!("{}@{}", a.user, a.host) == current).cloned())
                        .or_else(|| self.accounts.first().cloned());
                    self.running = None;
                    match pick {
                        Some(a) => self.select(egui_ctx, a),
                        None => self.held = None,
                    }
                }
                Err(e) => self.error = Some(e),
            }
        }
        if let Some(r) = self.load.take() {
            match r {
                Ok(h) => {
                    self.held = Some(h);
                    self.revert();
                }
                Err(e) => self.error = Some(e),
            }
        }
        if let Some(r) = self.run.take() {
            match r {
                Ok(()) => {
                    if let Some((message, then)) = self.running.clone() {
                        ctx.toasts.success(message);
                        // Selected again once the lists are back.
                        self.held = None;
                        self.running = Some((String::new(), then));
                    }
                    self.reload(egui_ctx);
                }
                Err(e) => {
                    ctx.toasts.error(e.clone());
                    // Some statements may have run: show what the server has.
                    self.running = None;
                    if let Some(a) = self.held.as_ref().map(|h| h.account.clone()) {
                        self.select(egui_ctx, a);
                    }
                    self.error = Some(e);
                }
            }
        }
        for (db, t) in self.object_tasks.iter_mut() {
            if let Some(r) = t.take() {
                match r {
                    Ok(o) => {
                        self.objects.insert(db.clone(), o);
                    }
                    Err(e) => {
                        self.objects.insert(db.clone(), DbObjects::default());
                        ctx.toasts.error(e);
                    }
                }
            }
        }
        for (key, t) in self.column_tasks.iter_mut() {
            if let Some(c) = t.take() {
                self.columns.insert(key.clone(), c);
            }
        }
        self.object_tasks.retain(|k, _| !self.objects.contains_key(k));
        self.column_tasks.retain(|k, _| !self.columns.contains_key(k));
    }

    fn need_objects(&mut self, egui_ctx: &egui::Context, db: &str) {
        if self.objects.contains_key(db) || self.object_tasks.contains_key(db) {
            return;
        }
        let (session, d) = (self.handle.session.clone(), db.to_string());
        let task = runtime::spawn(egui_ctx, async move {
            let mut c = session.conn().await.map_err(|e| e.to_string())?;
            let o = c.list_objects(&d).await.map_err(|e| e.to_string())?;
            let routines = um::routines(&mut c, &d).await.map_err(|e| e.to_string())?;
            Ok(DbObjects { tables: o.tables.into_iter().map(|t| t.name).collect(), views: o.views, routines })
        });
        self.object_tasks.insert(db.to_string(), task);
    }

    fn need_columns(&mut self, egui_ctx: &egui::Context, db: &str, table: &str) {
        let key = (db.to_string(), table.to_string());
        if self.columns.contains_key(&key) || self.column_tasks.contains_key(&key) {
            return;
        }
        let session = self.handle.session.clone();
        let (d, t) = key.clone();
        let task = runtime::spawn(egui_ctx, async move {
            let Ok(mut c) = session.conn().await else { return Vec::new() };
            c.columns(&d, &t).await.map(|v| v.into_iter().map(|c| c.name).collect()).unwrap_or_default()
        });
        self.column_tasks.insert(key, task);
    }

    /// The object a tree node grants on.
    fn object(&self, node: &Node) -> Option<Object> {
        let s = self.server.as_ref()?;
        Some(match node {
            Node::Account => return None,
            Node::Global => Object::Global,
            Node::Database(d) => Object::Database(um::database_key(s, &self.edit, d)),
            Node::Table(d, t) => Object::Table(d.clone(), t.clone()),
            Node::Column(d, t, c) => Object::Column(d.clone(), t.clone(), c.clone()),
            Node::Routine(d, n, p) => Object::Routine { database: d.clone(), name: n.clone(), procedure: *p },
        })
    }

    /// Privileges held or ticked on `node` itself.
    fn has(&self, node: &Node) -> bool {
        self.object(node).is_some_and(|o| {
            let in_map = |g: &Grants| g.get(&o).is_some_and(|v| !v.is_empty());
            in_map(&self.edit) || self.held.as_ref().is_some_and(|h| in_map(&h.grants))
        })
    }

    /// Objects with privileges inside a database, or inside one of its tables.
    fn has_below(&self, db: &str, table: Option<&str>) -> bool {
        let held = self.held.as_ref().map(|h| &h.grants);
        self.edit.iter().chain(held.into_iter().flatten()).filter(|(_, v)| !v.is_empty()).any(|(o, _)| match o {
            Object::Global => false,
            Object::Database(p) => table.is_none() && um::unescape_pattern(p) == db,
            Object::Table(d, t) | Object::Column(d, t, _) => d == db && table.is_none_or(|x| x == t),
            Object::Routine { database, .. } => table.is_none() && database == db,
        })
    }

    /// Rows of the tree: depth, node, label, icon, expansion key.
    fn rows(&mut self, egui_ctx: &egui::Context) -> Vec<(usize, Node, String, Icon, Option<String>)> {
        let Some(s) = self.server.clone() else { return Vec::new() };
        let account = if s.has_hosts() { "Account and limits" } else { "Account" };
        let global = match s.dialect {
            Dialect::Postgres => "Role attributes",
            Dialect::SqlServer => "Server permissions",
            _ => "Global privileges",
        };
        let mut out =
            vec![(0, Node::Account, account.to_string(), Icon::User, None), (0, Node::Global, global.to_string(), Icon::Server, None)];
        let only = self.only_privileged;
        let mut databases = self.databases.clone();
        // Grants on patterns (`test\_%`) that name no database.
        if let Some(h) = &self.held {
            for o in h.grants.keys() {
                if let Object::Database(p) = o {
                    let name = um::unescape_pattern(p);
                    if !databases.contains(&name) {
                        databases.push(name);
                    }
                }
            }
        }
        for db in databases {
            if only && !self.has_below(&db, None) {
                continue;
            }
            let key = format!("d\u{1}{db}");
            out.push((0, Node::Database(db.clone()), db.clone(), Icon::Database, Some(key.clone())));
            if !self.expanded.contains(&key) {
                continue;
            }
            self.need_objects(egui_ctx, &db);
            let Some(o) = self.objects.get(&db).cloned() else {
                out.push((1, Node::Database(db.clone()), "Loading…".into(), Icon::Refresh, None));
                continue;
            };
            let tables = o.tables.iter().map(|t| (t, Icon::Table)).chain(o.views.iter().map(|t| (t, Icon::View)));
            for (t, icon) in tables {
                if only && !self.has_below(&db, Some(t)) {
                    continue;
                }
                let tkey = format!("t\u{1}{db}\u{1}{t}");
                out.push((1, Node::Table(db.clone(), t.clone()), t.clone(), icon, Some(tkey.clone())));
                if !self.expanded.contains(&tkey) {
                    continue;
                }
                self.need_columns(egui_ctx, &db, t);
                for c in self.columns.get(&(db.clone(), t.clone())).cloned().unwrap_or_default() {
                    let node = Node::Column(db.clone(), t.clone(), c.clone());
                    if !only || self.has(&node) {
                        out.push((2, node, c, Icon::Column, None));
                    }
                }
            }
            for (name, procedure) in &o.routines {
                let node = Node::Routine(db.clone(), name.clone(), *procedure);
                if !only || self.has(&node) {
                    let icon = if *procedure { Icon::Procedure } else { Icon::Function };
                    out.push((1, node, name.clone(), icon, None));
                }
            }
        }
        out
    }

    fn tree(&mut self, ui: &mut egui::Ui) {
        let rows = self.rows(ui.ctx());
        ui.checkbox(&mut self.only_privileged, "Show only objects with privileges");
        ui.separator();
        let h = ui.text_style_height(&egui::TextStyle::Body) + 6.0;
        egui::ScrollArea::both().auto_shrink([false, false]).show_rows(ui, h, rows.len(), |ui, range| {
            for (depth, node, label, icon, key) in &rows[range] {
                ui.horizontal(|ui| {
                    ui.set_height(h);
                    ui.spacing_mut().item_spacing.x = 3.0;
                    ui.add_space(*depth as f32 * 16.0);
                    match key {
                        Some(k) => {
                            let open = self.expanded.contains(k);
                            let arrow = if open { "⏷" } else { "⏵" };
                            if ui.add_sized([14.0, h], egui::Button::new(arrow).frame(false)).clicked() && !self.expanded.remove(k) {
                                self.expanded.insert(k.clone());
                            }
                        }
                        None => ui.add_space(17.0),
                    }
                    let (r, _) = ui.allocate_exact_size(egui::vec2(16.0, 16.0), Sense::hover());
                    icons::paint(ui.painter(), r, *icon, ui.visuals().dark_mode, None);
                    let mut text = RichText::new(label);
                    // Objects with privileges stand out.
                    if self.has(node) {
                        text = text.strong().color(theme::ACCENT);
                    }
                    let r = ui.selectable_label(self.node == *node, text);
                    if r.clicked() {
                        self.node = node.clone();
                    }
                    if r.double_clicked() {
                        if let Some(k) = key {
                            if !self.expanded.remove(k) {
                                self.expanded.insert(k.clone());
                            }
                        }
                    }
                });
            }
        });
    }

    fn privileges_ui(&mut self, ui: &mut egui::Ui) {
        let Some(s) = self.server.clone() else { return };
        let Some(o) = self.object(&self.node) else { return };
        let what = match &self.node {
            Node::Account => return,
            Node::Global => "all databases".to_string(),
            Node::Database(d) => format!("database {d}"),
            Node::Table(d, t) => format!("table {d}.{t}"),
            Node::Column(d, t, c) => format!("column {d}.{t}.{c}"),
            Node::Routine(d, n, p) => format!("{} {d}.{n}", if *p { "procedure" } else { "function" }),
        };
        let mut list = um::privileges(&s, &o);
        // Privileges held that the list does not know are shown too.
        if let Some(h) = &self.held {
            for p in h.grants.get(&o).into_iter().flatten() {
                if !list.contains(p) {
                    list.push(p.clone());
                }
            }
        }
        ui.label(RichText::new(format!("Privileges on {what}")).strong());
        let mut set: BTreeSet<String> = self.edit.get(&o).cloned().unwrap_or_default();
        let before = set.clone();
        ui.horizontal(|ui| {
            if ui.button("Check all").clicked() {
                set.extend(list.iter().filter(|p| *p != um::GRANT_OPTION).cloned());
            }
            if ui.button("Uncheck all").clicked() {
                set.clear();
            }
        });
        ui.separator();
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            let columns = ((ui.available_width() / 250.0) as usize).clamp(1, 4);
            egui::Grid::new((self.id, "privs")).num_columns(columns).spacing([24.0, 4.0]).show(ui, |ui| {
                for (i, p) in list.iter().enumerate() {
                    let mut on = set.contains(p);
                    if ui.checkbox(&mut on, p.as_str()).changed() {
                        if on {
                            set.insert(p.clone());
                        } else {
                            set.remove(p);
                        }
                    }
                    if i % columns == columns - 1 {
                        ui.end_row();
                    }
                }
            });
            if s.dialect == Dialect::MySql && o != Object::Global {
                ui.add_space(8.0);
                ui.label(
                    RichText::new("Privileges also given on a higher level stay in effect when unchecked here.").color(theme::muted(ui)),
                );
            }
        });
        if set != before {
            self.edit.insert(o, set);
        }
    }

    fn account_ui(&mut self, ui: &mut egui::Ui) {
        let Some(s) = self.server.clone() else { return };
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            account_fields(ui, &s, &mut self.form, self.id, false);
        });
    }

    fn top(&mut self, ui: &mut egui::Ui, read_only: bool) {
        let Some(s) = self.server.clone() else { return };
        let egui_ctx = ui.ctx().clone();
        let mut pick = None;
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.label("User");
            let current = self.held.as_ref().map(|h| s.label(&h.account)).unwrap_or_else(|| "Choose…".into());
            egui::ComboBox::from_id_salt((self.id, "account"))
                .width(240.0)
                .selected_text(current)
                .height(360.0)
                .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                .show_ui(ui, |ui| {
                    ui.add(egui::TextEdit::singleline(&mut self.filter).hint_text("Filter"));
                    let f = self.filter.to_lowercase();
                    for a in self.accounts.iter().filter(|a| s.label(a).to_lowercase().contains(&f)) {
                        if ui.selectable_label(self.held.as_ref().is_some_and(|h| h.account == *a), s.label(a)).clicked() {
                            pick = Some(a.clone());
                            ui.close();
                        }
                    }
                });
            let have = self.held.is_some();
            if ui.add_enabled(!read_only, egui::Button::new("Add new user…")).on_hover_text("Ctrl+U").clicked() {
                self.open_add();
            }
            if ui.add_enabled(!read_only && have, egui::Button::new("Edit user")).on_hover_text("Ctrl+Alt+U").clicked() {
                self.node = Node::Account;
            }
            if ui.add_enabled(!read_only && have, egui::Button::new("Clone user…")).clicked() {
                let settings = self.held.as_ref().map(|h| h.settings.clone()).unwrap_or_default();
                let host = self.held.as_ref().map(|h| h.account.host.clone()).unwrap_or_default();
                self.dialog = Some(Dialog::Clone(Form { settings, host, ..Default::default() }));
                self.dialog_error = None;
            }
            if ui.add_enabled(!read_only && have, egui::Button::new(RichText::new("Delete user").color(theme::DANGER))).clicked() {
                match self.delete_plan() {
                    Ok(p) => self.pending = Some(p),
                    Err(e) => self.error = Some(e),
                }
            }
            if ui.button("Refresh").clicked() {
                self.reload(&egui_ctx);
            }
            if self.start.is_running() || self.load.is_running() || self.run.is_running() {
                ui.spinner();
            }
            if read_only {
                ui.colored_label(theme::WARNING, "Read-only connection");
            }
        });
        if let Some(a) = pick {
            if self.changed() {
                self.dialog = Some(Dialog::Discard(a));
            } else {
                self.select(&egui_ctx, a);
            }
        }
    }

    fn open_add(&mut self) {
        let host = if self.server.as_ref().is_some_and(Server::has_hosts) { "%" } else { "" };
        self.dialog = Some(Dialog::Add(Form { host: host.into(), ..Default::default() }));
        self.dialog_error = None;
    }

    fn save(&mut self) {
        match self.save_plan() {
            Ok(p) => {
                self.error = None;
                self.pending = Some(p);
            }
            Err(e) => self.error = Some(e),
        }
    }

    fn dialogs(&mut self, egui_ctx: &egui::Context) {
        if let Some(mut d) = self.dialog.take() {
            let Some(s) = self.server.clone() else { return };
            let (mut keep, mut submit) = (true, false);
            let error = self.dialog_error.clone();
            egui::Modal::new(egui::Id::unique(self.id).with("dialog")).show(egui_ctx, |ui| {
                ui.set_width(420.0);
                match &mut d {
                    Dialog::Add(f) => {
                        ui.heading("Add new user");
                        egui::ScrollArea::vertical().max_height(ui.ctx().content_rect().height() - 180.0).show(ui, |ui| {
                            account_fields(ui, &s, f, self.id, true);
                        });
                    }
                    Dialog::Clone(f) => {
                        ui.heading("Clone user");
                        ui.label("The new user gets the same privileges. Give it its own password.");
                        egui::ScrollArea::vertical().max_height(ui.ctx().content_rect().height() - 180.0).show(ui, |ui| {
                            account_fields(ui, &s, f, self.id, true);
                        });
                    }
                    Dialog::Discard(a) => {
                        ui.heading("Unsaved changes");
                        ui.label(format!("Discard the changes and open {}?", s.label(a)));
                    }
                }
                if let Some(e) = &error {
                    ui.colored_label(theme::DANGER, e);
                }
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    let ok = match &d {
                        Dialog::Add(_) => "Create…",
                        Dialog::Clone(_) => "Clone…",
                        Dialog::Discard(_) => "Discard",
                    };
                    if ui.button(ok).clicked() {
                        submit = true;
                    }
                    if ui.button("Cancel").clicked() || ui.input(|i| i.key_pressed(Key::Escape)) {
                        keep = false;
                    }
                });
            });
            if submit {
                let plan = match &d {
                    Dialog::Add(f) => Some(self.new_user_plan(f, false)),
                    Dialog::Clone(f) => Some(self.new_user_plan(f, true)),
                    Dialog::Discard(a) => {
                        self.select(egui_ctx, a.clone());
                        keep = false;
                        None
                    }
                };
                match plan {
                    Some(Ok(p)) => {
                        self.pending = Some(p);
                        keep = false;
                    }
                    Some(Err(e)) => self.dialog_error = Some(e),
                    None => {}
                }
            }
            if keep {
                self.dialog = Some(d);
            }
        }

        if let Some(p) = self.pending.take() {
            let (mut keep, mut apply) = (true, false);
            egui::Modal::new(egui::Id::unique(self.id).with("pending")).show(egui_ctx, |ui| {
                ui.set_width(600.0);
                ui.heading(&p.title);
                ui.label("The following SQL will be executed:");
                let text = p.preview.iter().map(|s| format!("{s};")).collect::<Vec<_>>().join("\n");
                egui::ScrollArea::vertical().max_height(300.0).show(ui, |ui| {
                    ui.add(egui::TextEdit::multiline(&mut text.as_str()).font(egui::TextStyle::Monospace).desired_width(f32::INFINITY));
                });
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    let ok = if p.danger { RichText::new("Delete user").color(theme::DANGER) } else { RichText::new("Apply") };
                    if ui.button(ok).clicked() {
                        apply = true;
                        keep = false;
                    }
                    if ui.button("Cancel").clicked() || ui.input(|i| i.key_pressed(Key::Escape)) {
                        keep = false;
                    }
                });
            });
            if apply {
                self.execute(egui_ctx, p);
            } else if keep {
                self.pending = Some(p);
            }
        }
    }
}

/// Name, host, password, plugin, limits and lock fields of an account.
fn account_fields(ui: &mut egui::Ui, s: &Server, f: &mut Form, id: Uuid, new: bool) {
    egui::Grid::new((id, "account", new)).num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
        ui.label("User name");
        ui.text_edit_singleline(&mut f.user);
        ui.end_row();
        if s.has_hosts() {
            ui.label("Host").on_hover_text("% means any host");
            ui.text_edit_singleline(&mut f.host);
            ui.end_row();
        }
        ui.label(if new { "Password" } else { "New password" });
        let hint = if new { "" } else { "leave empty to keep it" };
        ui.add(egui::TextEdit::singleline(&mut *f.pw).password(true).hint_text(hint));
        ui.end_row();
        ui.label("Retype password");
        ui.add(egui::TextEdit::singleline(&mut *f.pw2).password(true));
        ui.end_row();
        if s.has_plugins() {
            ui.label("Authentication plugin");
            let shown = if f.settings.plugin.is_empty() { "(server default)" } else { &f.settings.plugin };
            egui::ComboBox::from_id_salt((id, "plugin", new)).selected_text(shown).width(220.0).show_ui(ui, |ui| {
                if new {
                    ui.selectable_value(&mut f.settings.plugin, String::new(), "(server default)");
                }
                for p in &s.plugins {
                    ui.selectable_value(&mut f.settings.plugin, p.clone(), p);
                }
            });
            ui.end_row();
        }
        let limit = |ui: &mut egui::Ui, label: &str, v: &mut u64| {
            ui.label(label);
            ui.add(egui::DragValue::new(v).range(0..=4_000_000_000u64));
            ui.end_row();
        };
        if s.has_limits() {
            limit(ui, "Max queries per hour", &mut f.settings.queries_per_hour);
            limit(ui, "Max updates per hour", &mut f.settings.updates_per_hour);
            limit(ui, "Max connections per hour", &mut f.settings.connections_per_hour);
            limit(ui, "Max user connections", &mut f.settings.user_connections);
        }
        if s.has_connection_limit() {
            limit(ui, "Connection limit", &mut f.settings.user_connections);
        }
        if s.has_lock() {
            ui.label(if s.dialect == Dialect::SqlServer { "Login disabled" } else { "Account locked" });
            ui.checkbox(&mut f.settings.locked, "");
            ui.end_row();
        }
        if s.has_expire() {
            ui.label("Expire password");
            ui.checkbox(&mut f.settings.expired, "must be changed at next login");
            ui.end_row();
        }
    });
    if s.has_limits() {
        ui.label(RichText::new("0 means no limit.").color(theme::muted(ui)));
    }
}

impl TabView for UsersTab {
    fn title(&self) -> String {
        format!("Users · {}", self.handle.name)
    }
    fn icon(&self) -> Icon {
        Icon::User
    }
    fn server(&self) -> Option<Uuid> {
        Some(self.handle.id)
    }
    fn key(&self) -> Option<String> {
        Some(format!("users:{}", self.handle.id))
    }
    fn dirty(&self) -> bool {
        self.changed()
    }
    fn command(&mut self, cmd: &Cmd, _ctx: &mut AppCtx, egui: &egui::Context) -> bool {
        match cmd {
            Cmd::Save => self.save(),
            Cmd::RefreshData => self.reload(egui),
            _ => return false,
        }
        true
    }

    fn ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        let egui_ctx = ui.ctx().clone();
        if !self.handle.session.capabilities().users {
            ui.add_space(20.0);
            ui.label("SQLite has no user accounts.");
            return;
        }
        if self.server.is_none() && !self.start.is_running() && self.error.is_none() {
            self.reload(&egui_ctx);
        }
        self.poll(ctx, &egui_ctx);
        let intent = egui_ctx.data_mut(|d| {
            let i = d.get_temp::<ObjCmd>(intent_id());
            d.remove::<ObjCmd>(intent_id());
            i
        });
        if let Some(i) = intent {
            self.intent = Some(i);
        }
        let read_only = self.handle.session.profile().read_only;
        if self.server.is_none() {
            match &self.error {
                Some(e) => {
                    ui.colored_label(theme::DANGER, e);
                    if ui.button("Retry").clicked() {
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
            Some(ObjCmd::Privileges) => self.node = Node::Global,
            _ => {}
        }

        self.top(ui, read_only);
        ui.separator();
        egui::Panel::bottom(ui.scope_id().with(("users-save", self.id))).show(ui, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let changed = self.changed();
                if ui.add_enabled(changed && !read_only && !self.run.is_running(), egui::Button::new("Save changes")).clicked() {
                    self.save();
                }
                if ui.add_enabled(changed, egui::Button::new("Cancel changes")).clicked() {
                    self.revert();
                    self.error = None;
                }
                if let Some(e) = &self.error {
                    ui.colored_label(theme::DANGER, e);
                }
            });
            ui.add_space(4.0);
        });
        egui::Panel::left(ui.scope_id().with(("users-tree", self.id))).resizable(true).default_size(290.0).show(ui, |ui| self.tree(ui));
        egui::CentralPanel::default().show(ui, |ui| {
            if self.held.is_none() {
                if self.load.is_running() {
                    ui.spinner();
                } else {
                    ui.label(RichText::new("Choose a user above, or add one.").color(theme::muted(ui)));
                }
            } else if self.node == Node::Account {
                ui.add_enabled_ui(!read_only, |ui| self.account_ui(ui));
            } else {
                ui.add_enabled_ui(!read_only, |ui| self.privileges_ui(ui));
            }
        });
        self.dialogs(&egui_ctx);
    }
}
