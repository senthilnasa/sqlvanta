//! Context help, explanations of server errors, the log folder and the check
//! for a newer release.

use std::path::Path;

use egui::RichText;
use sqlvanta_core::update::{self, Release};

use crate::icons::Icon;
use crate::runtime::{self, Task};
use crate::theme;

pub const DOCS: &str = "https://sqlvanta.senthilnasa.me/docs.html";

/// The documentation page for the screen in front: the connection dialog, or
/// the current tab by its icon.
pub fn docs_url(connecting: bool, tab: Option<Icon>) -> String {
    let anchor = match tab {
        _ if connecting => "connect",
        Some(Icon::NewQuery) => "editor",
        Some(Icon::Table | Icon::View) => "data",
        Some(Icon::TableAdd | Icon::TableEdit) => "schema",
        Some(Icon::Diagram) => "er-diagram",
        Some(Icon::Builder) => "query-builder",
        Some(_) => "admin",
        None => "connect",
    };
    format!("{DOCS}#{anchor}")
}

/// A short explanation of common errors, matched on the server's message.
pub fn explain(error: &str) -> Option<&'static str> {
    let e = error.to_ascii_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|n| e.contains(n));
    Some(if has(&["access denied for user", "password authentication failed", "login failed for user", "(1045)", "error 1045"]) {
        "The server refused the sign-in. Check the user name and password, and that this account may connect from your computer."
    } else if has(&["is not allowed to connect", "1130", "no pg_hba.conf entry"]) {
        "The server does not accept this account from your computer's address. An administrator has to grant it for your host."
    } else if has(&["the database file does not exist"]) {
        "The folder of the SQLite file does not exist. Check the path of the file."
    } else if has(&["unknown database", "1049"]) || (has(&["database"]) && has(&["does not exist"])) {
        "The database named does not exist. Check the Database field of the connection, or leave it empty."
    } else if has(&["command denied", "1142", "1044", "permission denied", "access denied"]) {
        "Your account lacks the privilege for this. Ask an administrator to grant it."
    } else if has(&["host key for"]) {
        "The SSH server shows another key than before. Only continue if you know why it changed."
    } else if has(&["ssh server", "private key"]) {
        "The SSH tunnel could not be opened. Check the SSH host, port, user name and key or password."
    } else if has(&["certificate", "tls", "ssl"]) {
        "The encrypted connection could not be set up. Check the SSL tab: the CA file, the host name and the client certificate."
    } else if has(&["refused", "timed out", "timeout", "unreachable", "no such host", "failed to lookup", "os error 11001", "2003"]) {
        "No server answered. Check that it is running, that host and port are right, and that no firewall blocks them."
    } else if has(&["connection was lost", "gone away", "2006", "2013", "broken pipe", "reset by peer"]) {
        "The connection was cut, often by an idle timeout or a restart of the server. Run the statement again to reconnect."
    } else if has(&["too many connections", "1040"]) {
        "The server has no free connection. Close unused connections or raise max_connections."
    } else if has(&["syntax", "1064"]) {
        "The server could not read the statement. Look just before the place the message quotes."
    } else if has(&["duplicate entry", "duplicate key", "1062", "unique constraint"]) {
        "A row with the same value of a primary or unique key exists already."
    } else if has(&["foreign key constraint", "1451", "1452"]) {
        "A foreign key forbids this: the referenced row is missing, or other rows still point to this one."
    } else if has(&["doesn't exist", "1146", "no such table", "invalid object name"]) {
        "The table or view does not exist. Check the spelling and which database is selected."
    } else if has(&["unknown column", "1054", "no such column", "invalid column name"]) {
        "The column does not exist in the tables of the statement."
    } else if has(&["lock wait timeout", "1205"]) {
        "Another transaction holds the rows. Finish or stop it, then try again."
    } else if has(&["deadlock", "1213"]) {
        "Two transactions blocked each other and the server cancelled this one. Run it again."
    } else if has(&["read-only", "read only", "1290", "1792"]) {
        "The server or this connection is read-only."
    } else if has(&["data too long", "1406", "out of range", "1264", "incorrect", "1366"]) {
        "A value does not fit its column's type or length."
    } else {
        return None;
    })
}

