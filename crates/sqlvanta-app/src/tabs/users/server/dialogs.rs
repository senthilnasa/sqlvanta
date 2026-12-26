//! Add, clone and delete, and the SQL preview before anything runs.

use crate::i18n::tr;
use egui::{Key, RichText};
use sqlvanta_core::users::mssql::{self as ms, Access, DbState, LoginKind, LoginState, UserKind};
use sqlvanta_core::users::postgres::{self as pg, Dependencies, Owned, RoleState};
use sqlvanta_core::users::{self, Securable, Stmt};
use zeroize::Zeroizing;

use super::panes::{check_row, combo, note, password_row};
use super::{Edit, Engine, Pending, ServerUsers, Who};
use crate::runtime;
use crate::tabs::users::common;
use crate::theme;

/// The fields of "Add new" and "Clone".
#[derive(Default)]
pub struct NewForm {
    pub(super) name: String,
    pub(super) pw: Zeroizing<String>,
    pub(super) pw2: Zeroizing<String>,
    pub(super) can_login: bool,
    login_kind: LoginKind,
    check_policy: bool,
    check_expiration: bool,
    must_change: bool,
    default_database: String,
    /// A database role instead of a user.
    pub(super) role: bool,
    user_kind: UserKind,
    login: String,
    default_schema: String,
    /// Oracle account settings; empty for the server's own defaults.
    pub(super) tablespace: String,
    pub(super) temporary: String,
    pub(super) profile: String,
}

pub enum Dialog {
    New(NewForm),
    Clone(NewForm),
    DropRole {
        name: String,
        deps: Dependencies,
        reassign: bool,
        to: String,
    },
    DropOracle {
        state: Box<sqlvanta_core::users::oracle::Account>,
        owned: Vec<(String, u64)>,
        cascade: bool,
    },
    DropLogin {
        state: Box<LoginState>,
        owned: Vec<String>,
        users: bool,
    },
    /// Leave unsaved changes to select something else.
    Discard(Who),
    DiscardScope(Option<String>),
}

pub fn remap_pending(user: &DbState, login: &str, statements: Vec<Stmt>) -> Pending {
    Pending {
        title: tr!("Map user {name} to login {login}", name = user.name, login = login),
        warnings: Vec::new(),
        statements,
        success: tr!("{name} now belongs to {login}", name = user.name, login = login),
        ok: tr("Apply"),
        danger: false,
        then: Some(Who::Principal { db: user.db.clone(), name: user.name.clone() }),
        expect: None,
    }
}

pub(super) fn delete_pending(title: String, warnings: Vec<String>, statements: Vec<Stmt>, ok: &'static str, name: &str) -> Pending {
    Pending { title, warnings, statements, success: tr!("Deleted {name}", name = name), ok, danger: true, then: None, expect: None }
}

impl ServerUsers {
    fn new_form(&self) -> NewForm {
        NewForm { can_login: true, check_policy: true, default_database: "master".into(), ..Default::default() }
    }

    pub(super) fn open_add(&mut self) {
        let mut form = self.new_form();
        if let Some(Engine::Ms(s)) = &self.engine {
            if s.logins == Access::Unavailable {
                form.user_kind = UserKind::Contained;
            }
        }
        self.dialog = Some(Dialog::New(form));
        self.dialog_error = None;
    }

    pub(super) fn open_clone(&mut self) {
        let mut form = self.new_form();
        match self.held.as_ref().map(|h| &h.state) {
            Some(Edit::Role(r)) => form.can_login = r.attributes.login,
            Some(Edit::Login(l)) => form.login_kind = l.kind,
            Some(Edit::Principal(p)) => {
                form.role = p.role;
                form.user_kind = p.kind;
                form.default_schema = p.default_schema.clone();
            }
            Some(Edit::Oracle(a)) => self.oracle_clone_form(&mut form, a),
            None => return,
        }
        self.dialog = Some(Dialog::Clone(form));
        self.dialog_error = None;
    }

