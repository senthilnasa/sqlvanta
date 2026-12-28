//! User manager: one tab, with a MySQL / MariaDB screen and one for
//! PostgreSQL roles and SQL Server logins that look and work alike.

mod common;
mod mysql;
mod server;

use crate::i18n::tr;
use sqlvanta_core::engine::Dialect;
use uuid::Uuid;

use super::{AppCtx, Cmd, ServerHandle, TabView};
use crate::explorer::ObjCmd;
use crate::icons::Icon;

fn intent_id() -> egui::Id {
    egui::Id::unique("user-manager-intent")
}

/// Ask the user manager to open on "add user", "edit user" or "privileges".
pub fn request(ctx: &egui::Context, what: ObjCmd) {
    ctx.data_mut(|d| d.insert_temp(intent_id(), what));
}

fn take_intent(ctx: &egui::Context) -> Option<ObjCmd> {
    ctx.data_mut(|d| {
        let i = d.get_temp::<ObjCmd>(intent_id());
        d.remove::<ObjCmd>(intent_id());
        i
    })
}

enum Screen {
    MySql(Box<mysql::MySqlUsers>),
    Server(Box<server::ServerUsers>),
}

pub struct UsersTab {
    handle: ServerHandle,
    screen: Screen,
}

impl UsersTab {
    pub fn new(handle: ServerHandle) -> Self {
        let screen = match handle.session.dialect() {
            Dialect::Postgres | Dialect::SqlServer | Dialect::Oracle => Screen::Server(Box::new(server::ServerUsers::new(handle.clone()))),
            _ => Screen::MySql(Box::new(mysql::MySqlUsers::new(handle.clone()))),
        };
        Self { handle, screen }
    }
}

impl TabView for UsersTab {
    fn title(&self) -> String {
        tr!("Users · {name}", name = self.handle.name)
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
        match &self.screen {
            Screen::MySql(s) => s.changed(),
            Screen::Server(s) => s.changed(),
        }
    }
    fn command(&mut self, cmd: &Cmd, _ctx: &mut AppCtx, egui: &egui::Context) -> bool {
        match (cmd, &mut self.screen) {
            (Cmd::Save, Screen::MySql(s)) => s.save(),
            (Cmd::Save, Screen::Server(s)) => s.save(),
            (Cmd::RefreshData, Screen::MySql(s)) => s.reload(egui),
            (Cmd::RefreshData, Screen::Server(s)) => s.reload(egui),
            _ => return false,
        }
        true
    }

    fn ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        if !self.handle.session.capabilities().users {
            ui.add_space(20.0);
            ui.label(tr("SQLite has no user accounts."));
            return;
        }
        match &mut self.screen {
            Screen::MySql(s) => s.ui(ui, ctx),
            Screen::Server(s) => s.ui(ui, ctx),
        }
    }
}
