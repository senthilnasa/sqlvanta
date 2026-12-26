//! Transactions of a query tab: the menu, running its commands on the tab's own
//! session, and the savepoint dialog.

use crate::i18n::tr;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use egui::{Key, RichText};
use sqlvanta_core::db::ExecOptions;
use sqlvanta_core::engine::Dialect;
use sqlvanta_core::sql::text::words;
use sqlvanta_core::sql::txn::{End, Isolation, StartMode, TxnCommand, TxnState};

use super::QueryTab;
use crate::icons::{menu_item, Icon};
use crate::runtime;
use crate::tabs::{self, AppCtx, Cmd};

/// Outcome of one command of the Transaction menu.
pub(super) struct TxnRun {
    command: TxnCommand,
    sql: String,
    error: Option<String>,
    elapsed: Duration,
}

/// Whether `sql` ends the session (`COMMIT RELEASE`).
pub(super) fn releases(sql: &str) -> bool {
    let w = words(sql);
    let w: Vec<&str> = w.iter().map(String::as_str).filter(|w| *w != ";").collect();
    matches!(w.first(), Some(&("COMMIT" | "ROLLBACK"))) && w.len() > 1 && w.ends_with(&["RELEASE"]) && !w.ends_with(&["NO", "RELEASE"])
}

/// The items of the Transaction menu, for the menu bar, the toolbar and the
/// status bar. `txn` is `None` when the current tab is not a query editor.
pub fn transaction_menu(ui: &mut egui::Ui, txn: Option<&(Dialect, TxnState)>) -> Option<Cmd> {
    let mut picked = None;
    let none = (Dialect::MySql, TxnState::default());
    let (dialect, state) = txn.unwrap_or(&none);
    let on = txn.is_some();
    let mut add = |ui: &mut egui::Ui, enabled: bool, icon: Option<Icon>, label: &str, key: &str, c: TxnCommand| {
        let supported = c.sql(*dialect).is_some() || matches!(c, TxnCommand::Savepoint(_));
        if supported {
            if menu_item(ui, on && enabled, icon, label, key) {
                picked = Some(Cmd::Txn(c));
            }
        } else {
            let why = tr("This database engine has no such statement.");
            ui.add_enabled(false, egui::Button::new(crate::icons::indented(label))).on_disabled_hover_text(why);
        }
    };
    let open = state.open;
    add(ui, !open, Some(Icon::TxnStart), tr("Start transaction"), "", TxnCommand::Start(StartMode::Plain));
    ui.menu_button(crate::icons::indented(tr("Start with…")), |ui| {
        add(ui, !open, None, tr("Consistent snapshot"), "", TxnCommand::Start(StartMode::ConsistentSnapshot));
        add(ui, !open, None, tr("Read only"), "", TxnCommand::Start(StartMode::ReadOnly));
        add(ui, !open, None, tr("Read write"), "", TxnCommand::Start(StartMode::ReadWrite));
    });
    // With autocommit off there is always something to commit.
    let pending = open || !state.autocommit;
    add(ui, pending, Some(Icon::Commit), tr("Commit"), "", TxnCommand::Commit(End::Plain));
    add(ui, pending, Some(Icon::Rollback), tr("Rollback"), "", TxnCommand::Rollback(End::Plain));
    ui.menu_button(crate::icons::indented(tr("Commit with…")), |ui| {
        for (l, e) in [
            (tr("And chain"), End::Chain),
            (tr("And no chain"), End::NoChain),
            (tr("Release"), End::Release),
            (tr("No release"), End::NoRelease),
        ] {
            add(ui, pending, None, l, "", TxnCommand::Commit(e));
        }
    });
    ui.menu_button(crate::icons::indented(tr("Rollback with…")), |ui| {
        for (l, e) in [
            (tr("And chain"), End::Chain),
            (tr("And no chain"), End::NoChain),
            (tr("Release"), End::Release),
            (tr("No release"), End::NoRelease),
        ] {
            add(ui, pending, None, l, "", TxnCommand::Rollback(e));
        }
    });
    ui.separator();
    add(ui, open, None, tr("Create savepoint…"), "", TxnCommand::Savepoint(String::new()));
    let names: Vec<&String> = state.savepoints.iter().rev().collect();
    ui.add_enabled_ui(on && !names.is_empty(), |ui| {
        ui.menu_button(crate::icons::indented(tr("Rollback to savepoint")), |ui| {
            for n in &names {
                add(ui, true, None, n, "", TxnCommand::RollbackTo(n.to_string()));
            }
        });
        ui.menu_button(crate::icons::indented(tr("Release savepoint")), |ui| {
            for n in &names {
                add(ui, true, None, n, "", TxnCommand::ReleaseSavepoint(n.to_string()));
            }
        });
    });
    ui.separator();
    let mut auto = state.autocommit;
    let supported = TxnCommand::Autocommit(false).sql(*dialect).is_some();
    let r = ui
        .add_enabled(on && supported, egui::Checkbox::new(&mut auto, tr("Autocommit")))
        .on_disabled_hover_text(tr("This database engine has no autocommit setting."));
    let toggled = r.changed();
    ui.menu_button(crate::icons::indented(tr("Isolation level")), |ui| {
        for level in Isolation::ALL {
            let c = TxnCommand::Isolation(level);
            let enabled = on && c.sql(*dialect).is_some();
            if ui.add_enabled(enabled, egui::RadioButton::new(state.isolation == Some(level), level.label())).clicked() {
                picked = Some(Cmd::Txn(c));
                ui.close();
            }
        }
    });
    if toggled {
        picked = Some(Cmd::Txn(TxnCommand::Autocommit(auto)));
        ui.close();
    }
    picked
}

