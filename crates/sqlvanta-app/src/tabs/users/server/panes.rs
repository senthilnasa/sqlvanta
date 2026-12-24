//! The right side of the user manager: settings, membership, default
//! privileges and the privileges on the selected object.

use std::collections::{BTreeMap, BTreeSet};

use egui::RichText;
use sqlvanta_core::users::mssql::{self as ms, DbState, LoginKind, LoginState, UserKind};
use sqlvanta_core::users::postgres::{Membership, RoleState};
use sqlvanta_core::users::{DefaultKind, Securable, State};

use super::{dialogs, map_user, Edit, Engine, Node, ServerUsers};
use crate::theme;

/// Choices of the "add default privileges" row.
pub struct NewDefault {
    owner: String,
    schema: String,
    kind: DefaultKind,
}

impl Default for NewDefault {
    fn default() -> Self {
        Self { owner: String::new(), schema: String::new(), kind: DefaultKind::Tables }
    }
}

pub fn note(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text).color(theme::muted(ui)));
}

pub fn password_row(ui: &mut egui::Ui, label: &str, value: &mut String, hint: &str) {
    ui.label(label);
    ui.add(egui::TextEdit::singleline(value).password(true).hint_text(hint));
    ui.end_row();
}

pub fn check_row(ui: &mut egui::Ui, label: &str, value: &mut bool, text: &str) {
    ui.label(label);
    ui.checkbox(value, text);
    ui.end_row();
}

pub fn combo(ui: &mut egui::Ui, id: impl std::hash::Hash + std::fmt::Debug, value: &mut String, options: &[String], empty: &str) {
    let shown = if value.is_empty() { empty.to_string() } else { value.clone() };
    egui::ComboBox::from_id_salt(id).selected_text(shown).width(150.0).height(320.0).show_ui(ui, |ui| {
        if !empty.is_empty() {
            ui.selectable_value(value, String::new(), empty);
        }
        for o in options {
            ui.selectable_value(value, o.clone(), o);
        }
    });
}

/// Check boxes for a set of names.
fn name_checks(ui: &mut egui::Ui, set: &mut BTreeSet<String>, names: &[String]) {
    let columns = ((ui.available_width() / 230.0) as usize).clamp(1, 4);
    egui::Grid::new(("names", names.len(), names.first())).num_columns(columns).spacing([24.0, 4.0]).show(ui, |ui| {
        for (i, name) in names.iter().enumerate() {
            let mut on = set.contains(name);
            if ui.checkbox(&mut on, name.as_str()).changed() {
                if on {
                    set.insert(name.clone());
                } else {
                    set.remove(name);
                }
            }
            if i % columns == columns - 1 {
                ui.end_row();
            }
        }
    });
}

/// One row per role: member, and the options of the membership.
fn memberships(ui: &mut egui::Ui, id: &str, map: &mut BTreeMap<String, Membership>, names: &[String], options: bool, filter: &str) {
    egui::Grid::new(id).num_columns(5).spacing([16.0, 4.0]).striped(true).show(ui, |ui| {
        ui.strong("Role");
        ui.strong("Member");
        ui.strong("Admin").on_hover_text("May grant the membership to others");
        if options {
            ui.strong("Inherit").on_hover_text("Has the privileges without SET ROLE");
            ui.strong("Set").on_hover_text("May SET ROLE to it");
        }
        ui.end_row();
        for name in names.iter().filter(|n| filter.is_empty() || n.to_lowercase().contains(filter)) {
            ui.label(name);
            let held = map.get(name).copied();
            let mut member = held.is_some();
            if ui.checkbox(&mut member, "").changed() {
                if member {
                    map.insert(name.clone(), Membership::default());
                } else {
                    map.remove(name);
                }
            }
            let mut m = held.unwrap_or_default();
            ui.add_enabled_ui(held.is_some(), |ui| {
                ui.checkbox(&mut m.admin, "");
            });
            if options {
                ui.add_enabled_ui(held.is_some(), |ui| {
                    ui.checkbox(&mut m.inherit, "");
                });
                ui.add_enabled_ui(held.is_some(), |ui| {
                    ui.checkbox(&mut m.set, "");
                });
            }
            if held.is_some_and(|h| h != m) {
                map.insert(name.clone(), m);
            }
            ui.end_row();
        }
    });
}

