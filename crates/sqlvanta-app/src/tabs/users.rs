//! User and privilege manager (MySQL / MariaDB).

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use egui::RichText;
use sqlvanta_core::db::users::{self, Account, GrantScope, PRIVILEGES};
use sqlvanta_core::db::{CancelToken, ExecOptions};
use uuid::Uuid;
use zeroize::Zeroizing;

use super::{Action, AppCtx, ServerHandle, TabView};
use crate::runtime::{self, Task};
use crate::theme;

type Loaded = Result<Vec<Account>, String>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScopeKind {
    Global,
    Database,
    Table,
}

enum Dialog {
    Create { user: String, host: String, pw: Zeroizing<String>, pw2: Zeroizing<String> },
    Password { pw: Zeroizing<String>, pw2: Zeroizing<String> },
    Rename { user: String, host: String },
}

/// Statements waiting for the user's approval. `run` may contain secrets.
struct Pending {
    title: String,
    preview: String,
    run: Vec<Zeroizing<String>>,
    success: String,
}

pub struct UsersTab {
    server: ServerHandle,
    uid: Uuid,
    accounts: Option<Vec<Account>>,
    load: Task<Loaded>,
    error: Option<String>,
    filter: String,
    selected: Option<Account>,
    grants: Option<Result<Vec<String>, String>>,
    grants_task: Task<Result<Vec<String>, String>>,
    dialog: Option<Dialog>,
    dialog_error: Option<String>,
    pending: Option<Pending>,
    run_task: Task<Result<String, String>>,
    // Privilege editor.
    scope: ScopeKind,
    scope_db: String,
    scope_table: String,
    privs: BTreeSet<&'static str>,
    databases: Vec<String>,
    tables: Vec<String>,
    db_task: Task<Result<Vec<String>, String>>,
    tables_task: Task<Result<(String, Vec<String>), String>>,
    reload_at: Option<Instant>,
}

impl UsersTab {
    pub fn new(server: ServerHandle) -> Self {
        Self {
            server,
            uid: Uuid::new_v4(),
            accounts: None,
            load: Task::idle(),
            error: None,
            filter: String::new(),
            selected: None,
            grants: None,
            grants_task: Task::idle(),
            dialog: None,
            dialog_error: None,
            pending: None,
            run_task: Task::idle(),
            scope: ScopeKind::Global,
            scope_db: String::new(),
            scope_table: String::new(),
            privs: BTreeSet::new(),
            databases: Vec::new(),
            tables: Vec::new(),
            db_task: Task::idle(),
            tables_task: Task::idle(),
            reload_at: None,
        }
    }

    fn reload(&mut self, ctx: &egui::Context) {
        let session = self.server.session.clone();
        self.load = runtime::spawn(ctx, async move {
            let mut c = session.conn().await.map_err(|e| e.to_string())?;
            let m = c.as_mysql().map_err(|e| e.to_string())?;
            users::list_accounts(m).await.map_err(|e| e.to_string())
        });
    }

    fn load_grants(&mut self, ctx: &egui::Context) {
        let Some(a) = self.selected.clone() else { return };
        self.grants = None;
        let session = self.server.session.clone();
        self.grants_task = runtime::spawn(ctx, async move {
            let mut c = session.conn().await.map_err(|e| e.to_string())?;
            let m = c.as_mysql().map_err(|e| e.to_string())?;
            users::show_grants(m, &a).await.map_err(|e| e.to_string())
        });
    }

    fn load_databases(&mut self, ctx: &egui::Context) {
        let session = self.server.session.clone();
        self.db_task = runtime::spawn(ctx, async move {
            let mut c = session.conn().await.map_err(|e| e.to_string())?;
            let dbs = c.list_databases().await.map_err(|e| e.to_string())?;
            Ok(dbs.into_iter().map(|d| d.name).collect())
        });
    }

    fn load_tables(&mut self, ctx: &egui::Context, db: String) {
        let session = self.server.session.clone();
        self.tables_task = runtime::spawn(ctx, async move {
            let mut c = session.conn().await.map_err(|e| e.to_string())?;
            let o = c.list_objects(&db).await.map_err(|e| e.to_string())?;
            Ok((db, o.tables.into_iter().map(|t| t.name).collect()))
        });
    }