impl QueryTab {
    /// Run a command of the Transaction menu on the tab's session.
    pub(super) fn run_txn(&mut self, command: TxnCommand, ctx: &mut AppCtx, egui: &egui::Context) {
        if self.running() || self.txn_task.is_running() {
            ctx.toasts.warn(tr("Wait for the running statement to finish."));
            return;
        }
        if command == TxnCommand::Savepoint(String::new()) {
            self.savepoint = Some(format!("sp{}", self.txn.savepoints.len() + 1));
            return;
        }
        let Some(sql) = command.sql(self.server.session.dialect()) else {
            ctx.toasts.warn(tr("This database engine has no such statement."));
            return;
        };
        let session = self.server.session.clone();
        let (conn, conn_id, db) = (self.conn.clone(), self.conn_id.clone(), self.database.clone());
        let timeout = ctx.settings.query_timeout_secs;
        let read_only = session.profile().read_only;
        let release = matches!(command, TxnCommand::Commit(End::Release) | TxnCommand::Rollback(End::Release));
        self.txn_task = runtime::spawn(egui, async move {
            let started = Instant::now();
            let mut guard = conn.lock().await;
            let error = async {
                if guard.is_none() {
                    let mut c = session.dedicated(timeout).await.map_err(|e| e.to_string())?;
                    if let Some(d) = &db {
                        let _ = c.use_database(d).await;
                    }
                    conn_id.store(c.id(), Ordering::SeqCst);
                    *guard = Some(c);
                }
                let opts = ExecOptions { row_limit: 0, stop_on_error: true, read_only };
                let out = guard.as_mut().unwrap().execute_script(&sql, &opts, &Default::default(), |_, _| {}).await;
                out.into_iter().find_map(|o| o.error).map_or(Ok(()), Err)
            }
            .await
            .err();
            // The server has closed a released session.
            if release && error.is_none() {
                *guard = None;
            }
            TxnRun { command, sql, error, elapsed: started.elapsed() }
        });
    }

