//! Creating, editing and dropping real foreign keys from the diagram. The
//! statements are shown before they run.

use crate::i18n::tr;
use sqlvanta_core::db::ddl::{ForeignKeyDef, FK_ACTIONS};

use super::super::ServerHandle;
use crate::runtime::{self, Task};
use crate::theme;

pub struct RelDialog {
    server: ServerHandle,
    database: String,
    table: String,
    fk: ForeignKeyDef,
    /// The key being changed or dropped, as the diagram knows it.
    existing: Option<ForeignKeyDef>,
    drop: bool,
    sql: Option<Vec<String>>,
    plan: Task<Result<Vec<String>, String>>,
    run: Task<Result<(), String>>,
    error: Option<String>,
}

/// What the dialog did this frame.
pub enum Outcome {
    Open,
    Closed,
    Changed,
}

impl RelDialog {
    pub fn create(server: ServerHandle, database: String, table: String, mut fk: ForeignKeyDef) -> Self {
        fk.name = format!("fk_{table}_{}", fk.columns.join("_")).chars().take(60).collect();
        fk.on_delete = "RESTRICT".into();
        fk.on_update = "RESTRICT".into();
        if server.session.dialect() == sqlvanta_core::engine::Dialect::SqlServer {
            fk.on_delete = "NO ACTION".into();
            fk.on_update = "NO ACTION".into();
        }
        Self::new(server, database, table, fk, None, false)
    }

    pub fn edit(server: ServerHandle, database: String, table: String, fk: ForeignKeyDef) -> Self {
        Self::new(server, database, table, fk.clone(), Some(fk), false)
    }

    pub fn drop_key(egui: &egui::Context, server: ServerHandle, database: String, table: String, fk: ForeignKeyDef) -> Self {
        let mut d = Self::new(server, database, table, fk.clone(), Some(fk), true);
        d.plan(egui);
        d
    }

    fn new(server: ServerHandle, database: String, table: String, fk: ForeignKeyDef, existing: Option<ForeignKeyDef>, drop: bool) -> Self {
        Self { server, database, table, fk, existing, drop, sql: None, plan: Task::idle(), run: Task::idle(), error: None }
    }

    /// Work out the statements from the table as it is now.
    fn plan(&mut self, egui: &egui::Context) {
        let session = self.server.session.clone();
        let (db, table) = (self.database.clone(), self.table.clone());
        let (fk, existing, drop) = (self.fk.clone(), self.existing.clone(), self.drop);
        self.error = None;
        self.plan = runtime::spawn(egui, async move {
            let mut conn = session.conn().await.map_err(|e| e.to_string())?;
            let old = conn.table_design(&db, &table).await.map_err(|e| e.to_string())?;
            let mut new = old.clone();
            if let Some(x) = &existing {
                let at = new
                    .foreign_keys
                    .iter()
                    .position(|f| f.name == x.name && f.columns == x.columns)
                    .or_else(|| new.foreign_keys.iter().position(|f| f.columns == x.columns && f.ref_table == x.ref_table))
                    .ok_or(tr("The foreign key no longer exists. Refresh the diagram."))?;
                let original = new.foreign_keys.remove(at).original_name;
                if !drop {
                    new.foreign_keys.push(ForeignKeyDef { original_name: original, ..fk.clone() });
                }
            } else {
                new.foreign_keys.push(fk);
            }
            conn.design_sql(&db, Some(&old), &new).map_err(|e| e.to_string())
        });
    }

    pub fn show(&mut self, egui: &egui::Context, id: egui::Id) -> Outcome {
        if let Some(r) = self.plan.take() {
            match r {
                Ok(sql) if sql.is_empty() => self.error = Some(tr("Nothing to change").into()),
                Ok(sql) => self.sql = Some(sql),
                Err(e) => self.error = Some(e),
            }
        }
        if let Some(r) = self.run.take() {
            match r {
                Ok(()) => return Outcome::Changed,
                Err(e) => self.error = Some(e),
            }
        }
        let read_only = self.server.session.profile().read_only;
        let mut outcome = Outcome::Open;
        egui::Modal::new(id).show(egui, |ui| {
            ui.set_width(520.0);
            ui.heading(match (self.drop, &self.existing) {
                (true, _) => tr("Drop relationship"),
                (false, Some(_)) => tr("Edit relationship"),
                (false, None) => tr("Create foreign key"),
            });
            let target = if self.fk.ref_schema.is_empty() {
                self.fk.ref_table.clone()
            } else {
                format!("{}.{}", self.fk.ref_schema, self.fk.ref_table)
            };
            ui.label(format!(
                "{}.{} ({})  ➡  {target} ({})",
                self.database,
                self.table,
                self.fk.columns.join(", "),
                self.fk.ref_columns.join(", ")
            ));
            ui.add_space(6.0);
            if let Some(sql) = &self.sql {
                ui.label(tr("The following SQL will be executed:"));
                let text = sql.iter().map(|s| format!("{s};")).collect::<Vec<_>>().join("\n");
                egui::ScrollArea::vertical().max_height(260.0).show(ui, |ui| {
                    ui.add(egui::TextEdit::multiline(&mut text.as_str()).font(egui::TextStyle::Monospace).desired_width(f32::INFINITY));
                });
            } else if !self.drop {
                egui::Grid::new(id.with("fields")).num_columns(2).show(ui, |ui| {
                    ui.label(tr("Name"));
                    ui.text_edit_singleline(&mut self.fk.name);
                    ui.end_row();
                    for (label, value) in [(tr("On delete"), &mut self.fk.on_delete), (tr("On update"), &mut self.fk.on_update)] {
                        ui.label(label);
                        egui::ComboBox::from_id_salt(id.with(label)).selected_text(value.clone()).show_ui(ui, |ui| {
                            for a in FK_ACTIONS {
                                ui.selectable_value(value, a.to_string(), a);
                            }
                        });
                        ui.end_row();
                    }
                });
            }
            if let Some(e) = &self.error {
                ui.colored_label(theme::danger(), e);
            }
            if read_only {
                ui.colored_label(theme::warning(), tr("Read-only connection: nothing can be changed."));
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if self.plan.is_running() || self.run.is_running() {
                    ui.spinner();
                } else if let Some(sql) = self.sql.clone() {
                    let label =
                        if self.drop { egui::RichText::new(tr("Drop")).color(theme::danger()) } else { egui::RichText::new(tr("Run")) };
                    if ui.add_enabled(!read_only, egui::Button::new(label)).clicked() {
                        let session = self.server.session.clone();
                        self.error = None;
                        self.run = runtime::spawn(ui.ctx(), async move {
                            let mut conn = session.conn().await.map_err(|e| e.to_string())?;
                            conn.apply_ddl(&sql).await.map_err(|e| e.to_string())
                        });
                    }
                    if !self.drop && ui.button(tr("Back")).clicked() {
                        self.sql = None;
                    }
                } else if !self.drop && ui.button(tr("Show SQL…")).clicked() {
                    self.plan(ui.ctx());
                }
                if ui.button(tr("Cancel")).clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                    outcome = Outcome::Closed;
                }
            });
        });
        outcome
    }
}