    fn run(&mut self, ctx: &egui::Context, p: Pending) {
        let session = self.server.session.clone();
        let stmts = p.run;
        let ok = p.success;
        self.run_task = runtime::spawn(ctx, async move {
            let mut c = session.conn().await.map_err(|e| e.to_string())?;
            for s in &stmts {
                let out = c
                    .execute_script(s.as_str(), &ExecOptions::default(), &CancelToken::new(), |_, _| {})
                    .await;
                if let Some(e) = out.iter().find_map(|o| o.error.clone()) {
                    return Err(e);
                }
            }
            Ok(ok)
        });
    }

    fn scope_value(&self) -> Result<GrantScope, String> {
        match self.scope {
            ScopeKind::Global => Ok(GrantScope::Global),
            ScopeKind::Database if !self.scope_db.is_empty() => Ok(GrantScope::Database(self.scope_db.clone())),
            ScopeKind::Table if !self.scope_db.is_empty() && !self.scope_table.is_empty() => {
                Ok(GrantScope::Table(self.scope_db.clone(), self.scope_table.clone()))
            }
            _ => Err("Choose a database and table for this scope".into()),
        }
    }

    fn prepare_grant(&mut self, grant: bool) {
        let Some(a) = self.selected.clone() else { return };
        let privs: Vec<String> = PRIVILEGES.iter().filter(|p| self.privs.contains(*p)).map(|p| p.to_string()).collect();
        let sql = self
            .scope_value()
            .and_then(|s| {
                if grant {
                    users::grant_sql(&a, &privs, &s, false)
                } else {
                    users::revoke_sql(&a, &privs, &s)
                }
                .map_err(|e| e.to_string())
            });
        match sql {
            Ok(sql) => {
                self.pending = Some(Pending {
                    title: if grant { "Grant privileges".into() } else { "Revoke privileges".into() },
                    preview: format!("{sql};"),
                    run: vec![Zeroizing::new(sql)],
                    success: if grant { "Privileges granted".into() } else { "Privileges revoked".into() },
                });
            }
            Err(e) => self.error = Some(e),
        }
    }

