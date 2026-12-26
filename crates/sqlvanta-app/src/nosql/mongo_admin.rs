//! Users and roles, server status and running operations of MongoDB.

use crate::i18n::tr;
use std::time::{Duration, Instant};

use egui::RichText;
use sqlvanta_core::mongo::admin::{Operation, RoleRef, User, ADMIN_ROLES, DATABASE_ROLES};
use sqlvanta_core::mongo::Bson;
use sqlvanta_core::mongo::{json, Document};

use super::{buttons, confirm, error_label, mongo_task, Ask};
use crate::icons::Icon;
use crate::runtime::Task;
use crate::tabs::{AppCtx, Cmd, ServerHandle, TabView};
use crate::theme;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum AdminPage {
    Users,
    Status,
    Operations,
}

type Loading<T> = Task<Result<T, String>>;

struct UserForm {
    /// Editing an existing user; its name and database stay.
    existing: bool,
    name: String,
    database: String,
    password: String,
    roles: Vec<RoleRef>,
    role: String,
    role_database: String,
    error: String,
}

enum Op {
    DropUser(String, String),
    Kill(Box<Operation>),
}

pub struct AdminTab {
    server: ServerHandle,
    page: AdminPage,
    users: Loading<Vec<User>>,
    user_list: Option<Result<Vec<User>, String>>,
    status: Loading<Document>,
    status_doc: Option<Result<Document, String>>,
    operations: Loading<Vec<Operation>>,
    operation_list: Option<Result<Vec<Operation>, String>>,
    auto_refresh: bool,
    refreshed: Instant,
    form: Option<UserForm>,
    ask: Option<Ask<Op>>,
    change: Loading<String>,
}

impl AdminTab {
    pub fn new(server: ServerHandle, page: AdminPage) -> Self {
        Self {
            server,
            page,
            users: Task::idle(),
            user_list: None,
            status: Task::idle(),
            status_doc: None,
            operations: Task::idle(),
            operation_list: None,
            auto_refresh: false,
            refreshed: Instant::now(),
            form: None,
            ask: None,
            change: Task::idle(),
        }
    }

    fn reload(&mut self) {
        self.user_list = None;
        self.status_doc = None;
        self.operation_list = None;
    }

    fn poll(&mut self, ctx: &mut AppCtx, egui: &egui::Context) {
        if let Some(r) = self.users.take() {
            self.user_list = Some(r);
        }
        if let Some(r) = self.status.take() {
            self.status_doc = Some(r);
        }
        if let Some(r) = self.operations.take() {
            self.operation_list = Some(r);
        }
        if let Some(r) = self.change.take() {
            match r {
                Ok(m) => ctx.toasts.success(m),
                Err(e) => ctx.toasts.error(e),
            }
            self.reload();
        }
        match self.page {
            AdminPage::Users if self.user_list.is_none() && !self.users.is_running() => {
                self.users = mongo_task!(egui, self.server.session, |m| m.users());
            }
            AdminPage::Status if self.status_doc.is_none() && !self.status.is_running() => {
                self.status = mongo_task!(egui, self.server.session, |m| m.server_status());
            }
            AdminPage::Operations => {
                let due = self.auto_refresh && self.refreshed.elapsed() > Duration::from_secs(2);
                if (self.operation_list.is_none() || due) && !self.operations.is_running() {
                    self.refreshed = Instant::now();
                    self.operations = mongo_task!(egui, self.server.session, |m| m.operations());
                }
                if self.auto_refresh {
                    egui.request_repaint_after(Duration::from_secs(2));
                }
            }
            _ => {}
        }
    }

    fn users_ui(&mut self, ui: &mut egui::Ui) {
        let writable = !self.server.session.profile().read_only;
        if ui.add_enabled(writable, egui::Button::new(tr("New user…"))).clicked() {
            let database = self.server.session.profile().first_database().to_string();
            let database = if database.is_empty() { "admin".to_string() } else { database };
            self.form = Some(UserForm {
                existing: false,
                name: String::new(),
                role_database: database.clone(),
                database,
                password: String::new(),
                roles: Vec::new(),
                role: "read".into(),
                error: String::new(),
            });
        }
        let users = match &self.user_list {
            None => {
                ui.spinner();
                return;
            }
            Some(Err(e)) => return error_label(ui, e),
            Some(Ok(u)) => u,
        };
        let (mut edit, mut drop) = (None, None);
        egui::ScrollArea::both().auto_shrink([false, false]).show(ui, |ui| {
            egui::Grid::new("users").striped(true).num_columns(4).spacing([18.0, 4.0]).show(ui, |ui| {
                for h in ["", tr("User"), tr("Database"), tr("Roles")] {
                    ui.strong(h);
                }
                ui.end_row();
                for u in users {
                    // The buttons come first: many roles must not push them off.
                    ui.horizontal(|ui| {
                        if ui.add_enabled(writable, egui::Button::new(tr("Edit…")).small()).clicked() {
                            edit = Some(u.clone());
                        }
                        if ui.add_enabled(writable, egui::Button::new(tr("Drop")).small()).clicked() {
                            drop = Some((u.db.clone(), u.name.clone()));
                        }
                    });
                    ui.label(&u.name);
                    ui.label(&u.db);
                    let roles: Vec<String> = u.roles.iter().map(|r| format!("{}@{}", r.role, r.db)).collect();
                    ui.label(roles.join(", "));
                    ui.end_row();
                }
            });
        });
        if let Some(u) = edit {
            self.form = Some(UserForm {
                existing: true,
                role_database: u.db.clone(),
                name: u.name,
                database: u.db,
                password: String::new(),
                roles: u.roles,
                role: "read".into(),
                error: String::new(),
            });
        }
        if let Some((db, name)) = drop {
            let message = tr!("Drop the user “{name}” of the database “{db}”?", name = name, db = db);
            self.ask = Some(Ask::new(tr("Drop user"), message, tr("Drop user"), Op::DropUser(db, name)));
        }
    }