    pub(super) fn open_delete(&mut self, egui_ctx: &egui::Context) {
        let (Some(engine), Some(held)) = (self.engine.clone(), self.held.as_ref()) else { return };
        let session = self.handle.session.clone();
        self.error = None;
        if let Edit::Oracle(a) = &held.state {
            let a = a.clone();
            self.open_oracle_delete(egui_ctx, &a);
            return;
        }
        match (&held.state, engine) {
            (Edit::Role(r), Engine::Pg(server)) => {
                let name = r.name.clone();
                self.preparing = runtime::spawn(egui_ctx, async move {
                    let mut c = session.conn().await.map_err(|e| e.to_string())?;
                    let deps = pg::dependencies(&mut c, &name).await.map_err(|e| e.to_string())?;
                    Ok(Dialog::DropRole { name, deps, reassign: true, to: server.current_user.clone() })
                });
            }
            (Edit::Login(l), _) => {
                let state = l.clone();
                self.preparing = runtime::spawn(egui_ctx, async move {
                    let mut c = session.conn().await.map_err(|e| e.to_string())?;
                    let owned = ms::owned_databases(&mut c, &state.name).await.map_err(|e| e.to_string())?;
                    Ok(Dialog::DropLogin { state, owned, users: true })
                });
            }
            (Edit::Principal(p), _) => {
                let mut warnings = Vec::new();
                if !p.owned_schemas.is_empty() || !p.owned_roles.is_empty() || !p.owned_objects.is_empty() {
                    warnings.push(tr("What it owns is handed to dbo first.").to_string());
                }
                let title = if p.role {
                    tr!("Delete role {name} in {db}? This cannot be undone.", name = p.name, db = p.db)
                } else {
                    tr!("Delete user {name} in {db}? This cannot be undone.", name = p.name, db = p.db)
                };
                self.pending = Some(delete_pending(
                    title,
                    warnings,
                    ms::drop_principal(p),
                    if p.role { tr("Delete role") } else { tr("Delete user") },
                    &p.name,
                ));
            }
            _ => {}
        }
    }

    /// Statements of the Add and Clone dialogs.
    fn create_plan(&self, f: &NewForm, clone: bool) -> Result<Pending, String> {
        let Some(engine) = &self.engine else { return Err(tr("Not loaded yet").into()) };
        if *f.pw != *f.pw2 {
            return Err(tr("The passwords do not match").into());
        }
        let name = f.name.trim().to_string();
        if self.lists.entries.iter().any(|e| e.who.name() == name) {
            return Err(tr!("{name} exists already", name = name));
        }
        let held = match (&self.held, clone) {
            (Some(h), true) => Some(&h.state),
            (None, true) => return Err(tr("Select what to clone first").into()),
            _ => None,
        };
        let err = |e: sqlvanta_core::Error| e.to_string();
        let password = (!f.pw.is_empty()).then(|| f.pw.as_str());
        let (statements, then) = match engine {
            Engine::Ora(_) => self.oracle_create(f, clone, password)?,
            Engine::Pg(s) => {
                let mut role = match held {
                    Some(Edit::Role(r)) => r.clone(),
                    _ => RoleState::default(),
                };
                role.name = name.clone();
                role.attributes.login = f.can_login;
                (pg::create(s, &role, password).map_err(err)?, Who::Role { name: name.clone(), public: false })
            }
            Engine::Ms(s) if self.scope.is_none() => {
                let login = match held {
                    Some(Edit::Login(l)) => ms::clone_login(l, &name),
                    _ => LoginState {
                        name: name.clone(),
                        kind: f.login_kind,
                        check_policy: f.check_policy,
                        check_expiration: f.check_expiration && f.check_policy,
                        default_database: f.default_database.clone(),
                        ..Default::default()
                    },
                };
                let password = password.filter(|_| login.kind == LoginKind::Sql);
                (ms::create_login(s, &login, password, f.must_change).map_err(err)?, Who::Login(name.clone()))
            }
            Engine::Ms(s) => {
                let db = self.scope.clone().unwrap_or_default();
                let mut user = match held {
                    Some(Edit::Principal(p)) => p.clone(),
                    _ => {
                        let mut p = DbState { db: db.clone(), ..Default::default() };
                        if !f.role {
                            p.perms.entry(Securable::Database(db.clone())).or_default().insert("CONNECT".into(), users::State::Grant);
                        }
                        p
                    }
                };
                user.name = name.clone();
                user.role = f.role;
                user.kind = f.user_kind;
                user.login = f.login.clone();
                user.default_schema = f.default_schema.clone();
                let blank = DbState { db: db.clone(), ..Default::default() };
                let password = password.filter(|_| !f.role && f.user_kind == UserKind::Contained);
                (ms::principal_changes(s, &blank, &user, password).map_err(err)?, Who::Principal { db, name: name.clone() })
            }
        };
        Ok(Pending {
            title: format!("{} {name}", if clone { tr("Clone to") } else { tr("Create") }),
            warnings: Vec::new(),
            statements,
            success: tr!("Created {name}", name = name),
            ok: tr("Apply"),
            danger: false,
            then: Some(then),
            expect: None,
        })
    }