    /// Take over the result of [`Self::run_txn`].
    pub(super) fn finish_txn(&mut self, run: TxnRun, ctx: &mut AppCtx) {
        let dialect = self.server.session.dialect();
        let database = self.database.clone().unwrap_or_default();
        tabs::log_sql(&self.server.name, &database, &run.sql, run.error.is_none(), run.elapsed);
        self.stateful = true;
        self.txn.apply(&run.sql, dialect, run.error.as_deref());
        if let Some(e) = run.error {
            if e.contains("connection was lost") || e.contains("Not connected") {
                self.session_lost(tr("The connection was lost"));
            }
            ctx.toasts.error(e);
            return;
        }
        if releases(&run.sql) {
            self.session_lost(tr("Disconnected by RELEASE; the next statement connects again"));
        }
        let done = match run.command {
            TxnCommand::Autocommit(true) => tr("Autocommit is on").to_string(),
            TxnCommand::Autocommit(false) => tr("Autocommit is off").to_string(),
            TxnCommand::Isolation(l) => tr!("Isolation level: {l}", l = l.label()),
            TxnCommand::Start(_) => tr("Transaction started").to_string(),
            TxnCommand::Commit(_) => tr("Committed").to_string(),
            TxnCommand::Rollback(_) => tr("Rolled back").to_string(),
            TxnCommand::Savepoint(n) => tr!("Savepoint {n} created", n = n),
            TxnCommand::ReleaseSavepoint(n) => tr!("Savepoint {n} released", n = n),
            TxnCommand::RollbackTo(n) => tr!("Rolled back to {n}", n = n),
        };
        ctx.toasts.success(done);
    }

    /// The session is gone: forget its state and note it in the history.
    pub(super) fn session_lost(&mut self, why: &str) {
        let open = if self.txn.open { tr("; the open transaction was rolled back") } else { "" };
        let database = self.database.clone().unwrap_or_default();
        tabs::log_note(&self.server.name, &database, &format!("{why}{open}"));
        self.txn.reset();
        self.stateful = false;
    }

    pub(super) fn savepoint_ui(&mut self, ctx: &mut AppCtx, egui: &egui::Context) {
        let Some(mut name) = self.savepoint.take() else { return };
        let mut done = None;
        egui::Modal::new(egui::Id::unique(self.id).with("savepoint")).show(egui, |ui| {
            ui.heading(tr("Create savepoint"));
            ui.label(tr("Name"));
            let r = ui.text_edit_singleline(&mut name);
            if !r.has_focus() && !r.lost_focus() {
                r.request_focus();
            }
            ui.label(RichText::new(tr("An existing savepoint of the same name is replaced.")).small());
            ui.horizontal(|ui| {
                if ui.button(tr("Create")).clicked() || ui.input(|i| i.key_pressed(Key::Enter)) {
                    done = Some(true);
                }
                if ui.button(tr("Cancel")).clicked() || ui.input(|i| i.key_pressed(Key::Escape)) {
                    done = Some(false);
                }
            });
        });
        match done {
            Some(true) if !name.trim().is_empty() => self.run_txn(TxnCommand::Savepoint(name.trim().to_string()), ctx, egui),
            Some(false) => {}
            _ => self.savepoint = Some(name),
        }
    }
}

/// An open transaction must not outlive its tab. SQLite sessions share one
/// connection, so dropping the handle alone would leave it open.
impl Drop for QueryTab {
    fn drop(&mut self) {
        if !self.txn.open && self.txn.autocommit {
            return;
        }
        let conn = self.conn.clone();
        runtime::detach(async move {
            if let Some(c) = conn.lock().await.as_mut() {
                c.execute_script("ROLLBACK", &Default::default(), &Default::default(), |_, _| {}).await;
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_ends_the_session() {
        assert!(releases("COMMIT RELEASE"));
        assert!(releases("rollback and no chain release;"));
        assert!(!releases("COMMIT NO RELEASE"));
        assert!(!releases("COMMIT"));
        assert!(!releases("RELEASE SAVEPOINT a"));
    }
}
