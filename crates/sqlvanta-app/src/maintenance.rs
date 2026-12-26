//! "Table diagnostics" on PostgreSQL, SQL Server, SQLite and Oracle. (MySQL
//! and MariaDB use [`objects::DiagnosticsDialog`].)

use crate::i18n::tr;
use egui::RichText;
use sqlvanta_core::db::maintenance::{self, Maintenance, Report};
use sqlvanta_core::db::ops::Diagnostic;
use sqlvanta_core::engine::Dialect;

use crate::explorer::ObjCmd;
use crate::objects::{self, checklist, with_conn, Dialog, Out};
use crate::runtime::Task;
use crate::tabs::ServerHandle;
use crate::theme;

/// The entries of the "Table diagnostics" submenu.
pub fn commands(server: Option<&ServerHandle>) -> Vec<ObjCmd> {
    match server.map(|s| s.session.dialect()) {
        None | Some(Dialect::MySql) => Diagnostic::ALL.into_iter().map(ObjCmd::Diagnostics).collect(),
        Some(d) => Maintenance::for_dialect(d).iter().copied().map(ObjCmd::Maintenance).collect(),
    }
}

/// Read-only connections may only run the checks that just read.
pub fn allowed(op: Maintenance, server: &ServerHandle) -> bool {
    Maintenance::for_dialect(server.session.dialect()).contains(&op) && (op.reads_only() || !server.session.profile().read_only)
}

pub struct MaintenanceDialog {
    server: ServerHandle,
    databases: Vec<String>,
    database: String,
    tables: Vec<(String, bool)>,
    tables_task: Task<Result<Vec<String>, String>>,
    /// Tables to tick once the list arrives.
    preselect: Vec<String>,
    op: Option<Maintenance>,
    run: Task<Result<Vec<Report>, String>>,
    reports: Vec<Report>,
    error: Option<String>,
}

impl MaintenanceDialog {
    pub fn new(
        ctx: &egui::Context,
        server: ServerHandle,
        databases: Vec<String>,
        database: String,
        preselect: Vec<String>,
        op: Option<Maintenance>,
    ) -> Self {
        let first = Maintenance::for_dialect(server.session.dialect()).iter().copied().find(|o| allowed(*o, &server));
        let mut d = Self {
            op: op.or(first),
            server,
            databases,
            database,
            tables: Vec::new(),
            tables_task: Task::idle(),
            preselect,
            run: Task::idle(),
            reports: Vec::new(),
            error: None,
        };
        d.load(ctx);
        d
    }

    fn load(&mut self, ctx: &egui::Context) {
        self.tables.clear();
        if self.database.is_empty() {
            return;
        }
        let db = self.database.clone();
        self.tables_task = with_conn(ctx, &self.server, |c| {
            Box::pin(async move { Ok(c.list_objects(&db).await.map_err(|e| e.to_string())?.tables.into_iter().map(|t| t.name).collect()) })
        });
    }

    fn start(&mut self, ctx: &egui::Context, op: Maintenance) {
        let tables: Vec<String> = self.tables.iter().filter(|t| t.1).map(|t| t.0.clone()).collect();
        let (db, read_only) = (self.database.clone(), self.server.session.profile().read_only);
        self.error = None;
        self.reports.clear();
        self.run = with_conn(ctx, &self.server, move |c| {
            Box::pin(async move { maintenance::run(c, op, &db, &tables, read_only).await.map_err(|e| e.to_string()) })
        });
    }
}

impl Dialog for MaintenanceDialog {
    fn ui(&mut self, ctx: &egui::Context, _out: &mut Out) -> bool {
        if let Some(r) = self.tables_task.take() {
            match r {
                Ok(t) => {
                    let all = self.preselect.is_empty();
                    self.tables = t.into_iter().map(|n| (n.clone(), all || self.preselect.contains(&n))).collect();
                }
                Err(e) => self.error = Some(e),
            }
        }
        if let Some(r) = self.run.take() {
            match r {
                Ok(reports) => self.reports = reports,
                Err(e) => self.error = Some(e),
            }
        }
        objects::modal(ctx, "diagnostics", tr("Table diagnostics"), 760.0, |ui| {
            let before = self.database.clone();
            ui.horizontal(|ui| {
                ui.label(tr("Database"));
                egui::ComboBox::from_id_salt("maint-db").width(240.0).selected_text(&self.database).show_ui(ui, |ui| {
                    for d in &self.databases {
                        ui.selectable_value(&mut self.database, d.clone(), d);
                    }
                });
            });
            if before != self.database {
                self.preselect.clear();
                self.reports.clear();
                self.load(ui.ctx());
            }
            ui.columns(2, |cols| {
                checklist(&mut cols[0], "maint-tables", &mut self.tables, 200.0);
                let ui = &mut cols[1];
                for &op in Maintenance::for_dialect(self.server.session.dialect()) {
                    let radio = egui::RadioButton::new(self.op == Some(op), crate::i18n::tr_or(op.label()));
                    let r = ui.add_enabled(allowed(op, &self.server), radio);
                    if r.on_disabled_hover_text(tr("Not available on a read-only connection")).clicked() {
                        self.op = Some(op);
                        self.reports.clear();
                    }
                }
            });
            if let Some(op) = self.op {
                if !op.per_table() {
                    ui.label(tr("Works on the whole database, whichever tables are ticked."));
                }
                if let Some(warning) = op.warning() {
                    ui.label(RichText::new(warning).color(theme::muted(ui)));
                }
            }
            if let Some(e) = &self.error {
                ui.colored_label(theme::danger(), e);
            }
            if !self.reports.is_empty() {
                ui.separator();
                egui::ScrollArea::both().id_salt("maint-reports").max_height(200.0).show(ui, |ui| {
                    egui::Grid::new("maint-grid").striped(true).num_columns(2).spacing([16.0, 4.0]).show(ui, |ui| {
                        ui.strong(tr("Table"));
                        ui.strong(tr("Result"));
                        ui.end_row();
                        for r in &self.reports {
                            ui.label(&r.table);
                            if r.ok {
                                ui.label(&r.text);
                            } else {
                                ui.colored_label(theme::danger(), &r.text);
                            }
                            ui.end_row();
                        }
                    });
                });
            }
            let mut keep = true;
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                let picked = self.tables.iter().any(|t| t.1);
                let ready = self.op.filter(|o| (picked || !o.per_table()) && !self.database.is_empty() && !self.run.is_running());
                if ui.add_enabled(ready.is_some(), egui::Button::new(tr("Go"))).clicked() {
                    if let Some(op) = ready {
                        self.start(ui.ctx(), op);
                    }
                }
                if self.run.is_running() {
                    ui.spinner();
                }
                if ui.button(tr("Close")).clicked() {
                    keep = false;
                }
            });
            keep
        })
    }
}