impl ServerUsers {
    pub(super) fn pane(&mut self, ui: &mut egui::Ui, read_only: bool) {
        // The wide tables scroll sideways in a narrow window; forms wrap.
        let wide = matches!(self.node, Node::Membership | Node::On(_));
        egui::ScrollArea::new([wide, true]).auto_shrink([false, false]).show(ui, |ui| {
            // Narrow fields, so forms fit beside the tree.
            ui.spacing_mut().text_edit_width = 160.0;
            ui.add_enabled_ui(!read_only, |ui| match self.node.clone() {
                Node::Account => self.account_pane(ui),
                Node::Membership => self.membership_pane(ui),
                Node::Defaults => self.defaults_pane(ui),
                Node::On(on) => self.privileges_pane(ui, on),
            });
        });
    }

    fn account_pane(&mut self, ui: &mut egui::Ui) {
        let Some(edit) = self.edit.take() else { return };
        let edit = match edit {
            Edit::Role(mut r) => {
                self.role_fields(ui, &mut r);
                Edit::Role(r)
            }
            Edit::Login(mut l) => {
                self.login_fields(ui, &mut l);
                Edit::Login(l)
            }
            Edit::Principal(mut p) => {
                self.user_fields(ui, &mut p);
                Edit::Principal(p)
            }
            Edit::Oracle(mut a) => {
                if let Some(server) = self.oracle_server() {
                    super::oracle::account_fields(ui, self.id, &server, &mut a, &mut self.pw, &mut self.pw2);
                }
                Edit::Oracle(a)
            }
        };
        self.edit = Some(edit);
    }