    fn account_list(&mut self, ui: &mut egui::Ui) {
        let egui_ctx = ui.ctx().clone();
        ui.horizontal(|ui| {
            ui.add(egui::TextEdit::singleline(&mut self.filter).hint_text("Filter accounts…").desired_width(150.0));
            if ui.button("⟳").on_hover_text("Reload").clicked() {
                self.reload(&egui_ctx);
            }
        });
        let ro = self.server.session.profile().read_only;
        if ui.add_enabled(!ro, egui::Button::new("＋ Create user…")).clicked() {
            self.dialog = Some(Dialog::Create {
                user: String::new(),
                host: "%".into(),
                pw: Zeroizing::new(String::new()),
                pw2: Zeroizing::new(String::new()),
            });
            self.dialog_error = None;
        }
        ui.separator();
        if self.load.is_running() && self.accounts.is_none() {
            ui.spinner();
        }
        let filter = self.filter.to_lowercase();
        let mut clicked: Option<Account> = None;
        if let Some(list) = &self.accounts {
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                for a in list.iter().filter(|a| filter.is_empty() || a.label().to_lowercase().contains(&filter)) {
                    let sel = self.selected.as_ref() == Some(a);
                    let name = if a.user.is_empty() { "(anonymous)".to_string() } else { a.user.clone() };
                    let r = ui.selectable_label(sel, format!("👤 {name} @ {}", a.host));
                    if r.clicked() {
                        clicked = Some(a.clone());
                    }
                }
            });
        }
        if let Some(a) = clicked {
            self.selected = Some(a);
            self.load_grants(&egui_ctx);
        }
    }

    fn details(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        let egui_ctx = ui.ctx().clone();
        let Some(acc) = self.selected.clone() else {
            ui.add_space(20.0);
            ui.label(RichText::new("Select an account on the left, or create a new one.").color(theme::muted(ui)));
            return;
        };
        let ro = self.server.session.profile().read_only;
        ui.horizontal(|ui| {
            ui.heading(acc.label());
            if self.run_task.is_running() {
                ui.spinner();
            }
        });
        ui.horizontal(|ui| {
            ui.add_enabled_ui(!ro, |ui| {
                if ui.button("🔑 Change password…").clicked() {
                    self.dialog = Some(Dialog::Password {
                        pw: Zeroizing::new(String::new()),
                        pw2: Zeroizing::new(String::new()),
                    });
                    self.dialog_error = None;
                }
                if ui.button("✏ Rename…").clicked() {
                    self.dialog = Some(Dialog::Rename {
                        user: acc.user.clone(),
                        host: acc.host.clone(),
                    });
                    self.dialog_error = None;
                }
                if ui.add(egui::Button::new(RichText::new("🗑 Drop").color(theme::DANGER))).clicked() {
                    ctx.push(Action::Confirm {
                        title: "Drop user".into(),
                        message: format!("Drop account {}?\n\nThe account and its privileges are removed. This cannot be undone.", acc.label()),
                        confirm_label: "Drop user".into(),
                        danger: true,
                        then: Box::new(Action::RunSql {
                            server: self.server.id,
                            database: None,
                            statements: vec![users::drop_user_sql(&acc)],
                            success: format!("Dropped {}", acc.label()),
                            refresh: false,
                        }),
                    });
                    self.selected = None;
                    self.grants = None;
                    self.reload_at = Some(Instant::now() + Duration::from_millis(1200));
                }
            });
            if ro {
                ui.label(RichText::new("Read-only connection").color(theme::WARNING));
            }
        });
        ui.separator();

        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            ui.label(RichText::new("Current grants").strong());
            match &self.grants {
                None => {
                    ui.spinner();
                }
                Some(Err(e)) => {
                    ui.colored_label(theme::DANGER, e);
                }
                Some(Ok(g)) => {
                    let font = egui::FontId::monospace(ctx.settings.font_size);
                    for line in g {
                        let job = crate::widgets::highlight::layout(line, font.clone(), &theme::syntax(ctx.dark));
                        ui.add(egui::Label::new(job).wrap().selectable(true));
                    }
                }
            }
            ui.add_space(10.0);
            ui.separator();
            ui.label(RichText::new("Grant / revoke privileges").strong());
            ui.horizontal(|ui| {
                ui.label("Scope:");
                ui.selectable_value(&mut self.scope, ScopeKind::Global, "Global (*.*)");
                ui.selectable_value(&mut self.scope, ScopeKind::Database, "Database");
                ui.selectable_value(&mut self.scope, ScopeKind::Table, "Table");
            });
            if self.scope != ScopeKind::Global {
                ui.horizontal(|ui| {
                    ui.label("Database:");
                    let before = self.scope_db.clone();
                    egui::ComboBox::from_id_salt(self.uid.to_string() + "scopedb")
                        .selected_text(if self.scope_db.is_empty() { "choose…" } else { &self.scope_db })
                        .show_ui(ui, |ui| {
                            for d in &self.databases {
                                ui.selectable_value(&mut self.scope_db, d.clone(), d);
                            }
                        });
                    if self.scope_db != before {
                        self.scope_table.clear();
                        self.tables.clear();
                        if self.scope == ScopeKind::Table {
                            let d = self.scope_db.clone();
                            self.load_tables(&egui_ctx, d);
                        }
                    }
                    if self.scope == ScopeKind::Table {
                        ui.label("Table:");
                        egui::ComboBox::from_id_salt(self.uid.to_string() + "scopetbl")
                            .selected_text(if self.scope_table.is_empty() { "choose…" } else { &self.scope_table })
                            .show_ui(ui, |ui| {
                                for t in &self.tables {
                                    ui.selectable_value(&mut self.scope_table, t.clone(), t);
                                }
                            });
                        if self.tables.is_empty() && !self.scope_db.is_empty() && !self.tables_task.is_running() {
                            let d = self.scope_db.clone();
                            self.load_tables(&egui_ctx, d);
                        }
                    }
                });
            }
            ui.add_space(4.0);
            egui::Grid::new(self.uid.to_string() + "privs").num_columns(3).spacing([24.0, 4.0]).show(ui, |ui| {
                for (i, p) in PRIVILEGES.iter().enumerate() {
                    let mut on = self.privs.contains(p);
                    if ui.checkbox(&mut on, *p).changed() {
                        if on {
                            self.privs.insert(p);
                        } else {
                            self.privs.remove(p);
                        }
                    }
                    if i % 3 == 2 {
                        ui.end_row();
                    }
                }
            });
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if ui.button("Clear").clicked() {
                    self.privs.clear();
                }
                ui.add_enabled_ui(!ro && !self.privs.is_empty(), |ui| {
                    if ui.button("Preview GRANT…").clicked() {
                        self.prepare_grant(true);
                    }
                    if ui.button("Preview REVOKE…").clicked() {
                        self.prepare_grant(false);
                    }
                });
            });
            if let Some(e) = &self.error {
                ui.colored_label(theme::DANGER, e);
            }
        });
    }

    fn dialogs(&mut self, ctx: &egui::Context) {
        // Create / password / rename.
        if let Some(mut d) = self.dialog.take() {
            let mut keep = true;
            let mut submit = false;
            let acc = self.selected.clone();
            let err = self.dialog_error.clone();
            egui::Modal::new(egui::Id::unique(self.uid).with("dlg")).show(ctx, |ui| {
                ui.set_width(380.0);
                match &mut d {
                    Dialog::Create { user, host, pw, pw2 } => {
                        ui.heading("Create user");
                        egui::Grid::new("create_user").num_columns(2).show(ui, |ui| {
                            ui.label("User name");
                            ui.text_edit_singleline(user);
                            ui.end_row();
                            ui.label("Host");
                            ui.text_edit_singleline(host);
                            ui.end_row();
                            ui.label("Password");
                            ui.add(egui::TextEdit::singleline(&mut **pw).password(true));
                            ui.end_row();
                            ui.label("Repeat");
                            ui.add(egui::TextEdit::singleline(&mut **pw2).password(true));
                            ui.end_row();
                        });
                    }
                    Dialog::Password { pw, pw2 } => {
                        ui.heading("Change password");
                        if let Some(a) = &acc {
                            ui.label(a.label());
                        }
                        egui::Grid::new("pw_user").num_columns(2).show(ui, |ui| {
                            ui.label("New password");
                            ui.add(egui::TextEdit::singleline(&mut **pw).password(true));
                            ui.end_row();
                            ui.label("Repeat");
                            ui.add(egui::TextEdit::singleline(&mut **pw2).password(true));
                            ui.end_row();
                        });
                    }
                    Dialog::Rename { user, host } => {
                        ui.heading("Rename user");
                        egui::Grid::new("rename_user").num_columns(2).show(ui, |ui| {
                            ui.label("User name");
                            ui.text_edit_singleline(user);
                            ui.end_row();
                            ui.label("Host");
                            ui.text_edit_singleline(host);
                            ui.end_row();
                        });
                    }
                }
                if let Some(e) = &err {
                    ui.colored_label(theme::DANGER, e);
                }
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button("Preview…").clicked() {
                        submit = true;
                    }
                    if ui.button("Cancel").clicked() {
                        keep = false;
                    }
                });
            });
            if submit {
                match self.build_dialog(&d) {
                    Ok(p) => {
                        self.pending = Some(p);
                        keep = false;
                        self.dialog_error = None;
                    }
                    Err(e) => self.dialog_error = Some(e),
                }
            }
            if keep {
                self.dialog = Some(d);
            }
        }

        // SQL preview.
        if let Some(p) = self.pending.take() {
            let mut keep = true;
            let mut apply = false;
            egui::Modal::new(egui::Id::unique(self.uid).with("pending")).show(ctx, |ui| {
                ui.set_width(520.0);
                ui.heading(&p.title);
                ui.label("The following SQL will be executed:");
                let mut text = p.preview.clone();
                ui.add(
                    egui::TextEdit::multiline(&mut text)
                        .font(egui::FontId::monospace(13.0))
                        .desired_rows(4)
                        .desired_width(f32::INFINITY)
                        .interactive(false),
                );
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button("Apply").clicked() {
                        apply = true;
                        keep = false;
                    }
                    if ui.button("Cancel").clicked() {
                        keep = false;
                    }
                });
            });
            if apply {
                self.run(ctx, p);
            } else if keep {
                self.pending = Some(p);
            }
        }
    }

    fn build_dialog(&self, d: &Dialog) -> Result<Pending, String> {
        match d {
            Dialog::Create { user, host, pw, pw2 } => {
                if **pw != **pw2 {
                    return Err("The passwords do not match".into());
                }
                let a = Account {
                    user: user.trim().to_string(),
                    host: host.trim().to_string(),
                };
                let sql = users::create_user_sql(&a, pw).map_err(|e| e.to_string())?;
                let preview = users::create_user_sql(&a, "********").map_err(|e| e.to_string())?;
                Ok(Pending {
                    title: "Create user".into(),
                    preview: format!("{preview};"),
                    run: vec![Zeroizing::new(sql)],
                    success: format!("Created {}", a.label()),
                })
            }
            Dialog::Password { pw, pw2 } => {
                if **pw != **pw2 {
                    return Err("The passwords do not match".into());
                }
                let a = self.selected.clone().ok_or("No account selected")?;
                Ok(Pending {
                    title: "Change password".into(),
                    preview: format!("{};", users::set_password_sql(&a, "********")),
                    run: vec![Zeroizing::new(users::set_password_sql(&a, pw))],
                    success: format!("Password changed for {}", a.label()),
                })
            }
            Dialog::Rename { user, host } => {
                let a = self.selected.clone().ok_or("No account selected")?;
                let to = Account {
                    user: user.trim().to_string(),
                    host: host.trim().to_string(),
                };
                if to.host.is_empty() {
                    return Err("Host is required (use % for any host)".into());
                }
                if to == a {
                    return Err("The name is unchanged".into());
                }
                Ok(Pending {
                    title: "Rename user".into(),
                    preview: format!("{};", users::rename_user_sql(&a, &to)),
                    run: vec![Zeroizing::new(users::rename_user_sql(&a, &to))],
                    success: format!("Renamed to {}", to.label()),
                })
            }
        }
    }
}