    fn user_window(&mut self, egui: &egui::Context) {
        let Some(mut f) = self.form.take() else { return };
        let mut answer = None;
        egui::Modal::new(egui::Id::unique(("mongo-user", self.server.id))).show(egui, |ui| {
            ui.set_min_width(380.0);
            ui.heading(if f.existing { tr!("User {name}", name = f.name) } else { tr("New user").to_string() });
            egui::Grid::new("user-form").num_columns(2).spacing([8.0, 4.0]).show(ui, |ui| {
                ui.label(tr("Name"));
                ui.add_enabled(!f.existing, egui::TextEdit::singleline(&mut f.name));
                ui.end_row();
                ui.label(tr("Database"));
                ui.add_enabled(!f.existing, egui::TextEdit::singleline(&mut f.database));
                ui.end_row();
                ui.label(tr("Password"));
                let hint = if f.existing { "unchanged" } else { "" };
                ui.add(egui::TextEdit::singleline(&mut f.password).password(true).hint_text(hint));
                ui.end_row();
            });
            ui.strong(tr("Roles"));
            let mut remove = None;
            for (i, r) in f.roles.iter().enumerate() {
                ui.horizontal(|ui| {
                    ui.label(format!("{}@{}", r.role, r.db));
                    if ui.small_button("×").on_hover_text(tr("Remove")).clicked() {
                        remove = Some(i);
                    }
                });
            }
            if let Some(i) = remove {
                f.roles.remove(i);
            }
            ui.horizontal(|ui| {
                egui::ComboBox::from_id_salt("role").selected_text(f.role.clone()).show_ui(ui, |ui| {
                    let admin: &[&str] = if f.role_database == "admin" { &ADMIN_ROLES } else { &[] };
                    for r in DATABASE_ROLES.iter().chain(admin) {
                        ui.selectable_value(&mut f.role, r.to_string(), *r);
                    }
                });
                ui.label(tr("on"));
                ui.add(egui::TextEdit::singleline(&mut f.role_database).desired_width(120.0));
                if ui.button(tr("Add role")).clicked() && !f.role_database.trim().is_empty() {
                    let role = RoleRef { role: f.role.clone(), db: f.role_database.trim().to_string() };
                    if !f.roles.contains(&role) {
                        f.roles.push(role);
                    }
                }
            });
            error_label(ui, &f.error);
            let ready = !f.name.trim().is_empty() && !f.database.trim().is_empty() && (f.existing || !f.password.is_empty());
            answer = buttons(ui, tr("Save"), ready);
        });
        match answer {
            None => self.form = Some(f),
            Some(false) => {}
            Some(true) => {
                let UserForm { existing, name, database, password, roles, .. } = f;
                self.change = mongo_task!(egui, self.server.session, |m| async {
                    if existing {
                        let password = (!password.is_empty()).then_some(password.as_str());
                        m.update_user(&database, &name, password, Some(&roles)).await?;
                    } else {
                        m.create_user(&database, &name, &password, &roles).await?;
                    }
                    Ok::<_, sqlvanta_core::Error>(tr!("Saved the user {name}", name = name))
                });
            }
        }
    }

    fn status_ui(&mut self, ui: &mut egui::Ui) {
        if ui.button(tr("Refresh")).clicked() {
            self.status_doc = None;
        }
        let status = match &self.status_doc {
            None => {
                ui.spinner();
                return;
            }
            Some(Err(e)) => return error_label(ui, e),
            Some(Ok(d)) => d,
        };
        egui::ScrollArea::both().auto_shrink([false, false]).show(ui, |ui| {
            egui::Grid::new("summary").num_columns(2).spacing([18.0, 3.0]).show(ui, |ui| {
                let at = |path: &[&str]| {
                    let mut d = status;
                    for p in &path[..path.len() - 1] {
                        d = d.get_document(p).ok()?;
                    }
                    d.get(path[path.len() - 1]).map(plain)
                };
                for (label, path) in [
                    (tr("Host"), &["host"][..]),
                    (tr("Version"), &["version"]),
                    (tr("Uptime (seconds)"), &["uptime"]),
                    (tr("Connections in use"), &["connections", "current"]),
                    (tr("Connections available"), &["connections", "available"]),
                    (tr("Memory resident (MB)"), &["mem", "resident"]),
                    (tr("Inserts"), &["opcounters", "insert"]),
                    (tr("Queries"), &["opcounters", "query"]),
                    (tr("Updates"), &["opcounters", "update"]),
                    (tr("Deletes"), &["opcounters", "delete"]),
                    (tr("Commands"), &["opcounters", "command"]),
                    (tr("Bytes received"), &["network", "bytesIn"]),
                    (tr("Bytes sent"), &["network", "bytesOut"]),
                ] {
                    if let Some(v) = at(path) {
                        ui.label(label);
                        ui.label(RichText::new(v).monospace());
                        ui.end_row();
                    }
                }
            });
            ui.add_space(8.0);
            for (k, v) in status {
                if let Some(d) = v.as_document() {
                    egui::CollapsingHeader::new(k).show(ui, |ui| {
                        ui.label(RichText::new(json::pretty_document(d)).monospace());
                    });
                }
            }
        });
    }