/// Show a folder in the system's file manager.
pub fn open_folder(dir: &Path) -> Result<(), String> {
    let program = if cfg!(windows) {
        "explorer"
    } else if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    std::process::Command::new(program).arg(dir).spawn().map(drop).map_err(|e| format!("Cannot open {}: {e}", dir.display()))
}

/// The error dialog: what happened, what it usually means, where the log is.
pub struct ErrorDialog {
    pub title: String,
    pub error: String,
}

impl ErrorDialog {
    /// False once closed.
    pub fn show(&self, ctx: &egui::Context, data_dir: &Path, open_log: &mut bool) -> bool {
        let mut open = true;
        egui::Modal::new(egui::Id::unique("error-details")).show(ctx, |ui| {
            ui.set_max_width(520.0);
            ui.heading(RichText::new(&self.title).color(theme::DANGER));
            ui.add_space(4.0);
            if let Some(why) = explain(&self.error) {
                ui.label(why);
                ui.add_space(6.0);
            }
            egui::ScrollArea::vertical().max_height(220.0).show(ui, |ui| {
                ui.add(egui::Label::new(RichText::new(&self.error).monospace()).selectable(true).wrap());
            });
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button("Copy").clicked() {
                    ui.ctx().copy_text(self.error.clone());
                }
                if ui.button("Open log folder").on_hover_text(data_dir.join("sqlvanta.log").display().to_string()).clicked() {
                    *open_log = true;
                }
                if ui.button("Close").clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                    open = false;
                }
            });
        });
        open
    }
}

/// A running or finished release check.
#[derive(Default)]
pub struct UpdateCheck {
    task: Task<Result<Option<Release>, String>>,
    /// Asked for from the menu: report "up to date" and failures too.
    manual: bool,
    pub found: Option<Release>,
}

impl UpdateCheck {
    pub fn start(&mut self, ctx: &egui::Context, manual: bool) {
        if self.task.is_running() {
            return;
        }
        self.manual = manual;
        self.task = runtime::spawn(ctx, async { update::newer_than(env!("CARGO_PKG_VERSION")).await.map_err(|e| e.to_string()) });
    }

    pub fn show(&mut self, ctx: &egui::Context, toasts: &mut crate::toast::Toasts) {
        match self.task.take() {
            Some(Ok(Some(r))) => self.found = Some(r),
            Some(Ok(None)) if self.manual => toasts.info(format!("SQLvanta {} is up to date.", env!("CARGO_PKG_VERSION"))),
            Some(Err(e)) if self.manual => toasts.warn(format!("Could not check for updates: {e}")),
            Some(Err(e)) => tracing::info!("update check failed: {e}"),
            _ => {}
        }
        let Some(r) = self.found.clone() else { return };
        let mut open = true;
        egui::Window::new("Update available").open(&mut open).collapsible(false).resizable(false).show(ctx, |ui| {
            ui.label(format!("SQLvanta {} is available. You have {}.", r.version, env!("CARGO_PKG_VERSION")));
            ui.hyperlink_to("Open the download page", &r.url);
        });
        if !open {
            self.found = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn common_errors_are_explained() {
        assert!(explain("ERROR 28000 (1045): Access denied for user 'a'@'b'").unwrap().contains("sign-in"));
        assert!(explain("cannot connect to h:1: Connection refused (os error 111)").unwrap().contains("No server"));
        assert!(explain("Table 'x.y' doesn't exist").unwrap().contains("does not exist"));
        assert_eq!(explain("something odd"), None);
    }

    #[test]
    fn help_follows_the_screen() {
        assert!(docs_url(true, Some(Icon::NewQuery)).ends_with("#connect"));
        assert!(docs_url(false, Some(Icon::NewQuery)).ends_with("#editor"));
        assert!(docs_url(false, None).ends_with("#connect"));
    }
}
