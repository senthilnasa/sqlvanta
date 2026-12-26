//! Context help, explanations of server errors, the log folder and the check
//! for a newer release.

use crate::i18n::{mark, tr};
use std::path::Path;
use std::time::{Duration, Instant};

use egui::RichText;
use sqlvanta_core::config::Settings;
use sqlvanta_core::msix::StorePackage;
use sqlvanta_core::update::{self, Package, Release};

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
        mark("The server refused the sign-in. Check the user name and password, and that this account may connect from your computer.")
    } else if has(&["is not allowed to connect", "1130", "no pg_hba.conf entry"]) {
        mark("The server does not accept this account from your computer's address. An administrator has to grant it for your host.")
    } else if has(&["the database file does not exist"]) {
        mark("The folder of the SQLite file does not exist. Check the path of the file.")
    } else if has(&["unknown database", "1049"]) || (has(&["database"]) && has(&["does not exist"])) {
        mark("The database named does not exist. Check the Database field of the connection, or leave it empty.")
    } else if has(&["command denied", "1142", "1044", "permission denied", "access denied"]) {
        mark("Your account lacks the privilege for this. Ask an administrator to grant it.")
    } else if has(&["host key for"]) {
        mark("The SSH server shows another key than before. Only continue if you know why it changed.")
    } else if has(&["ssh server", "private key"]) {
        mark("The SSH tunnel could not be opened. Check the SSH host, port, user name and key or password.")
    } else if has(&["certificate", "tls", "ssl"]) {
        mark("The encrypted connection could not be set up. Check the SSL tab: the CA file, the host name and the client certificate.")
    } else if has(&["refused", "timed out", "timeout", "unreachable", "no such host", "failed to lookup", "os error 11001", "2003"]) {
        mark("No server answered. Check that it is running, that host and port are right, and that no firewall blocks them.")
    } else if has(&["connection was lost", "gone away", "2006", "2013", "broken pipe", "reset by peer"]) {
        mark("The connection was cut, often by an idle timeout or a restart of the server. Run the statement again to reconnect.")
    } else if has(&["too many connections", "1040"]) {
        mark("The server has no free connection. Close unused connections or raise max_connections.")
    } else if has(&["syntax", "1064"]) {
        mark("The server could not read the statement. Look just before the place the message quotes.")
    } else if has(&["duplicate entry", "duplicate key", "1062", "unique constraint"]) {
        mark("A row with the same value of a primary or unique key exists already.")
    } else if has(&["foreign key constraint", "1451", "1452"]) {
        mark("A foreign key forbids this: the referenced row is missing, or other rows still point to this one.")
    } else if has(&["doesn't exist", "1146", "no such table", "invalid object name"]) {
        mark("The table or view does not exist. Check the spelling and which database is selected.")
    } else if has(&["unknown column", "1054", "no such column", "invalid column name"]) {
        mark("The column does not exist in the tables of the statement.")
    } else if has(&["lock wait timeout", "1205"]) {
        mark("Another transaction holds the rows. Finish or stop it, then try again.")
    } else if has(&["deadlock", "1213"]) {
        mark("Two transactions blocked each other and the server cancelled this one. Run it again.")
    } else if has(&["read-only", "read only", "1290", "1792"]) {
        mark("The server or this connection is read-only.")
    } else if has(&["data too long", "1406", "out of range", "1264", "incorrect", "1366"]) {
        mark("A value does not fit its column's type or length.")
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
    let dir = &StorePackage::current().map_or_else(|| dir.to_path_buf(), |p| p.outside(dir));
    std::process::Command::new(program).arg(dir).spawn().map(drop).map_err(|e| tr!("Cannot open {path}: {e}", path = dir.display(), e = e))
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
            ui.heading(RichText::new(&self.title).color(theme::danger()));
            ui.add_space(4.0);
            if let Some(why) = explain(&self.error).map(tr) {
                ui.label(why);
                ui.add_space(6.0);
            }
            egui::ScrollArea::vertical().max_height(220.0).show(ui, |ui| {
                ui.add(egui::Label::new(RichText::new(&self.error).monospace()).selectable(true).wrap());
            });
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button(tr("Copy")).clicked() {
                    ui.ctx().copy_text(self.error.clone());
                }
                if ui.button(tr("Open log folder")).on_hover_text(data_dir.join("sqlvanta.log").display().to_string()).clicked() {
                    *open_log = true;
                }
                if ui.button(tr("Close")).clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                    open = false;
                }
            });
        });
        open
    }
}

/// How often a program that stays open looks again.
const CHECK_EVERY: Duration = Duration::from_secs(24 * 60 * 60);

/// The version of this program; scripted tries in debug builds can pretend
/// to be an older one.
fn version() -> String {
    crate::devshot::dev_var("SQLVANTA_DEV_VERSION").unwrap_or_else(|| env!("CARGO_PKG_VERSION").into())
}

/// The Store's own page of updates.
const STORE_UPDATES: &str = "ms-windows-store://downloadsandupdates";

