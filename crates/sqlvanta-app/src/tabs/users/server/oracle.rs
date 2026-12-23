//! The Oracle parts of the user manager: account settings, role grants, and
//! the dialogs to add, clone and delete.

use std::collections::BTreeMap;

use egui::RichText;
use sqlvanta_core::engine::Dialect;
use sqlvanta_core::users::oracle::{self as ora, Account, Grant};
use sqlvanta_core::users::{Securable, State};

use super::dialogs::{delete_pending, Dialog, NewForm};
use super::panes::{check_row, combo, note, password_row};
use super::{Edit, Engine, Pending, ServerUsers, Who};
use crate::theme;

/// The fields of the account page.
pub fn account_fields(ui: &mut egui::Ui, id: uuid::Uuid, server: &ora::Server, a: &mut Account, pw: &mut String, pw2: &mut String) {
    if a.public {
        ui.label(RichText::new("PUBLIC").strong());
        note(ui, "Stands for every user. What is granted to it, everyone may do; only its privileges can be changed.");
        return;
    }
    if a.builtin {
        note(ui, "Maintained by Oracle. It can be looked at; change it only if Oracle's documentation says so.");
    }
    egui::Grid::new((id, "account")).num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
        ui.label(if a.role { "Role name" } else { "User name" });
        ui.label(&a.name).on_hover_text("Oracle cannot rename users or roles");
        ui.end_row();
        password_row(ui, "New password", pw, "leave empty to keep it");
        password_row(ui, "Retype password", pw2, "");
        if a.role {
            return;
        }
        ui.label("Default tablespace");
        combo(ui, (id, "ts"), &mut a.default_tablespace, &server.tablespaces, "");
        ui.end_row();
        ui.label("Temporary tablespace");
        combo(ui, (id, "temp"), &mut a.temporary_tablespace, &server.temporary, "");
        ui.end_row();
        ui.label("Profile");
        combo(ui, (id, "profile"), &mut a.profile, &server.profiles, "");
        ui.end_row();
        check_row(ui, "Account locked", &mut a.locked, "");
        check_row(ui, "Password expired", &mut a.expired, "has to be changed at the next sign-in");
    });
    if a.role {
        note(ui, "A role with a password has to be enabled with SET ROLE.");
        return;
    }
    ui.add_space(8.0);
    ui.label(RichText::new("Quotas").strong());
    note(ui, "UNLIMITED or a size such as 100M; empty for none.");
    egui::Grid::new((id, "quotas")).num_columns(2).spacing([12.0, 4.0]).show(ui, |ui| {
        for ts in &server.tablespaces {
            ui.label(ts);
            let mut value = a.quotas.get(ts).cloned().unwrap_or_default();
            if ui.add(egui::TextEdit::singleline(&mut value).hint_text("none")).changed() {
                if value.trim().is_empty() {
                    a.quotas.remove(ts);
                } else {
                    a.quotas.insert(ts.clone(), value);
                }
            }
            ui.end_row();
        }
    });
}

/// One row per name: granted, with admin option, and whether it is a default
/// role of the user.
fn grants(ui: &mut egui::Ui, id: &str, map: &mut BTreeMap<String, Grant>, names: &[String], defaults: bool, filter: &str) {
    egui::Grid::new(id).num_columns(4).spacing([16.0, 4.0]).striped(true).show(ui, |ui| {
        ui.strong("Name");
        ui.strong("Granted");
        ui.strong("Admin").on_hover_text("WITH ADMIN OPTION: may grant it to others");
        if defaults {
            ui.strong("Default").on_hover_text("Enabled when the user connects");
        }
        ui.end_row();
        for name in names.iter().filter(|n| filter.is_empty() || n.to_lowercase().contains(filter)) {
            ui.label(name);
            let held = map.get(name).copied();
            let mut granted = held.is_some();
            if ui.checkbox(&mut granted, "").changed() {
                if granted {
                    map.insert(name.clone(), Grant::default());
                } else {
                    map.remove(name);
                }
            }
            let mut g = held.unwrap_or_default();
            ui.add_enabled_ui(held.is_some(), |ui| {
                ui.checkbox(&mut g.admin, "");
            });
            if defaults {
                ui.add_enabled_ui(held.is_some(), |ui| {
                    ui.checkbox(&mut g.default, "");
                });
            }
            if held.is_some_and(|h| h != g) {
                map.insert(name.clone(), g);
            }
            ui.end_row();
        }
    });
}

impl ServerUsers {
    pub(super) fn oracle_membership(&mut self, ui: &mut egui::Ui, a: &mut Account) {
        ui.add(egui::TextEdit::singleline(&mut self.filter).hint_text("Filter"));
        let filter = self.filter.to_lowercase();
        let names = |role_only: bool| -> Vec<String> {
            let mine = self.lists.oracle.iter().filter(|p| p.name != a.name && (p.role || !role_only));
            mine.map(|p| p.name.clone()).collect()
        };
        let (roles, everyone) = (names(true), names(false));
        ui.add_space(6.0);
        ui.label(RichText::new(format!("Roles granted to {}", a.name)).strong());
        grants(ui, "roles", &mut a.member_of, &roles, !a.role, &filter);
        if a.role {
            ui.add_space(10.0);
            ui.label(RichText::new(format!("{} is granted to", a.name)).strong());
            grants(ui, "members", &mut a.members, &everyone, false, &filter);
        }
    }