impl TabView for UsersTab {
    fn title(&self) -> String {
        format!("Users · {}", self.server.name)
    }
    fn icon(&self) -> &'static str {
        "👥"
    }
    fn server(&self) -> Option<Uuid> {
        Some(self.server.id)
    }
    fn key(&self) -> Option<String> {
        Some(format!("users:{}", self.server.id))
    }

    fn ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        let egui_ctx = ui.ctx().clone();
        if !self.server.session.capabilities().users {
            ui.add_space(20.0);
            ui.label("User management is available for MySQL and MariaDB.");
            return;
        }
        if self.accounts.is_none() && !self.load.is_running() && self.error.is_none() {
            self.reload(&egui_ctx);
            self.load_databases(&egui_ctx);
        }
        if let Some(r) = self.load.take() {
            match r {
                Ok(a) => {
                    if let Some(s) = &self.selected {
                        if !a.contains(s) {
                            self.selected = None;
                            self.grants = None;
                        }
                    }
                    self.accounts = Some(a);
                    self.error = None;
                }
                Err(e) => {
                    self.accounts = Some(Vec::new());
                    self.error = Some(e);
                }
            }
        }
        if let Some(r) = self.grants_task.take() {
            self.grants = Some(r);
        }
        if let Some(Ok(d)) = self.db_task.take() {
            self.databases = d;
        }
        if let Some(Ok((db, t))) = self.tables_task.take() {
            if db == self.scope_db {
                self.tables = t;
            }
        }
        if let Some(r) = self.run_task.take() {
            match r {
                Ok(m) => {
                    ctx.toasts.success(m);
                    self.error = None;
                    self.reload(&egui_ctx);
                    self.load_grants(&egui_ctx);
                }
                Err(e) => {
                    ctx.toasts.error(e.clone());
                    self.error = Some(e);
                }
            }
        }
        if let Some(t) = self.reload_at {
            if Instant::now() >= t {
                self.reload_at = None;
                self.reload(&egui_ctx);
            } else {
                egui_ctx.request_repaint_after(Duration::from_millis(200));
            }
        }

        if self.accounts.is_none() {
            ui.spinner();
            return;
        }
        if let Some(e) = &self.error {
            if self.accounts.as_ref().is_some_and(|a| a.is_empty()) {
                ui.colored_label(theme::DANGER, e);
                if ui.button("Retry").clicked() {
                    self.error = None;
                    self.accounts = None;
                }
                return;
            }
        }

        egui::Panel::left(self.uid.to_string() + "list")
            .resizable(true)
            .default_size(260.0)
            .show(ui, |ui| self.account_list(ui));
        egui::CentralPanel::default().show(ui, |ui| self.details(ui, ctx));
        self.dialogs(&egui_ctx);
    }
}