/// Whether this program looks for updates itself, instead of the Store.
pub fn own_updates() -> bool {
    Package::current() != Package::MicrosoftStore
}

/// The check for a newer release and its popup.
#[derive(Default)]
pub struct UpdateCheck {
    task: Task<Result<Option<Release>, String>>,
    /// Asked for from the menu: report "up to date" and failures too.
    manual: bool,
    /// Look without being asked, if the settings allow it.
    pub automatic: bool,
    last: Option<Instant>,
    found: Option<Release>,
}

impl UpdateCheck {
    pub fn start(&mut self, ctx: &egui::Context, manual: bool) {
        if !own_updates() {
            if manual {
                // Not a web address, so not for the browser.
                if let Err(e) = std::process::Command::new("explorer").arg(STORE_UPDATES).spawn() {
                    tracing::warn!("cannot open the Store: {e}");
                }
            }
            return;
        }
        // Asking while the automatic check runs makes its answer visible.
        self.manual |= manual;
        if self.task.is_running() {
            return;
        }
        self.manual = manual;
        self.last = Some(Instant::now());
        self.task = runtime::spawn(ctx, async { update::newer_than(&version()).await.map_err(|e| e.to_string()) });
    }

    /// Start a check when one is due and show its result. True when the
    /// settings changed.
    pub fn show(&mut self, ctx: &egui::Context, settings: &mut Settings, toasts: &mut crate::toast::Toasts) -> bool {
        if self.automatic && settings.check_updates && own_updates() {
            let waited = self.last.map(|t| t.elapsed());
            if waited.is_none_or(|w| w >= CHECK_EVERY) {
                self.start(ctx, false);
            }
            ctx.request_repaint_after(CHECK_EVERY.saturating_sub(waited.unwrap_or_default()));
        }
        match self.task.take() {
            Some(Ok(Some(r))) => {
                if wanted(&r, self.manual, &settings.skipped_version) {
                    self.found = Some(r);
                }
            }
            Some(Ok(None)) if self.manual => toasts.info(tr!("SQLvanta {version} is up to date.", version = version())),
            Some(Err(e)) if self.manual => toasts.warn(tr!("Could not check for updates: {e}", e = e)),
            Some(Err(e)) => tracing::info!("update check failed: {e}"),
            _ => {}
        }
        let Some(r) = &self.found else { return false };
        let package = Package::current();
        let (mut open, mut close, mut changed) = (true, false, false);
        egui::Window::new(tr("Update available"))
            .id(egui::Id::unique("update"))
            .open(&mut open)
            .order(egui::Order::Foreground)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .collapsible(false)
            .resizable(false)
            .show(ctx, |ui| {
                ui.set_width(400.0);
                ui.label(RichText::new(tr!("SQLvanta {version} is available", version = r.version)).size(17.0).strong());
                ui.label(tr!("You have version {version}.", version = version()));
                ui.add_space(6.0);
                ui.label(package.steps());
                ui.label(tr("Your connections and settings are kept."));
                ui.hyperlink_to(tr("What's new in this version"), &r.url);
                ui.add_space(8.0);
                changed |= ui.checkbox(&mut settings.check_updates, tr("Tell me when a newer version is available")).changed();
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    let download = r.download(package);
                    let label = if download.is_some() { tr("Download update") } else { tr("Open release page") };
                    let button = egui::Button::new(RichText::new(label).color(egui::Color32::WHITE)).fill(theme::ACCENT);
                    if ui.add(button).on_hover_text(tr("Opens in your browser")).clicked() {
                        ctx.open_url(egui::OpenUrl::new_tab(download.unwrap_or(&r.url)));
                        close = true;
                    }
                    if ui.button(tr("Later")).clicked() {
                        close = true;
                    }
                    if ui.button(tr("Skip this version")).on_hover_text(tr("Do not show this again until a newer version is out")).clicked()
                    {
                        settings.skipped_version = r.version.clone();
                        changed = true;
                        close = true;
                    }
                });
            });
        if !open || close {
            self.found = None;
        }
        changed
    }
}

/// Whether to show a release: always when asked for, else unless skipped.
fn wanted(r: &Release, manual: bool, skipped: &str) -> bool {
    manual || r.version != skipped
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
    fn a_skipped_version_stays_quiet() {
        let r = Release { version: "2.1.0".into(), url: String::new(), files: Vec::new() };
        assert!(wanted(&r, false, ""));
        assert!(!wanted(&r, false, "2.1.0"));
        // A later release, or asking from the menu, shows it again.
        assert!(wanted(&r, false, "2.0.9"));
        assert!(wanted(&r, true, "2.1.0"));
    }

    #[test]
    fn help_follows_the_screen() {
        assert!(docs_url(true, Some(Icon::NewQuery)).ends_with("#connect"));
        assert!(docs_url(false, Some(Icon::NewQuery)).ends_with("#editor"));
        assert!(docs_url(false, None).ends_with("#connect"));
    }
}