    fn operations_ui(&mut self, ui: &mut egui::Ui) {
        let writable = !self.server.session.profile().read_only;
        ui.horizontal(|ui| {
            if ui.button(tr("Refresh")).clicked() {
                self.operation_list = None;
            }
            ui.checkbox(&mut self.auto_refresh, tr("Every 2 seconds"));
        });
        let list = match &self.operation_list {
            None => {
                ui.spinner();
                return;
            }
            Some(Err(e)) => return error_label(ui, e),
            Some(Ok(l)) => l,
        };
        let mut kill = None;
        egui::ScrollArea::both().auto_shrink([false, false]).show(ui, |ui| {
            egui::Grid::new("operations").striped(true).num_columns(7).spacing([14.0, 4.0]).show(ui, |ui| {
                for h in ["", tr("Operation"), tr("Namespace"), tr("Seconds"), tr("Client"), tr("Description"), tr("Command")] {
                    ui.strong(h);
                }
                ui.end_row();
                for o in list {
                    if ui.add_enabled(writable, egui::Button::new(tr("Kill")).small()).clicked() {
                        kill = Some(o.clone());
                    }
                    ui.label(&o.kind);
                    ui.label(&o.namespace);
                    ui.label(o.seconds.to_string());
                    ui.label(&o.client);
                    ui.label(&o.description);
                    let short: String = o.command.chars().take(120).collect();
                    ui.label(RichText::new(short).monospace()).on_hover_text(&o.command);
                    ui.end_row();
                }
            });
            if list.is_empty() {
                ui.label(RichText::new(tr("No operations.")).color(theme::muted(ui)));
            }
        });
        if let Some(o) = kill {
            let message = tr!("Stop the {kind} operation on {namespace}?", kind = o.kind, namespace = o.namespace);
            self.ask = Some(Ask::new(tr("Kill operation"), message, tr("Kill"), Op::Kill(Box::new(o))));
        }
    }
}

impl TabView for AdminTab {
    fn title(&self) -> String {
        match self.page {
            AdminPage::Users => tr("Users").into(),
            AdminPage::Status => tr("Server status").into(),
            AdminPage::Operations => tr("Operations").into(),
        }
    }

    fn icon(&self) -> Icon {
        match self.page {
            AdminPage::Users => Icon::User,
            AdminPage::Status => Icon::Chart,
            AdminPage::Operations => Icon::Clock,
        }
    }

    fn server(&self) -> Option<uuid::Uuid> {
        Some(self.server.id)
    }

    fn key(&self) -> Option<String> {
        Some(format!("mongo-admin:{}", self.title()))
    }

    fn command(&mut self, cmd: &Cmd, _ctx: &mut AppCtx, _egui: &egui::Context) -> bool {
        if *cmd == Cmd::RefreshData {
            self.reload();
            return true;
        }
        false
    }

    fn ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        let egui = ui.ctx().clone();
        self.poll(ctx, &egui);
        match self.page {
            AdminPage::Users => self.users_ui(ui),
            AdminPage::Status => self.status_ui(ui),
            AdminPage::Operations => self.operations_ui(ui),
        }
        self.user_window(&egui);
        let id = egui::Id::unique(("mongo-admin-ask", self.server.id));
        if let Some(op) = confirm(&egui, id, &mut self.ask) {
            self.change = match op {
                Op::DropUser(db, name) => mongo_task!(&egui, self.server.session, |m| async {
                    m.drop_user(&db, &name).await.map(|()| tr!("Dropped the user {name}", name = name))
                }),
                Op::Kill(o) => mongo_task!(&egui, self.server.session, |m| async {
                    m.kill_operation(&o.id).await.map(|()| tr("Asked the server to stop the operation").to_string())
                }),
            };
        }
    }
}

/// A figure of the server status without its Extended JSON wrapper.
fn plain(v: &Bson) -> String {
    match v {
        Bson::String(s) => s.clone(),
        Bson::Int64(n) => n.to_string(),
        Bson::Double(n) => format!("{n:.0}"),
        other => json::compact(other),
    }
}