    pub(super) fn oracle_clone_form(&self, form: &mut NewForm, a: &Account) {
        form.role = a.role;
        form.tablespace = a.default_tablespace.clone();
        form.temporary = a.temporary_tablespace.clone();
        form.profile = a.profile.clone();
    }

    pub(super) fn oracle_fields(&self, ui: &mut egui::Ui, server: &ora::Server, f: &mut NewForm, clone: bool) {
        let id = self.id;
        if !clone {
            ui.label("Create a");
            ui.horizontal(|ui| {
                ui.radio_value(&mut f.role, false, "User");
                ui.radio_value(&mut f.role, true, "Role");
            });
            ui.end_row();
        }
        ui.label("Name").on_hover_text("Upper case, unless written with capitals");
        ui.text_edit_singleline(&mut f.name);
        ui.end_row();
        password_row(ui, "Password", &mut f.pw, if f.role { "none" } else { "" });
        password_row(ui, "Retype password", &mut f.pw2, "");
        if f.role || clone {
            return;
        }
        check_row(ui, "Login", &mut f.can_login, "grant CREATE SESSION");
        ui.label("Default tablespace");
        combo(ui, (id, "new-ts"), &mut f.tablespace, &server.tablespaces, "(database default)");
        ui.end_row();
        ui.label("Temporary tablespace");
        combo(ui, (id, "new-temp"), &mut f.temporary, &server.temporary, "(database default)");
        ui.end_row();
        ui.label("Profile");
        combo(ui, (id, "new-profile"), &mut f.profile, &server.profiles, "(DEFAULT)");
        ui.end_row();
    }

    /// The account of the Add or Clone dialog, and its statements.
    pub(super) fn oracle_create(
        &self,
        f: &NewForm,
        clone: bool,
        password: Option<&str>,
    ) -> Result<(Vec<sqlvanta_core::users::Stmt>, Who), String> {
        let name = Dialect::Oracle.new_name(f.name.trim());
        if self.lists.oracle.iter().any(|p| p.name == name) {
            return Err(format!("{name} exists already"));
        }
        let mut a = match (self.held.as_ref().map(|h| &h.state), clone) {
            (Some(Edit::Oracle(a)), true) => (**a).clone(),
            (_, true) => return Err("Select what to clone first".into()),
            _ => {
                let mut a = Account {
                    role: f.role,
                    default_tablespace: f.tablespace.clone(),
                    temporary_tablespace: f.temporary.clone(),
                    profile: f.profile.clone(),
                    ..Default::default()
                };
                if !f.role && f.can_login {
                    a.perms.entry(Securable::Server).or_default().insert("CREATE SESSION".into(), State::Grant);
                }
                a
            }
        };
        a.name = name.clone();
        // A copy starts usable, whatever the state of the original.
        (a.locked, a.expired, a.builtin, a.public) = (false, false, false, false);
        let statements = ora::create(&a, password).map_err(|e| e.to_string())?;
        Ok((statements, Who::Role { name, public: false }))
    }

    pub(super) fn open_oracle_delete(&mut self, egui_ctx: &egui::Context, a: &Account) {
        let (session, state) = (self.handle.session.clone(), Box::new(a.clone()));
        self.preparing = crate::runtime::spawn(egui_ctx, async move {
            let mut c = session.conn().await.map_err(|e| e.to_string())?;
            let owned = match state.role {
                true => Vec::new(),
                false => ora::owned(&mut c, &state.name).await.map_err(|e| e.to_string())?,
            };
            Ok(Dialog::DropOracle { state, owned, cascade: false })
        });
    }

    pub(super) fn oracle_delete_body(ui: &mut egui::Ui, state: &Account, owned: &[(String, u64)], cascade: &mut bool) {
        if state.role {
            ui.label("Everyone who holds the role loses what it grants.");
        } else if owned.is_empty() {
            ui.label("It owns nothing.");
        } else {
            ui.colored_label(theme::warning(), format!("{} owns objects, so it cannot just be dropped:", state.name));
            for (kind, n) in owned {
                ui.label(format!("• {n} {}", kind.to_lowercase()));
            }
            ui.add_space(6.0);
            let text = "DROP USER … CASCADE: delete the schema, every object in it and all their data";
            ui.checkbox(cascade, RichText::new(text).color(theme::danger()));
        }
    }

    pub(super) fn oracle_delete_plan(&self, state: &Account, owned: &[(String, u64)], cascade: bool) -> Result<Pending, String> {
        if !owned.is_empty() && !cascade {
            return Err("Tick the box to delete the schema with its objects, or cancel".into());
        }
        let cascade = cascade && !owned.is_empty();
        let statements = ora::drop_principal(state, cascade).map_err(|e| e.to_string())?;
        let kind = if state.role { "role" } else { "user" };
        let warnings = match cascade {
            true => vec![format!("Everything in the schema {} is deleted with its data.", state.name)],
            false => Vec::new(),
        };
        let title = format!("Delete {kind} {}? This cannot be undone.", state.name);
        Ok(delete_pending(title, warnings, statements, if state.role { "Delete role" } else { "Delete user" }, &state.name))
    }

    pub(super) fn oracle_server(&self) -> Option<std::sync::Arc<ora::Server>> {
        match &self.engine {
            Some(Engine::Ora(s)) => Some(s.clone()),
            _ => None,
        }
    }
}