    fn form_fields(&mut self, ui: &mut egui::Ui, f: &mut NewForm, clone: bool) {
        let Some(engine) = self.engine.clone() else { return };
        let id = self.id;
        let database_scope = self.scope.clone();
        let logins: Vec<String> = self.lists.logins.iter().map(|l| l.name.clone()).collect();
        let schemas = database_scope.as_ref().map(|db| self.schemas_of(ui.ctx(), db)).unwrap_or_default();
        egui::Grid::new((id, "new")).num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
            let password = |ui: &mut egui::Ui, f: &mut NewForm| {
                password_row(ui, tr("Password"), &mut f.pw, "");
                password_row(ui, tr("Retype password"), &mut f.pw2, "");
            };
            match &engine {
                Engine::Pg(_) => {
                    ui.label(tr("Role name"));
                    ui.text_edit_singleline(&mut f.name);
                    ui.end_row();
                    check_row(ui, tr("Login"), &mut f.can_login, tr("may connect"));
                    password(ui, f);
                }
                Engine::Ora(s) => self.oracle_fields(ui, s, f, clone),
                Engine::Ms(s) if database_scope.is_none() => {
                    if !clone {
                        ui.label(tr("Authentication"));
                        let label = |k| if k == LoginKind::Windows { "Windows" } else { tr("SQL Server authentication") };
                        egui::ComboBox::from_id_salt((id, "auth")).selected_text(label(f.login_kind)).width(220.0).show_ui(ui, |ui| {
                            for k in [LoginKind::Sql, LoginKind::Windows] {
                                ui.selectable_value(&mut f.login_kind, k, label(k));
                            }
                        });
                        ui.end_row();
                    }
                    ui.label(tr("Login name")).on_hover_text(tr("Windows logins are written DOMAIN\\name"));
                    ui.text_edit_singleline(&mut f.name);
                    ui.end_row();
                    if f.login_kind == LoginKind::Sql {
                        password(ui, f);
                    }
                    if !clone {
                        ui.label(tr("Default database"));
                        let names: Vec<String> = s.databases.iter().map(|d| d.name.clone()).collect();
                        combo(ui, (id, "new-db"), &mut f.default_database, &names, "");
                        ui.end_row();
                        if f.login_kind == LoginKind::Sql {
                            check_row(ui, tr("Password policy"), &mut f.check_policy, "enforce");
                            ui.label(tr("Password expiration"));
                            ui.add_enabled(f.check_policy, egui::Checkbox::new(&mut f.check_expiration, "enforce"));
                            ui.end_row();
                            ui.label(tr("Change at next login"));
                            ui.add_enabled(f.check_expiration && f.check_policy, egui::Checkbox::new(&mut f.must_change, ""));
                            ui.end_row();
                        }
                    }
                }
                Engine::Ms(s) => {
                    if !clone {
                        ui.label(tr("Create a"));
                        ui.horizontal(|ui| {
                            ui.radio_value(&mut f.role, false, tr("User"));
                            ui.radio_value(&mut f.role, true, tr("Role"));
                        });
                        ui.end_row();
                    }
                    ui.label(tr("Name"));
                    ui.text_edit_singleline(&mut f.name);
                    ui.end_row();
                    if f.role {
                        return;
                    }
                    let contained = s.databases.iter().any(|d| Some(&d.name) == database_scope.as_ref() && d.contained);
                    let mut kinds = Vec::new();
                    if s.logins != Access::Unavailable {
                        kinds.push((UserKind::Login, tr("For a login")));
                    }
                    if contained {
                        kinds.push((UserKind::Contained, tr("With its own password")));
                    }
                    kinds.push((UserKind::WithoutLogin, tr("Without a login")));
                    if s.azure {
                        kinds.push((UserKind::External, tr("Microsoft Entra ID")));
                    }
                    if f.user_kind == UserKind::Windows {
                        f.user_kind = UserKind::Login;
                    }
                    if !kinds.iter().any(|k| k.0 == f.user_kind) {
                        f.user_kind = kinds[0].0;
                    }
                    ui.label(tr("Type"));
                    let shown = kinds.iter().find(|k| k.0 == f.user_kind).map_or("", |k| k.1);
                    egui::ComboBox::from_id_salt((id, "user-kind")).selected_text(shown).width(220.0).show_ui(ui, |ui| {
                        for (k, label) in kinds {
                            ui.selectable_value(&mut f.user_kind, k, label);
                        }
                    });
                    ui.end_row();
                    match f.user_kind {
                        UserKind::Login => {
                            ui.label(tr("Login"));
                            combo(ui, (id, "for-login"), &mut f.login, &logins, "");
                            ui.end_row();
                        }
                        UserKind::Contained => password(ui, f),
                        _ => {}
                    }
                    ui.label(tr("Default schema"));
                    combo(ui, (id, "new-schema"), &mut f.default_schema, &schemas, "(dbo)");
                    ui.end_row();
                }
            }
        });
        if clone {
            note(ui, tr("The copy gets the same roles and privileges. Give it its own password."));
            if matches!(engine, Engine::Pg(_)) {
                note(ui, tr("Privileges in other databases are not copied."));
            }
        }
    }

    pub(super) fn dialogs(&mut self, egui_ctx: &egui::Context) {
        if let Some(mut d) = self.dialog.take() {
            let (mut keep, mut submit) = (true, false);
            let error = self.dialog_error.clone();
            let noun = crate::i18n::lower(self.noun());
            egui::Modal::new(egui::Id::unique(self.id).with("dialog")).show(egui_ctx, |ui| {
                ui.set_width(460.0);
                let max = ui.ctx().content_rect().height() - 190.0;
                match &mut d {
                    Dialog::New(f) => {
                        ui.heading(tr!("Add new {noun}", noun = noun));
                        egui::ScrollArea::vertical().max_height(max).show(ui, |ui| self.form_fields(ui, f, false));
                    }
                    Dialog::Clone(f) => {
                        ui.heading(tr!("Clone {noun}", noun = noun));
                        egui::ScrollArea::vertical().max_height(max).show(ui, |ui| self.form_fields(ui, f, true));
                    }
                    Dialog::DropRole { name, deps, reassign, to } => {
                        ui.heading(tr!("Delete role {name}", name = name));
                        egui::ScrollArea::vertical().max_height(max).show(ui, |ui| self.owned_choice(ui, name, deps, reassign, to));
                    }
                    Dialog::DropLogin { state, owned, users } => {
                        ui.heading(tr!("Delete login {name}", name = state.name));
                        let mapped: Vec<&str> =
                            state.databases.values().filter(|u| !u.name.is_empty() && !u.fixed).map(|u| u.db.as_str()).collect();
                        if mapped.is_empty() {
                            ui.label(tr("It has no database users."));
                        } else {
                            ui.checkbox(users, tr!("Also delete its users in: {mapped}", mapped = mapped.join(", ")));
                            note(ui, tr("Kept users are left orphaned. Schemas and roles they own go to dbo."));
                        }
                        if !owned.is_empty() {
                            ui.colored_label(
                                theme::warning(),
                                tr!("It owns databases, which sa takes over: {owned}", owned = owned.join(", ")),
                            );
                        }
                    }
                    Dialog::DropOracle { state, owned, cascade } => {
                        ui.heading(if state.role {
                            tr!("Delete role {name}", name = state.name)
                        } else {
                            tr!("Delete user {name}", name = state.name)
                        });
                        egui::ScrollArea::vertical().max_height(max).show(ui, |ui| Self::oracle_delete_body(ui, state, owned, cascade));
                    }
                    Dialog::Discard(who) => {
                        ui.heading(tr("Unsaved changes"));
                        ui.label(tr!("Discard the changes and open {name}?", name = who.name()));
                    }
                    Dialog::DiscardScope(_) => {
                        ui.heading(tr("Unsaved changes"));
                        ui.label(tr("Discard the changes?"));
                    }
                }
                if let Some(e) = &error {
                    ui.colored_label(theme::danger(), e);
                }
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    let ok = match &d {
                        Dialog::New(_) => tr("Create…"),
                        Dialog::Clone(_) => tr("Clone…"),
                        Dialog::DropRole { .. } | Dialog::DropLogin { .. } | Dialog::DropOracle { .. } => tr("Continue…"),
                        Dialog::Discard(_) | Dialog::DiscardScope(_) => tr("Discard"),
                    };
                    if ui.button(ok).clicked() {
                        submit = true;
                    }
                    if ui.button(tr("Cancel")).clicked() || ui.input(|i| i.key_pressed(Key::Escape)) {
                        keep = false;
                    }
                });
            });
            if submit {
                match self.submit(egui_ctx, &d) {
                    Ok(pending) => {
                        keep = false;
                        self.pending = pending.or(self.pending.take());
                    }
                    Err(e) => self.dialog_error = Some(e),
                }
            }
            if keep {
                self.dialog = Some(d);
            } else {
                self.dialog_error = None;
            }
        }

        if let Some(p) = self.pending.take() {
            let dialect = self.engine.as_ref().map(Engine::dialect).unwrap_or_default();
            let sql = users::preview(dialect, &p.statements);
            let id = egui::Id::unique(self.id).with("pending");
            match common::preview_modal(egui_ctx, id, &p.title, &p.warnings, &sql, p.ok, p.danger) {
                Some(true) => self.execute(egui_ctx, p),
                Some(false) => {}
                None => self.pending = Some(p),
            }
        }
    }

    /// Act on a dialog's button; a plan is shown for approval next.
    fn submit(&mut self, egui_ctx: &egui::Context, d: &Dialog) -> Result<Option<Pending>, String> {
        Ok(match d {
            Dialog::New(f) => Some(self.create_plan(f, false)?),
            Dialog::Clone(f) => Some(self.create_plan(f, true)?),
            Dialog::DropRole { name, deps, reassign, to } => {
                let Some(Engine::Pg(server)) = &self.engine else { return Ok(None) };
                let owned = if *reassign { Owned::Reassign(to.clone()) } else { Owned::Drop };
                let statements = pg::drop_role(server, name, deps, &owned).map_err(|e| e.to_string())?;
                let warnings = match (&owned, deps.owns_anything()) {
                    (Owned::Drop, true) => vec![tr!("Every object {name} owns is deleted with its data.", name = name)],
                    _ => Vec::new(),
                };
                let title = tr!("Delete role {name}? This cannot be undone.", name = name);
                Some(delete_pending(title, warnings, statements, tr("Delete role"), name))
            }
            Dialog::DropOracle { state, owned, cascade } => Some(self.oracle_delete_plan(state, owned, *cascade)?),
            Dialog::DropLogin { state, owned, users } => Some(delete_pending(
                tr!("Delete login {name}? This cannot be undone.", name = state.name),
                Vec::new(),
                ms::drop_login(state, owned, *users),
                tr("Delete login"),
                &state.name,
            )),
            Dialog::Discard(who) => {
                self.select(egui_ctx, who.clone());
                None
            }
            Dialog::DiscardScope(scope) => {
                self.switch_scope(egui_ctx, scope.clone());
                None
            }
        })
    }

    /// What becomes of the objects a role owns.
    fn owned_choice(&self, ui: &mut egui::Ui, name: &str, deps: &Dependencies, reassign: &mut bool, to: &mut String) {
        if !deps.owns_anything() {
            ui.label(tr("It owns no objects. Privileges naming it are revoked first."));
            return;
        }
        ui.colored_label(theme::warning(), tr!("{name} owns objects, so it cannot just be dropped.", name = name));
        for db in &deps.owned_databases {
            ui.label(tr!("• the database {db}", db = db));
        }
        for d in deps.databases.iter().filter(|d| d.owned > 0) {
            ui.label(
                RichText::new(trn!(
                    "{owned} object(s) in {database}",
                    "{owned} object(s) in {database}",
                    d.owned,
                    owned = d.owned,
                    database = d.database
                ))
                .strong(),
            );
            for o in d.objects.iter().take(12) {
                ui.label(format!("• {o}"));
            }
            if d.objects.len() > 12 {
                note(ui, &tr!("… and {len} more", len = d.objects.len() - 12));
            }
        }
        ui.add_space(6.0);
        ui.radio_value(reassign, true, tr("Give them to another role (REASSIGN OWNED)"));
        if *reassign {
            let roles: Vec<String> = self.lists.roles.iter().filter(|r| !r.builtin && r.name != name).map(|r| r.name.clone()).collect();
            ui.indent("reassign-to", |ui| combo(ui, (self.id, "reassign"), to, &roles, ""));
        }
        ui.radio_value(reassign, false, RichText::new(tr("Delete them and their data (DROP OWNED)")).color(theme::danger()));
        if !*reassign && !deps.owned_databases.is_empty() {
            note(ui, tr("Databases are not deleted: you become their owner."));
        }
    }
}