    fn role_fields(&mut self, ui: &mut egui::Ui, r: &mut RoleState) {
        if r.public {
            ui.label(RichText::new("PUBLIC").strong());
            note(ui, "Stands for every role. What is granted to it, everyone may do; only its privileges can be changed.");
            return;
        }
        egui::Grid::new((self.id, "role")).num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
            ui.label("Role name");
            ui.text_edit_singleline(&mut r.name);
            ui.end_row();
            password_row(ui, "New password", &mut self.pw, "leave empty to keep it");
            password_row(ui, "Retype password", &mut self.pw2, "");
            let a = &mut r.attributes;
            check_row(ui, "Login", &mut a.login, "may connect");
            check_row(ui, "Superuser", &mut a.superuser, "every permission");
            check_row(ui, "Create databases", &mut a.createdb, "");
            check_row(ui, "Create roles", &mut a.createrole, "");
            check_row(ui, "Inherit", &mut a.inherit, "from its roles");
            check_row(ui, "Replication", &mut a.replication, "");
            check_row(ui, "Bypass row security", &mut a.bypassrls, "");
            ui.label("Connection limit").on_hover_text("-1 means no limit");
            ui.add(egui::DragValue::new(&mut a.connection_limit).range(-1..=100_000));
            ui.end_row();
            ui.label("Password valid until").on_hover_text("YYYY-MM-DD HH:MM, empty for never");
            ui.add(egui::TextEdit::singleline(&mut a.valid_until).hint_text("never"));
            ui.end_row();
        });
        note(ui, "Passwords are sent as a SCRAM-SHA-256 verifier, not in clear text.");
    }

    fn login_fields(&mut self, ui: &mut egui::Ui, l: &mut LoginState) {
        let databases: Vec<String> = match &self.engine {
            Some(Engine::Ms(s)) => s.databases.iter().map(|d| d.name.clone()).collect(),
            _ => Vec::new(),
        };
        let sql = l.kind == LoginKind::Sql;
        egui::Grid::new((self.id, "login")).num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
            ui.label("Login name");
            ui.text_edit_singleline(&mut l.name);
            ui.end_row();
            ui.label("Authentication");
            ui.label(match l.kind {
                LoginKind::Sql => "SQL Server",
                LoginKind::Windows => "Windows",
                LoginKind::External => "Microsoft Entra ID",
            });
            ui.end_row();
            if sql {
                password_row(ui, "New password", &mut self.pw, "leave empty to keep it");
                password_row(ui, "Retype password", &mut self.pw2, "");
                ui.label("Change at next login");
                ui.add_enabled(!self.pw.is_empty() && l.check_expiration, egui::Checkbox::new(&mut self.must_change, ""));
                ui.end_row();
            }
            ui.label("Default database");
            combo(ui, (self.id, "defdb"), &mut l.default_database, &databases, "");
            ui.end_row();
            if sql {
                check_row(ui, "Password policy", &mut l.check_policy, "enforce");
                ui.label("Password expiration");
                ui.add_enabled(l.check_policy, egui::Checkbox::new(&mut l.check_expiration, "enforce"));
                ui.end_row();
                if !l.check_policy {
                    l.check_expiration = false;
                }
            }
            check_row(ui, "Disabled", &mut l.disabled, "");
            if l.locked {
                ui.label("Locked out");
                ui.colored_label(theme::warning(), "after failed attempts; a new password does not unlock it");
                ui.end_row();
            }
        });
    }

    fn user_fields(&mut self, ui: &mut egui::Ui, p: &mut DbState) {
        if p.fixed {
            ui.label(RichText::new(&p.name).strong());
            note(ui, "Built in. Its members (roles) and permissions can be changed where the server allows it.");
            return;
        }
        let schemas = self.schemas_of(ui.ctx(), &p.db);
        egui::Grid::new((self.id, "dbuser")).num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
            ui.label(if p.role { "Role name" } else { "User name" });
            ui.text_edit_singleline(&mut p.name);
            ui.end_row();
            ui.label("Database");
            ui.label(&p.db);
            ui.end_row();
            if p.role {
                return;
            }
            ui.label("Type");
            ui.label(match p.kind {
                UserKind::Login => "User of a SQL login",
                UserKind::Windows => "Windows user or group",
                UserKind::Contained => "Contained user with its own password",
                UserKind::WithoutLogin => "User without a login",
                UserKind::External => "Microsoft Entra ID user",
            });
            ui.end_row();
            if !p.login.is_empty() {
                ui.label("Login");
                ui.label(&p.login);
                ui.end_row();
            }
            ui.label("Default schema");
            combo(ui, (self.id, "schema"), &mut p.default_schema, &schemas, "");
            ui.end_row();
            if p.kind == UserKind::Contained {
                password_row(ui, "New password", &mut self.pw, "leave empty to keep it");
                password_row(ui, "Retype password", &mut self.pw2, "");
            }
        });
        if !p.owned_schemas.is_empty() {
            note(ui, &format!("Owns the schemas: {}", p.owned_schemas.join(", ")));
        }
        if p.orphaned {
            self.remap_row(ui, p);
        }
    }

    fn remap_row(&mut self, ui: &mut egui::Ui, p: &DbState) {
        ui.add_space(8.0);
        ui.colored_label(theme::warning(), "Orphaned: the login this user was made for does not exist on this server.");
        let logins: Vec<String> = self.lists.logins.iter().filter(|l| l.kind == LoginKind::Sql).map(|l| l.name.clone()).collect();
        ui.horizontal(|ui| {
            ui.label("Map to login");
            combo(ui, (self.id, "remap"), &mut self.remap_to, &logins, "");
            if ui.add_enabled(!self.remap_to.is_empty(), egui::Button::new("Remap…")).clicked() {
                match ms::remap(p, &self.remap_to) {
                    Ok(statements) => {
                        self.pending = Some(dialogs::remap_pending(p, &self.remap_to, statements));
                    }
                    Err(e) => self.error = Some(e.to_string()),
                }
            }
        });
    }

    /// Schemas of a database, once loaded (SQL Server).
    pub(super) fn schemas_of(&mut self, ctx: &egui::Context, db: &str) -> Vec<String> {
        let (session, d) = (self.handle.session.clone(), db.to_string());
        let found = self.cache.schemas.get(ctx, &db.to_string(), move || async move {
            let mut c = session.conn().await.map_err(|e| e.to_string())?;
            ms::schemas(&mut c, &d).await.map_err(|e| e.to_string())
        });
        found.unwrap_or_default()
    }

    /// Users and roles of a database, once loaded: `(roles, users)`.
    fn principals_of(&mut self, ctx: &egui::Context, db: &str) -> (Vec<String>, Vec<String>) {
        let Some(Engine::Ms(server)) = self.engine.clone() else { return Default::default() };
        let (session, d) = (self.handle.session.clone(), db.to_string());
        let found = self.cache.principals.get(ctx, &db.to_string(), move || async move {
            let mut c = session.conn().await.map_err(|e| e.to_string())?;
            ms::list_principals(&mut c, &server, &d).await.map_err(|e| e.to_string())
        });
        let found = found.unwrap_or_default();
        let pick =
            |role: bool| found.iter().filter(|p| p.role == role && p.name != "public" && p.name != "dbo").map(|p| p.name.clone()).collect();
        (pick(true), pick(false))
    }

    fn membership_pane(&mut self, ui: &mut egui::Ui) {
        let Some(mut edit) = self.edit.take() else { return };
        match &mut edit {
            Edit::Oracle(a) => self.oracle_membership(ui, a),
            Edit::Role(r) => {
                let Some(Engine::Pg(server)) = &self.engine else { return };
                let options = server.has_member_options();
                ui.add(egui::TextEdit::singleline(&mut self.filter).hint_text("Filter roles"));
                let filter = self.filter.to_lowercase();
                let others = |r: &RoleState| self.lists.roles.iter().filter(|o| o.name != r.name).collect::<Vec<_>>();
                let roles: Vec<String> = others(r).iter().map(|o| o.name.clone()).collect();
                let possible: Vec<String> = others(r).iter().filter(|o| !o.builtin).map(|o| o.name.clone()).collect();
                ui.add_space(6.0);
                ui.label(RichText::new(format!("{} is a member of", r.name)).strong());
                memberships(ui, "member-of", &mut r.member_of, &roles, options, &filter);
                ui.add_space(10.0);
                ui.label(RichText::new(format!("Members of {}", r.name)).strong());
                memberships(ui, "members", &mut r.members, &possible, options, &filter);
            }
            Edit::Login(l) => {
                let Some(Engine::Ms(server)) = &self.engine else { return };
                ui.label(RichText::new("Server roles").strong());
                name_checks(ui, &mut l.server_roles, &server.server_roles);
                note(ui, "Database roles are under each database.");
            }
            Edit::Principal(p) => {
                let (roles, users) = self.principals_of(ui.ctx(), &p.db);
                let roles: Vec<String> = roles.into_iter().filter(|r| *r != p.name).collect();
                ui.label(RichText::new(format!("{} is a member of", p.name)).strong());
                name_checks(ui, &mut p.member_of, &roles);
                if p.role {
                    ui.add_space(10.0);
                    ui.label(RichText::new(format!("Members of {}", p.name)).strong());
                    let members: Vec<String> = users.into_iter().filter(|u| u != "guest").chain(roles).collect();
                    name_checks(ui, &mut p.members, &members);
                }
            }
        }
        self.edit = Some(edit);
    }

    fn defaults_pane(&mut self, ui: &mut egui::Ui) {
        let Some(Engine::Pg(server)) = self.engine.clone() else { return };
        ui.label(RichText::new("Default privileges").strong());
        note(ui, "Privileges this role gets on objects created later. Entries are listed in the tree; add one here.");
        let owners: Vec<String> = self.lists.roles.iter().filter(|r| !r.builtin).map(|r| r.name.clone()).collect();
        if self.new_default.owner.is_empty() {
            self.new_default.owner = server.current_user.clone();
        }
        egui::Grid::new((self.id, "new-default")).num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
            ui.label("Objects created by");
            combo(ui, (self.id, "owner"), &mut self.new_default.owner, &owners, "");
            ui.end_row();
            ui.label("In schema");
            let new = &mut self.new_default;
            if new.kind == DefaultKind::Schemas {
                new.schema.clear();
            }
            ui.add_enabled_ui(new.kind != DefaultKind::Schemas, |ui| {
                combo(ui, (self.id, "in-schema"), &mut new.schema, &server.schemas, "(any schema)");
            });
            ui.end_row();
            ui.label("Object type");
            egui::ComboBox::from_id_salt((self.id, "kind")).selected_text(new.kind.sql()).width(150.0).show_ui(ui, |ui| {
                for k in DefaultKind::ALL {
                    ui.selectable_value(&mut new.kind, k, k.sql());
                }
            });
            ui.end_row();
        });
        if ui.button("Add entry").clicked() {
            let n = &self.new_default;
            let on = Securable::Default { owner: n.owner.clone(), schema: n.schema.clone(), kind: n.kind };
            if let Some(edit) = &mut self.edit {
                if edit.get(&on).is_none() {
                    edit.set(&on, Default::default());
                }
            }
            self.node = Node::On(on);
            self.defaults_open = true;
        }
    }

    /// The user of a login in one database: whether it exists, its name,
    /// schema and roles.
    fn mapping_fields(&mut self, ui: &mut egui::Ui, db: &str) {
        let schemas = self.schemas_of(ui.ctx(), db);
        let (roles, _) = self.principals_of(ui.ctx(), db);
        let Some(Edit::Login(l)) = &mut self.edit else { return };
        let login = l.name.clone();
        let Some(user) = l.databases.get_mut(db) else {
            note(ui, "This database cannot be read with this account.");
            return;
        };
        if user.fixed {
            note(ui, &format!("The login is {} here, which cannot be changed.", user.name));
            return;
        }
        let mut mapped = !user.name.is_empty();
        if ui.checkbox(&mut mapped, "The login has a user in this database").changed() {
            if mapped {
                map_user(user, &login);
            } else {
                // Unticked and ticked again: what the server has comes back.
                let held = self.held.as_ref().and_then(|h| match &h.state {
                    Edit::Login(h) => h.databases.get(db).cloned(),
                    _ => None,
                });
                *user = DbState { db: user.db.clone(), kind: user.kind, login: user.login.clone(), ..Default::default() };
                if held.is_none_or(|h| h.name.is_empty()) {
                    user.perms.clear();
                }
            }
        }
        if user.name.is_empty() {
            return;
        }
        egui::Grid::new((self.id, "mapping")).num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
            ui.label("User name");
            ui.text_edit_singleline(&mut user.name);
            ui.end_row();
            ui.label("Default schema");
            combo(ui, (self.id, "map-schema"), &mut user.default_schema, &schemas, "");
            ui.end_row();
        });
        ui.add_space(6.0);
        ui.label(RichText::new("Database roles").strong());
        name_checks(ui, &mut user.member_of, &roles);
        ui.separator();
    }

    fn privileges_pane(&mut self, ui: &mut egui::Ui, on: Securable) {
        let Some(engine) = self.engine.clone() else { return };
        let login_database = matches!((&self.edit, &on), (Some(Edit::Login(_)), Securable::Database(_)));
        if let (true, Securable::Database(db)) = (login_database, &on) {
            ui.label(RichText::new(format!("Database {db}")).strong());
            self.mapping_fields(ui, db);
        }
        let Some(edit) = &self.edit else { return };
        if let (Edit::Login(l), Some(db)) = (edit, Edit::database_of(&on)) {
            match l.databases.get(db) {
                Some(u) if u.fixed => {
                    if !login_database {
                        note(ui, &format!("The login is {} in this database, which already may do everything.", u.name));
                    }
                    return;
                }
                None => return,
                _ => {}
            }
        }
        let denies = matches!(engine, Engine::Ms(_));
        let public = self.held.as_ref().map(|h| h.public.get(&on).cloned().unwrap_or_default()).unwrap_or_default();
        let show_public = matches!(edit, Edit::Role(r) if !r.public);
        let mut list = engine.privileges(&on);
        // Privileges held that the list does not know are shown too.
        let held = self.held.as_ref().and_then(|h| h.state.get(&on));
        for p in held.into_iter().flatten().map(|p| p.0) {
            if !list.contains(p) {
                list.push(p.clone());
            }
        }
        let before = edit.get(&on).cloned().unwrap_or_default();
        let mut states = before.clone();
        let oracle = matches!(engine, Engine::Ora(_));
        if oracle && matches!(on, Securable::Schema { .. }) {
            note(ui, "Oracle grants on objects, not on schemas: open the schema and choose one.");
            return;
        }
        let system = oracle && on == Securable::Server;
        let title = if system { "System privileges".to_string() } else { format!("Privileges on {}", on.label()) };
        ui.label(RichText::new(title).strong());
        match &on {
            Securable::Database(db) if matches!(&engine, Engine::Pg(s) if s.database != *db) => {
                note(ui, "Connect to this database to manage the schemas and objects in it.");
            }
            Securable::Column { .. } if oracle => {
                note(ui, "Oracle cannot revoke one column: the privilege is revoked on the table and the rest granted again.");
            }
            Securable::Column { .. } => note(ui, "Privileges on the whole table apply to its columns too."),
            Securable::Schema { .. } if !denies => note(ui, "USAGE is needed to reach anything in the schema."),
            _ => {}
        }
        let long = list.len() > 16;
        ui.horizontal(|ui| {
            if ui.button("Grant all").clicked() {
                for p in &list {
                    states.entry(p.clone()).or_insert(State::Grant);
                }
            }
            if ui.button("Clear all").clicked() {
                states.clear();
            }
            if long {
                ui.add(egui::TextEdit::singleline(&mut self.filter).hint_text("Filter privileges"));
            }
        });
        ui.separator();
        let filter = if long { self.filter.to_uppercase() } else { String::new() };
        egui::Grid::new((self.id, "privs")).num_columns(5).spacing([18.0, 4.0]).striped(true).show(ui, |ui| {
            ui.strong("Grant");
            if system {
                ui.strong("With admin").on_hover_text("WITH ADMIN OPTION: may pass it on");
            } else {
                ui.strong("With grant").on_hover_text("WITH GRANT OPTION: may pass it on");
            }
            if denies {
                ui.strong("Deny");
            }
            if show_public {
                ui.strong("PUBLIC").on_hover_text("Everyone holds it, through PUBLIC");
            }
            ui.strong("Privilege");
            ui.end_row();
            for p in list.iter().filter(|p| p.contains(&filter)) {
                let state = states.get(p).copied();
                let mut grant = matches!(state, Some(State::Grant | State::GrantOption));
                let mut option = state == Some(State::GrantOption);
                let mut deny = state == Some(State::Deny);
                let mut next = None;
                if ui.checkbox(&mut grant, "").changed() {
                    next = Some(grant.then_some(State::Grant));
                }
                if ui.checkbox(&mut option, "").changed() {
                    next = Some(Some(if option { State::GrantOption } else { State::Grant }));
                }
                if denies && ui.checkbox(&mut deny, "").changed() {
                    next = Some(deny.then_some(State::Deny));
                }
                match next {
                    Some(Some(s)) => {
                        states.insert(p.clone(), s);
                    }
                    Some(None) => {
                        states.remove(p);
                    }
                    None => {}
                }
                if show_public {
                    ui.label(if public.contains_key(p) { "✔" } else { "" });
                }
                ui.label(p);
                ui.end_row();
            }
        });
        if states != before {
            if let Some(edit) = &mut self.edit {
                edit.set(&on, states);
            }
        }
    }
}
