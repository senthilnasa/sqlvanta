//! Dialogs of the object browser: database, new-object, duplicate, reorder,
//! diagnostics, flush, empty database, export, schema documentation and the
//! schema optimizer. Every server call runs in the background.

use crate::i18n::tr;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use egui::RichText;
use sqlvanta_core::db::admin;
use sqlvanta_core::db::ddl::TableDesign;
use sqlvanta_core::db::meta::{self, ObjectKind};
use sqlvanta_core::db::ops::{self, Diagnostic, DiagnosticRow, DuplicateOptions, EventSchedule};
use sqlvanta_core::db::optimize::{self, Proposal};
use sqlvanta_core::db::scripts;
use sqlvanta_core::engine::{Connection, Dialect};
use sqlvanta_core::io::export::{export_result, ExportFormat, ExportOptions};
use tokio::sync::Mutex;

use crate::explorer::Node;
use crate::runtime::{self, Task};
use crate::tabs::{Action, ServerHandle};
use crate::theme;

/// Background work whose result is reported as a toast, after which the
/// object browser reloads the database in `reload`, if any.
pub struct Job {
    pub task: Task<Result<String, String>>,
    pub reload: Option<String>,
}

/// What a dialog can do to the rest of the application.
pub struct Out<'a> {
    pub actions: &'a mut Vec<Action>,
    pub jobs: &'a mut Vec<Job>,
}

pub trait Dialog {
    /// Draw; `false` closes the dialog.
    fn ui(&mut self, ctx: &egui::Context, out: &mut Out) -> bool;
}

/// Run `f` on a pooled connection in the background.
pub fn with_conn<T, F>(ctx: &egui::Context, s: &ServerHandle, f: F) -> Task<Result<T, String>>
where
    T: Send + 'static,
    F: for<'c> FnOnce(&'c mut Connection) -> futures::BoxFuture<'c, Result<T, String>> + Send + 'static,
{
    let session = s.session.clone();
    runtime::spawn(ctx, async move {
        let mut c = session.conn().await.map_err(|e| e.to_string())?;
        f(&mut c).await
    })
}

/// The boxed future type of [`with_conn`].
pub mod futures {
    pub type BoxFuture<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;
}

/// Run statements one after another on the same connection.
pub async fn run_statements(c: &mut Connection, statements: &[String]) -> Result<(), String> {
    for st in statements {
        let out = c.execute_script(st, &Default::default(), &Default::default(), |_, _| {}).await;
        if let Some(e) = out.into_iter().find_map(|o| o.error) {
            return Err(e);
        }
    }
    Ok(())
}

fn err<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

/// A modal window with a title; returns `false` after Escape.
pub fn modal(ctx: &egui::Context, id: &str, title: &str, width: f32, body: impl FnOnce(&mut egui::Ui) -> bool) -> bool {
    let mut keep = true;
    egui::Modal::new(egui::Id::unique(("object-dialog", id))).show(ctx, |ui| {
        ui.set_width(width.min(ui.ctx().content_rect().width() - 40.0));
        ui.heading(title);
        ui.add_space(6.0);
        keep = body(ui);
    });
    keep && !ctx.input(|i| i.key_pressed(egui::Key::Escape))
}

/// Ticked names with "Select all" / "Unselect all".
pub fn checklist(ui: &mut egui::Ui, id: &str, items: &mut [(String, bool)], height: f32) {
    ui.horizontal(|ui| {
        if ui.button(tr("Select all")).clicked() {
            items.iter_mut().for_each(|i| i.1 = true);
        }
        if ui.button(tr("Unselect all")).clicked() {
            items.iter_mut().for_each(|i| i.1 = false);
        }
        ui.label(
            RichText::new(tr!("{filter} of {count}", filter = items.iter().filter(|i| i.1).count(), count = items.len()))
                .color(theme::muted(ui)),
        );
    });
    egui::ScrollArea::vertical().id_salt(id).max_height(height).auto_shrink([false, true]).show(ui, |ui| {
        for (name, on) in items {
            ui.checkbox(on, name.as_str());
        }
    });
}

fn ticked(items: &[(String, bool)]) -> Vec<String> {
    items.iter().filter(|i| i.1).map(|i| i.0.clone()).collect()
}

fn combo(ui: &mut egui::Ui, id: &str, value: &mut String, none: &str, choices: &[String]) {
    let shown = if value.is_empty() { none.to_string() } else { value.clone() };
    egui::ComboBox::from_id_salt(id).width(240.0).selected_text(shown).show_ui(ui, |ui| {
        ui.selectable_value(value, String::new(), none);
        for c in choices {
            ui.selectable_value(value, c.clone(), c);
        }
    });
}

/// The usual OK / Cancel row: `Some(true)` for OK, `Some(false)` for Cancel.
fn buttons(ui: &mut egui::Ui, ok: &str, enabled: bool) -> Option<bool> {
    let mut r = None;
    ui.add_space(8.0);
    ui.horizontal(|ui| {
        if ui.add_enabled(enabled, egui::Button::new(ok)).clicked() {
            r = Some(true);
        }
        if ui.button(tr("Cancel")).clicked() {
            r = Some(false);
        }
    });
    r
}

// ---------------------------------------------------------------------------
// Create / alter database
// ---------------------------------------------------------------------------

#[derive(Default, Clone)]
struct Charsets {
    /// (charset, default collation)
    charsets: Vec<(String, String)>,
    /// (collation, charset)
    collations: Vec<(String, String)>,
}

pub struct DatabaseDialog {
    server: ServerHandle,
    /// The database being altered; `None` creates one.
    alter: Option<String>,
    name: String,
    charset: String,
    collation: String,
    lists: Charsets,
    task: Task<Result<Charsets, String>>,
    error: Option<String>,
    focus: bool,
}

impl DatabaseDialog {
    pub fn new(ctx: &egui::Context, server: ServerHandle, alter: Option<(String, String, String)>) -> Self {
        let (alter, charset, collation) = match alter {
            Some((name, cs, coll)) => (Some(name), cs, coll),
            None => (None, String::new(), String::new()),
        };
        let task = if server.session.dialect() == Dialect::MySql {
            with_conn(ctx, &server, |c| {
                Box::pin(async move {
                    let m = c.as_mysql().map_err(err)?;
                    Ok(Charsets { charsets: meta::charsets(m).await.map_err(err)?, collations: meta::collations(m).await.map_err(err)? })
                })
            })
        } else {
            Task::idle()
        };
        Self { server, alter, name: String::new(), charset, collation, lists: Charsets::default(), task, error: None, focus: true }
    }

    fn statement(&self) -> Result<String, String> {
        let dialect = self.server.session.dialect();
        let name = self.alter.as_deref().unwrap_or(&self.name);
        if let Some(a) = &self.alter {
            return admin::alter_database_sql(a, &self.charset, &self.collation).map_err(err);
        }
        if dialect == Dialect::MySql {
            return admin::create_database_sql(name, &self.charset, &self.collation).map_err(err);
        }
        sqlvanta_core::sql::ident::validate_ident(name)?;
        let word = if dialect == Dialect::Postgres { "SCHEMA" } else { "DATABASE" };
        Ok(format!("CREATE {word} {}", dialect.quote_ident(name)))
    }
}

impl Dialog for DatabaseDialog {
    fn ui(&mut self, ctx: &egui::Context, out: &mut Out) -> bool {
        if let Some(r) = self.task.take() {
            match r {
                Ok(l) => self.lists = l,
                Err(e) => self.error = Some(e),
            }
        }
        let title = match &self.alter {
            Some(a) => tr!("Alter database {a}", a = a),
            None => tr("Create database").into(),
        };
        let mysql = self.server.session.dialect() == Dialect::MySql;
        let mut done = false;
        let keep = modal(ctx, "database", &title, 420.0, |ui| {
            let mut enter = false;
            egui::Grid::new("database-form").num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
                if self.alter.is_none() {
                    ui.label(tr("Database name"));
                    let r = ui.add(egui::TextEdit::singleline(&mut self.name).desired_width(240.0));
                    if std::mem::take(&mut self.focus) {
                        r.request_focus();
                    }
                    enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    ui.end_row();
                }
                if mysql {
                    ui.label(tr("Character set"));
                    let before = self.charset.clone();
                    let names: Vec<String> = self.lists.charsets.iter().map(|c| c.0.clone()).collect();
                    combo(ui, "db-charset", &mut self.charset, tr("(server default)"), &names);
                    if before != self.charset {
                        self.collation = self.lists.charsets.iter().find(|c| c.0 == self.charset).map(|c| c.1.clone()).unwrap_or_default();
                    }
                    ui.end_row();
                    ui.label(tr("Collation"));
                    let names: Vec<String> = self
                        .lists
                        .collations
                        .iter()
                        .filter(|c| self.charset.is_empty() || c.1 == self.charset)
                        .map(|c| c.0.clone())
                        .collect();
                    combo(ui, "db-collation", &mut self.collation, tr("(server default)"), &names);
                    ui.end_row();
                }
            });
            if self.alter.is_some() {
                ui.label(RichText::new(tr("Only tables created from now on use the new defaults.")).color(theme::muted(ui)));
            }
            if let Some(e) = &self.error {
                ui.colored_label(theme::danger(), e);
            }
            let ok = if self.alter.is_some() { tr("Alter") } else { tr("Create") };
            let choice = buttons(ui, ok, true);
            if choice == Some(true) || enter {
                match self.statement() {
                    Ok(sql) => {
                        let name = self.alter.clone().unwrap_or_else(|| self.name.clone());
                        let success = format!("{} {name}", if self.alter.is_some() { tr("Altered") } else { tr("Created") });
                        let server = self.server.id;
                        out.actions.push(Action::RunSql { server, database: None, statements: vec![sql], success, refresh: true });
                        if self.alter.is_none() {
                            // The new database becomes the selected one.
                            out.actions.push(Action::Reveal { server, node: Node::Database(name) });
                        }
                        done = true;
                    }
                    Err(e) => self.error = Some(e),
                }
            }
            choice != Some(false)
        });
        keep && !done
    }
}

// ---------------------------------------------------------------------------
// New view / routine / trigger / event
// ---------------------------------------------------------------------------

pub struct NewObjectDialog {
    server: ServerHandle,
    database: String,
    kind: ObjectKind,
    name: String,
    tables: Vec<String>,
    table: String,
    time: String,
    event: String,
    schedule: EventSchedule,
    error: Option<String>,
    focus: bool,
}

impl NewObjectDialog {
    pub fn new(server: ServerHandle, database: String, kind: ObjectKind, tables: Vec<String>, table: Option<String>) -> Self {
        let table = table.or_else(|| tables.first().cloned()).unwrap_or_default();
        let time = scripts::trigger_times(server.session.dialect())[0].into();
        Self {
            server,
            database,
            kind,
            name: String::new(),
            tables,
            table,
            time,
            event: "INSERT".into(),
            schedule: EventSchedule::default(),
            error: None,
            focus: true,
        }
    }

    fn template(&self) -> Result<String, String> {
        sqlvanta_core::sql::ident::validate_ident(&self.name)?;
        let (db, name) = (self.database.as_str(), self.name.as_str());
        match self.kind {
            ObjectKind::Event => ops::event_template(db, name, &self.schedule).map_err(err),
            ObjectKind::Table => Err(tr("Tables are made in the table designer").into()),
            kind => {
                let object = scripts::NewObject { kind, db, name, table: &self.table, time: &self.time, event: &self.event };
                scripts::new_object_script(self.server.session.dialect(), &object).map_err(err)
            }
        }
    }

    fn form(&mut self, ui: &mut egui::Ui) -> bool {
        let times = scripts::trigger_times(self.server.session.dialect());
        let mut enter = false;
        egui::Grid::new("new-object").num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
            ui.label(tr("Name"));
            let r = ui.add(egui::TextEdit::singleline(&mut self.name).desired_width(240.0));
            if std::mem::take(&mut self.focus) {
                r.request_focus();
            }
            enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            ui.end_row();
            if self.kind == ObjectKind::Trigger {
                ui.label(tr("Table"));
                egui::ComboBox::from_id_salt("trigger-table").width(240.0).selected_text(&self.table).show_ui(ui, |ui| {
                    for t in &self.tables {
                        ui.selectable_value(&mut self.table, t.clone(), t);
                    }
                });
                ui.end_row();
                for (label, value, choices) in
                    [(tr("Time"), &mut self.time, &times[..]), (tr("Event"), &mut self.event, &ops::TRIGGER_EVENTS[..])]
                {
                    ui.label(label);
                    ui.horizontal(|ui| {
                        for c in choices {
                            ui.radio_value(value, c.to_string(), *c);
                        }
                    });
                    ui.end_row();
                }
            }
            if self.kind == ObjectKind::Event {
                let s = &mut self.schedule;
                ui.label(tr("Runs"));
                ui.horizontal(|ui| {
                    ui.radio_value(&mut s.once, true, tr("Once"));
                    ui.radio_value(&mut s.once, false, tr("Repeating"));
                });
                ui.end_row();
                let hint = "YYYY-MM-DD HH:MM:SS";
                if s.once {
                    ui.label(tr("At"));
                    ui.add(egui::TextEdit::singleline(&mut s.starts).desired_width(240.0).hint_text(tr("in one minute")));
                    ui.end_row();
                } else {
                    ui.label(tr("Every"));
                    ui.horizontal(|ui| {
                        ui.add(egui::DragValue::new(&mut s.every).range(1..=100_000));
                        egui::ComboBox::from_id_salt("event-unit").selected_text(&s.unit).show_ui(ui, |ui| {
                            for u in ops::INTERVAL_UNITS {
                                ui.selectable_value(&mut s.unit, u.to_string(), u);
                            }
                        });
                    });
                    ui.end_row();
                    ui.label(tr("Starts"));
                    ui.add(egui::TextEdit::singleline(&mut s.starts).desired_width(240.0).hint_text(tr("now")));
                    ui.end_row();
                    ui.label(tr("Ends"));
                    ui.add(egui::TextEdit::singleline(&mut s.ends).desired_width(240.0).hint_text(tr!("never ({hint})", hint = hint)));
                    ui.end_row();
                }
            }
        });
        enter
    }
}

impl Dialog for NewObjectDialog {
    fn ui(&mut self, ctx: &egui::Context, out: &mut Out) -> bool {
        let title = tr!("Create {kind}", kind = crate::i18n::tr_or(&self.kind.keyword().to_lowercase()));
        let mut done = false;
        let keep = modal(ctx, "new-object", &title, 400.0, |ui| {
            let enter = self.form(ui);
            if let Some(e) = &self.error {
                ui.colored_label(theme::danger(), e);
            }
            let choice = buttons(ui, tr("Create"), true);
            if choice == Some(true) || enter {
                match self.template() {
                    Ok(sql) => {
                        out.actions.push(Action::OpenQuery { server: self.server.id, database: Some(self.database.clone()), sql });
                        done = true;
                    }
                    Err(e) => self.error = Some(e),
                }
            }
            choice != Some(false)
        });
        keep && !done
    }
}

// ---------------------------------------------------------------------------
// Duplicate table
// ---------------------------------------------------------------------------

/// (column names, index names)
type Names = (Vec<String>, Vec<String>);

pub struct DuplicateDialog {
    server: ServerHandle,
    database: String,
    table: String,
    name: String,
    data: bool,
    triggers: bool,
    columns: Vec<(String, bool)>,
    indexes: Vec<(String, bool)>,
    task: Task<Result<Names, String>>,
    error: Option<String>,
}

impl DuplicateDialog {
    pub fn new(ctx: &egui::Context, server: ServerHandle, database: String, table: String) -> Self {
        let (d, t) = (database.clone(), table.clone());
        let task = with_conn(ctx, &server, |c| {
            Box::pin(async move {
                let columns = c.columns(&d, &t).await.map_err(err)?.into_iter().map(|c| c.name).collect();
                let indexes = c.indexes(&d, &t).await.map_err(err)?.into_iter().map(|i| i.name).collect();
                Ok((columns, indexes))
            })
        });
        let name = format!("{table}_copy");
        Self { server, database, table, name, data: true, triggers: true, columns: Vec::new(), indexes: Vec::new(), task, error: None }
    }

    fn start(&mut self, ctx: &egui::Context, jobs: &mut Vec<Job>) -> Result<(), String> {
        sqlvanta_core::sql::ident::validate_ident(&self.name)?;
        let all = |v: &[(String, bool)]| v.iter().all(|i| i.1);
        let dialect = self.server.session.dialect();
        let (db, from, to, data) = (self.database.clone(), self.table.clone(), self.name.clone(), self.data);
        let success = tr!("Duplicated {from} to {to}", from = from, to = to);
        let reload = Some(db.clone());
        let task = if dialect == Dialect::MySql {
            let o = DuplicateOptions {
                columns: (!all(&self.columns)).then(|| ticked(&self.columns)),
                indexes: (!all(&self.indexes)).then(|| ticked(&self.indexes)),
                triggers: self.triggers,
                data,
            };
            if o.columns.as_ref().is_some_and(Vec::is_empty) {
                return Err(tr("Choose at least one column").into());
            }
            with_conn(ctx, &self.server, |c| {
                Box::pin(async move {
                    let m = c.as_mysql().map_err(err)?;
                    ops::duplicate_table(m, &db, &from, &to, &o).await.map_err(err)?;
                    Ok(success)
                })
            })
        } else {
            let st = ops::duplicate_other_sql(dialect, &db, &from, &to, data).map_err(err)?;
            with_conn(ctx, &self.server, |c| {
                Box::pin(async move {
                    run_statements(c, &st).await?;
                    Ok(success)
                })
            })
        };
        jobs.push(Job { task, reload });
        Ok(())
    }
}

impl Dialog for DuplicateDialog {
    fn ui(&mut self, ctx: &egui::Context, out: &mut Out) -> bool {
        if let Some(r) = self.task.take() {
            match r {
                Ok((c, i)) => {
                    self.columns = c.into_iter().map(|n| (n, true)).collect();
                    self.indexes = i.into_iter().map(|n| (n, true)).collect();
                }
                Err(e) => self.error = Some(e),
            }
        }
        let mysql = self.server.session.dialect() == Dialect::MySql;
        let title = tr!("Duplicate table {table}", table = self.table);
        let mut done = false;
        let keep = modal(ctx, "duplicate", &title, 520.0, |ui| {
            ui.horizontal(|ui| {
                ui.label(tr("New table name"));
                ui.add(egui::TextEdit::singleline(&mut self.name).desired_width(260.0));
            });
            ui.horizontal(|ui| {
                ui.radio_value(&mut self.data, false, tr("Structure only"));
                ui.radio_value(&mut self.data, true, tr("Structure and data"));
            });
            if mysql {
                ui.checkbox(&mut self.triggers, tr("Copy triggers (renamed to <new table>_<trigger>)"));
                ui.columns(2, |cols| {
                    cols[0].strong(tr("Columns"));
                    checklist(&mut cols[0], "dup-columns", &mut self.columns, 220.0);
                    cols[1].strong(tr("Indexes"));
                    checklist(&mut cols[1], "dup-indexes", &mut self.indexes, 220.0);
                });
                ui.label(RichText::new(tr("Foreign keys are not copied.")).color(theme::muted(ui)));
            } else {
                ui.label(
                    RichText::new(tr("Choosing columns, indexes and triggers is available on MySQL and MariaDB.")).color(theme::muted(ui)),
                );
            }
            if let Some(e) = &self.error {
                ui.colored_label(theme::danger(), e);
            }
            let choice = buttons(ui, tr("Duplicate"), !self.task.is_running());
            if choice == Some(true) {
                match self.start(ui.ctx(), out.jobs) {
                    Ok(()) => done = true,
                    Err(e) => self.error = Some(e),
                }
            }
            choice != Some(false)
        });
        keep && !done
    }
}

// ---------------------------------------------------------------------------
// Reorder columns
// ---------------------------------------------------------------------------

pub struct ReorderDialog {
    server: ServerHandle,
    database: String,
    table: String,
    original: Option<TableDesign>,
    order: Vec<String>,
    selected: usize,
    task: Task<Result<TableDesign, String>>,
    error: Option<String>,
}

impl ReorderDialog {
    pub fn new(ctx: &egui::Context, server: ServerHandle, database: String, table: String) -> Self {
        let (d, t) = (database.clone(), table.clone());
        let task = with_conn(ctx, &server, |c| Box::pin(async move { c.table_design(&d, &t).await.map_err(err) }));
        Self { server, database, table, original: None, order: Vec::new(), selected: 0, task, error: None }
    }

    fn reordered(&self) -> Option<TableDesign> {
        let old = self.original.as_ref()?;
        let mut new = old.clone();
        new.columns.sort_by_key(|c| self.order.iter().position(|n| *n == c.name));
        Some(new)
    }
}

impl Dialog for ReorderDialog {
    fn ui(&mut self, ctx: &egui::Context, out: &mut Out) -> bool {
        if let Some(r) = self.task.take() {
            match r {
                Ok(d) => {
                    self.order = d.columns.iter().map(|c| c.name.clone()).collect();
                    self.original = Some(d);
                }
                Err(e) => self.error = Some(e),
            }
        }
        let title = tr!("Reorder columns of {table}", table = self.table);
        let mut done = false;
        let keep = modal(ctx, "reorder", &title, 420.0, |ui| {
            let n = self.order.len();
            ui.horizontal(|ui| {
                let i = self.selected;
                for (label, to) in
                    [(tr("Top"), 0), (tr("Up"), i.saturating_sub(1)), (tr("Down"), i + 1), (tr("Bottom"), n.saturating_sub(1))]
                {
                    if ui.add_enabled(i < n && to < n && to != i, egui::Button::new(label)).clicked() {
                        let name = self.order.remove(i);
                        self.order.insert(to, name);
                        self.selected = to;
                    }
                }
            });
            egui::ScrollArea::vertical().max_height(340.0).auto_shrink([false, true]).show(ui, |ui| {
                for (i, name) in self.order.iter().enumerate() {
                    if ui.selectable_label(i == self.selected, name).clicked() {
                        self.selected = i;
                    }
                }
            });
            if let Some(e) = &self.error {
                ui.colored_label(theme::danger(), e);
            }
            let changed = self.original.as_ref().is_some_and(|o| o.columns.iter().map(|c| &c.name).ne(self.order.iter()));
            let choice = buttons(ui, tr("Reorder"), changed);
            if choice == Some(true) {
                let statements = self.reordered().ok_or_else(|| tr("Not loaded").to_string()).and_then(|new| {
                    let dialect = self.server.session.dialect();
                    // Only MySQL can move a column; other engines say so.
                    if dialect != Dialect::MySql {
                        return Err(tr("Columns can only be reordered on MySQL and MariaDB").to_string());
                    }
                    let old = self.original.as_ref().expect("loaded");
                    sqlvanta_core::db::ddl::alter_table_sql(&self.database, old, &new).map_err(err)
                });
                match statements {
                    Ok(st) => {
                        out.actions.push(Action::RunSql {
                            server: self.server.id,
                            database: Some(self.database.clone()),
                            statements: st,
                            success: tr!("Columns of {table} reordered", table = self.table),
                            refresh: true,
                        });
                        done = true;
                    }
                    Err(e) => self.error = Some(e),
                }
            }
            choice != Some(false)
        });
        keep && !done
    }
}

// ---------------------------------------------------------------------------
// Change table type
// ---------------------------------------------------------------------------

pub struct EngineDialog {
    server: ServerHandle,
    database: String,
    tables: Vec<String>,
    engine: String,
    /// (engines, a chosen table takes part in a foreign key)
    task: Task<Result<(Vec<String>, bool), String>>,
    engines: Vec<String>,
    has_keys: bool,
    error: Option<String>,
}

impl EngineDialog {
    pub fn new(ctx: &egui::Context, server: ServerHandle, database: String, tables: Vec<String>) -> Self {
        let (d, t) = (database.clone(), tables.clone());
        let task = with_conn(ctx, &server, |c| {
            Box::pin(async move {
                let keys = c.all_foreign_keys(&d).await.map_err(err)?;
                let has = keys.iter().any(|f| t.contains(&f.table) || t.contains(&f.ref_table));
                let engines = meta::engines(c.as_mysql().map_err(err)?).await.map_err(err)?;
                Ok((engines, has))
            })
        });
        Self { server, database, tables, engine: String::new(), task, engines: Vec::new(), has_keys: false, error: None }
    }
}

impl Dialog for EngineDialog {
    fn ui(&mut self, ctx: &egui::Context, out: &mut Out) -> bool {
        if let Some(r) = self.task.take() {
            match r {
                Ok((e, k)) => (self.engines, self.has_keys) = (e, k),
                Err(e) => self.error = Some(e),
            }
        }
        let title = tr!("Change table type of {tables}", tables = self.tables.join(", "));
        let mut done = false;
        let keep = modal(ctx, "engine", &title, 420.0, |ui| {
            ui.horizontal(|ui| {
                ui.label(tr("Engine"));
                combo(ui, "new-engine", &mut self.engine, tr("choose…"), &self.engines);
            });
            if self.has_keys && !sqlvanta_core::db::ddl::engine_has_foreign_keys(&self.engine) {
                ui.colored_label(
                    theme::warning(),
                    tr!("{engine} has no foreign keys, and this table takes part in one.", engine = self.engine),
                );
            }
            ui.label(RichText::new(tr("The table is rebuilt. Some settings and data types may not survive.")).color(theme::muted(ui)));
            if let Some(e) = &self.error {
                ui.colored_label(theme::danger(), e);
            }
            let choice = buttons(ui, tr("Change"), !self.engine.is_empty());
            if choice == Some(true) {
                let st: Result<Vec<String>, _> =
                    self.tables.iter().map(|t| ops::change_engine_sql(&self.database, t, &self.engine)).collect();
                match st {
                    Ok(statements) => {
                        out.actions.push(Action::RunSql {
                            server: self.server.id,
                            database: Some(self.database.clone()),
                            statements,
                            success: tr!("Table type changed to {engine}", engine = self.engine),
                            refresh: true,
                        });
                        done = true;
                    }
                    Err(e) => self.error = Some(e.to_string()),
                }
            }
            choice != Some(false)
        });
        keep && !done
    }
}

// ---------------------------------------------------------------------------
// Table diagnostics
// ---------------------------------------------------------------------------

pub struct DiagnosticsDialog {
    server: ServerHandle,
    databases: Vec<String>,
    database: String,
    tables: Vec<(String, bool)>,
    tables_task: Task<Result<Vec<String>, String>>,
    /// Tables to tick once the list arrives.
    preselect: Vec<String>,
    op: Diagnostic,
    options: Vec<&'static str>,
    local: bool,
    run: Task<Result<Vec<DiagnosticRow>, String>>,
    rows: Vec<DiagnosticRow>,
    error: Option<String>,
}

impl DiagnosticsDialog {
    pub fn new(
        ctx: &egui::Context,
        server: ServerHandle,
        databases: Vec<String>,
        database: String,
        preselect: Vec<String>,
        op: Diagnostic,
    ) -> Self {
        let mut d = Self {
            server,
            databases,
            database,
            tables: Vec::new(),
            tables_task: Task::idle(),
            preselect,
            op,
            options: Vec::new(),
            local: false,
            run: Task::idle(),
            rows: Vec::new(),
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
            Box::pin(async move { Ok(c.list_objects(&db).await.map_err(err)?.tables.into_iter().map(|t| t.name).collect()) })
        });
    }
}

impl Dialog for DiagnosticsDialog {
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
                Ok(rows) => self.rows = rows,
                Err(e) => self.error = Some(e),
            }
        }
        modal(ctx, "diagnostics", tr("Table diagnostics"), 760.0, |ui| {
            let before = self.database.clone();
            ui.horizontal(|ui| {
                ui.label(tr("Database"));
                egui::ComboBox::from_id_salt("diag-db").width(240.0).selected_text(&self.database).show_ui(ui, |ui| {
                    for d in &self.databases {
                        ui.selectable_value(&mut self.database, d.clone(), d);
                    }
                });
            });
            if before != self.database {
                self.preselect.clear();
                self.rows.clear();
                self.load(ui.ctx());
            }
            ui.columns(2, |cols| {
                checklist(&mut cols[0], "diag-tables", &mut self.tables, 200.0);
                let ui = &mut cols[1];
                for op in Diagnostic::ALL {
                    if ui.radio_value(&mut self.op, op, crate::i18n::tr_or(op.label())).changed() {
                        self.options.clear();
                    }
                }
                ui.separator();
                for (kw, help) in self.op.options() {
                    let mut on = self.options.contains(kw);
                    if ui.checkbox(&mut on, *kw).on_hover_text(*help).changed() {
                        if on {
                            self.options.push(kw);
                        } else {
                            self.options.retain(|o| o != kw);
                        }
                    }
                }
                if self.op != Diagnostic::Check {
                    ui.checkbox(&mut self.local, tr("LOCAL (do not write to the binary log)"));
                }
            });
            if let Some(e) = &self.error {
                ui.colored_label(theme::danger(), e);
            }
            if !self.rows.is_empty() {
                ui.separator();
                egui::ScrollArea::both().id_salt("diag-rows").max_height(200.0).show(ui, |ui| {
                    egui::Grid::new("diag-grid").striped(true).num_columns(4).spacing([16.0, 4.0]).show(ui, |ui| {
                        for h in [tr("Table"), "Op", "Msg_type", "Msg_text"] {
                            ui.strong(h);
                        }
                        ui.end_row();
                        for r in &self.rows {
                            ui.label(&r.table);
                            ui.label(&r.op);
                            ui.label(&r.kind);
                            ui.label(&r.text);
                            ui.end_row();
                        }
                    });
                });
            }
            let mut keep = true;
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                let tables = ticked(&self.tables);
                let ready = !tables.is_empty() && !self.run.is_running();
                if ui.add_enabled(ready, egui::Button::new(tr("Go"))).clicked() {
                    let sql = self.op.sql(&self.database, &tables, &self.options, self.local);
                    self.error = None;
                    self.rows.clear();
                    self.run = with_conn(ui.ctx(), &self.server, |c| {
                        Box::pin(async move { ops::run_diagnostic(c.as_mysql().map_err(err)?, &sql).await.map_err(err) })
                    });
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

// ---------------------------------------------------------------------------
// Flush
// ---------------------------------------------------------------------------

/// A connection kept while it holds `FLUSH TABLES WITH READ LOCK`.
type Held = Arc<Mutex<Option<Connection>>>;

/// Each flushed item and its error, if it failed.
type Report = Vec<(String, Option<String>)>;

pub struct FlushDialog {
    server: ServerHandle,
    items: Vec<bool>,
    local: bool,
    held: Held,
    locked: bool,
    task: Task<Result<(Report, bool), String>>,
    report: Report,
    error: Option<String>,
}

impl FlushDialog {
    pub fn new(server: ServerHandle) -> Self {
        Self {
            server,
            items: vec![false; ops::FLUSH_ITEMS.len()],
            local: false,
            held: Held::default(),
            locked: false,
            task: Task::idle(),
            report: Vec::new(),
            error: None,
        }
    }

    fn flush(&mut self, ctx: &egui::Context) {
        let chosen: Vec<&'static str> = ops::FLUSH_ITEMS.iter().zip(&self.items).filter(|x| *x.1).map(|x| x.0 .0).collect();
        let (session, held, local) = (self.server.session.clone(), self.held.clone(), self.local);
        self.error = None;
        self.task = runtime::spawn(ctx, async move {
            let mut slot = held.lock().await;
            let mut c = match slot.take() {
                Some(c) => c,
                None => session.dedicated(0).await.map_err(err)?,
            };
            let mut report = Vec::new();
            let mut locked = false;
            for item in chosen {
                let sql = ops::flush_sql(item, local).map_err(err)?;
                let r = run_statements(&mut c, &[sql]).await;
                locked |= item == "TABLES WITH READ LOCK" && r.is_ok();
                report.push((item.to_string(), r.err()));
            }
            *slot = Some(c);
            Ok((report, locked))
        });
    }

    fn unlock(&mut self, ctx: &egui::Context) {
        let held = self.held.clone();
        self.locked = false;
        self.task = runtime::spawn(ctx, async move {
            if let Some(mut c) = held.lock().await.take() {
                run_statements(&mut c, &["UNLOCK TABLES".to_string()]).await?;
            }
            Ok((vec![("UNLOCK TABLES".to_string(), None)], false))
        });
    }
}

impl Dialog for FlushDialog {
    fn ui(&mut self, ctx: &egui::Context, _out: &mut Out) -> bool {
        if let Some(r) = self.task.take() {
            match r {
                Ok((report, locked)) => {
                    self.report = report;
                    self.locked |= locked;
                }
                Err(e) => self.error = Some(e),
            }
        }
        let info = self.server.session.info().clone();
        let keep = modal(ctx, "flush", tr("Flush"), 460.0, |ui| {
            for ((item, help), on) in ops::FLUSH_ITEMS.iter().zip(&mut self.items) {
                let why = ops::flush_unsupported(item, info.flavor, info.major, info.minor);
                let r = ui.add_enabled(why.is_none(), egui::Checkbox::new(on, *item)).on_hover_text(*help);
                if let Some(w) = why {
                    r.on_disabled_hover_text(w);
                }
            }
            ui.separator();
            ui.checkbox(&mut self.local, tr("Do not write to the binary log (LOCAL)"));
            if self.locked {
                ui.colored_label(theme::warning(), tr("All tables are locked for reading until you unlock them or close this dialog."));
            }
            for (item, e) in &self.report {
                match e {
                    None => ui.colored_label(theme::success(), tr!("{item}: done", item = item)),
                    Some(e) => ui.colored_label(theme::danger(), format!("{item}: {e}")),
                };
            }
            if let Some(e) = &self.error {
                ui.colored_label(theme::danger(), e);
            }
            ui.label(RichText::new(tr("FLUSH needs the RELOAD privilege.")).color(theme::muted(ui)));
            let mut keep = true;
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                let ready = self.items.iter().any(|i| *i) && !self.task.is_running();
                if ui.add_enabled(ready, egui::Button::new(tr("Flush"))).clicked() {
                    self.flush(ui.ctx());
                }
                if ui.add_enabled(self.locked && !self.task.is_running(), egui::Button::new(tr("Unlock tables"))).clicked() {
                    self.unlock(ui.ctx());
                }
                if self.task.is_running() {
                    ui.spinner();
                }
                if ui.button(tr("Close")).clicked() {
                    keep = false;
                }
            });
            keep
        });
        if !keep && self.locked {
            self.unlock(ctx);
        }
        keep
    }
}

// ---------------------------------------------------------------------------
// Empty database
// ---------------------------------------------------------------------------

pub struct EmptyDialog {
    server: ServerHandle,
    database: String,
    kinds: Vec<(ObjectKind, Vec<(String, bool)>)>,
}

impl EmptyDialog {
    pub fn new(server: ServerHandle, database: String, objects: Vec<(ObjectKind, Vec<String>)>) -> Self {
        let kinds =
            objects.into_iter().filter(|(_, v)| !v.is_empty()).map(|(k, v)| (k, v.into_iter().map(|n| (n, true)).collect())).collect();
        Self { server, database, kinds }
    }
}

impl Dialog for EmptyDialog {
    fn ui(&mut self, ctx: &egui::Context, out: &mut Out) -> bool {
        let title = tr!("Empty database {database}", database = self.database);
        let mut done = false;
        let keep = modal(ctx, "empty", &title, 460.0, |ui| {
            ui.label(tr("Drop the ticked objects. The database itself is kept. This cannot be undone."));
            ui.horizontal(|ui| {
                for (label, on) in [(tr("Select all"), true), (tr("Unselect all"), false)] {
                    if ui.button(label).clicked() {
                        self.kinds.iter_mut().for_each(|k| k.1.iter_mut().for_each(|i| i.1 = on));
                    }
                }
            });
            egui::ScrollArea::vertical().max_height(340.0).auto_shrink([false, true]).show(ui, |ui| {
                for (kind, items) in &mut self.kinds {
                    let mut all = items.iter().all(|i| i.1);
                    if ui.checkbox(&mut all, RichText::new(crate::i18n::tr_or(kind.plural())).strong()).changed() {
                        items.iter_mut().for_each(|i| i.1 = all);
                    }
                    ui.indent(kind.plural(), |ui| {
                        for (name, on) in items {
                            ui.checkbox(on, name.as_str());
                        }
                    });
                }
                if self.kinds.is_empty() {
                    ui.label(RichText::new(tr("The database has no objects.")).color(theme::muted(ui)));
                }
            });
            let chosen: Vec<(ObjectKind, String)> =
                self.kinds.iter().flat_map(|(k, v)| v.iter().filter(|i| i.1).map(|i| (*k, i.0.clone()))).collect();
            let ok = trn!("Drop {count} object(s)", "Drop {count} object(s)", chosen.len(), count = chosen.len());
            let choice = buttons(ui, &ok, !chosen.is_empty());
            if choice == Some(true) {
                let (db, success) = (self.database.clone(), tr!("Emptied {database}", database = self.database));
                if self.server.session.dialect() == Dialect::MySql {
                    out.actions.push(Action::RunSql {
                        server: self.server.id,
                        database: Some(db.clone()),
                        statements: ops::drop_objects_sql(&db, &chosen),
                        success,
                        refresh: true,
                    });
                } else {
                    let reload = Some(db.clone());
                    let task = with_conn(ui.ctx(), &self.server, |c| {
                        Box::pin(async move {
                            scripts::drop_objects(c, &db, &chosen).await.map_err(err)?;
                            Ok(success)
                        })
                    });
                    out.jobs.push(Job { task, reload });
                }
                done = true;
            }
            choice != Some(false)
        });
        keep && !done
    }
}

// ---------------------------------------------------------------------------
// Export the data of several tables
// ---------------------------------------------------------------------------

pub struct ExportTablesDialog {
    server: ServerHandle,
    database: String,
    tables: Vec<(String, bool)>,
    format: ExportFormat,
    folder: Option<PathBuf>,
}

impl ExportTablesDialog {
    pub fn new(server: ServerHandle, database: String, tables: Vec<String>) -> Self {
        let tables = tables.into_iter().map(|t| (t, true)).collect();
        Self { server, database, tables, format: ExportFormat::Csv, folder: None }
    }
}

/// A table name as a file name.
fn file_name(table: &str, format: ExportFormat) -> String {
    let safe: String = table.chars().map(|c| if "<>:\"/\\|?*".contains(c) || c.is_control() { '_' } else { c }).collect();
    format!("{safe}.{}", format.extension())
}

/// A new file for `table`: one that is there already, or that another table
/// got (ignoring case, for Windows), is kept and a number is added.
fn create_table_file(folder: &Path, used: &mut BTreeSet<String>, table: &str, format: ExportFormat) -> std::io::Result<std::fs::File> {
    let mut name = table.to_string();
    let mut n = 2;
    loop {
        let file = file_name(&name, format);
        if used.insert(file.to_lowercase()) {
            match std::fs::OpenOptions::new().write(true).create_new(true).open(folder.join(&file)) {
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                done => return done,
            }
        }
        name = format!("{table}_{n}");
        n += 1;
    }
}

impl Dialog for ExportTablesDialog {
    fn ui(&mut self, ctx: &egui::Context, out: &mut Out) -> bool {
        let mut done = false;
        let keep = modal(ctx, "export-tables", tr("Export table data"), 460.0, |ui| {
            checklist(ui, "export-list", &mut self.tables, 240.0);
            ui.horizontal(|ui| {
                ui.label(tr("Format"));
                egui::ComboBox::from_id_salt("export-format").selected_text(crate::i18n::tr_or(self.format.label())).show_ui(ui, |ui| {
                    for f in ExportFormat::ALL {
                        ui.selectable_value(&mut self.format, f, crate::i18n::tr_or(f.label()));
                    }
                });
            });
            ui.horizontal(|ui| {
                if ui.button(tr("Choose folder…")).clicked() {
                    self.folder = rfd::FileDialog::new().pick_folder().or(self.folder.take());
                }
                match &self.folder {
                    Some(f) => ui.label(f.display().to_string()),
                    None => ui.label(RichText::new(tr("one file per table")).color(theme::muted(ui))),
                };
            });
            let tables = ticked(&self.tables);
            let choice = buttons(ui, tr("Export"), !tables.is_empty() && self.folder.is_some());
            if choice == Some(true) {
                let folder = self.folder.clone().expect("chosen");
                let (db, format, dialect) = (self.database.clone(), self.format, self.server.session.dialect());
                let task = with_conn(ui.ctx(), &self.server, move |c| {
                    Box::pin(async move {
                        let mut used = BTreeSet::new();
                        for t in &tables {
                            let sql = format!("SELECT * FROM {}", dialect.qualified(&db, t));
                            let mut o = c.execute_script(&sql, &Default::default(), &Default::default(), |_, _| {}).await;
                            let o = o.pop().ok_or(tr("The query returned nothing"))?;
                            if let Some(e) = o.error {
                                return Err(format!("{t}: {e}"));
                            }
                            let rs = o.result_sets.into_iter().next().ok_or(tr("The query returned no result"))?;
                            let options = ExportOptions { sql_table: t.clone(), title: t.clone(), ..ExportOptions::new(format) };
                            let file = create_table_file(&folder, &mut used, t, format).map_err(err)?;
                            let mut file = std::io::BufWriter::new(file);
                            export_result(&rs, &options, &mut file).map_err(err)?;
                        }
                        Ok(trn!(
                            "Exported {count} table(s) to {path}",
                            "Exported {count} table(s) to {path}",
                            tables.len(),
                            count = tables.len(),
                            path = folder.display()
                        ))
                    })
                });
                out.jobs.push(Job { task, reload: None });
                done = true;
            }
            choice != Some(false)
        });
        keep && !done
    }
}

// ---------------------------------------------------------------------------
// HTML schema documentation
// ---------------------------------------------------------------------------

pub struct SchemaDocDialog {
    server: ServerHandle,
    database: String,
    tables: Vec<(String, bool)>,
}

impl SchemaDocDialog {
    pub fn new(server: ServerHandle, database: String, tables: Vec<String>, chosen: &[String]) -> Self {
        let tables = tables.into_iter().map(|t| (t.clone(), chosen.is_empty() || chosen.contains(&t))).collect();
        Self { server, database, tables }
    }
}

impl Dialog for SchemaDocDialog {
    fn ui(&mut self, ctx: &egui::Context, out: &mut Out) -> bool {
        let title = tr!("Create schema for database {database} in HTML", database = self.database);
        let mut done = false;
        let keep = modal(ctx, "schema-doc", &title, 460.0, |ui| {
            checklist(ui, "doc-list", &mut self.tables, 320.0);
            let tables = ticked(&self.tables);
            let choice = buttons(ui, tr("Create…"), !tables.is_empty());
            if choice == Some(true) {
                let name = file_name(&format!("{}_schema", self.database), ExportFormat::Html);
                if let Some(path) = rfd::FileDialog::new().add_filter("HTML", &["html"]).set_file_name(name).save_file() {
                    let db = self.database.clone();
                    let task = with_conn(ui.ctx(), &self.server, |c| {
                        Box::pin(async move {
                            let html = sqlvanta_core::io::schema_doc::schema_html(c, &db, &tables).await.map_err(err)?;
                            std::fs::write(&path, html).map_err(err)?;
                            Ok(tr!("Schema saved to {path}", path = path.display()))
                        })
                    });
                    out.jobs.push(Job { task, reload: None });
                    done = true;
                }
            }
            choice != Some(false)
        });
        keep && !done
    }
}

// ---------------------------------------------------------------------------
// Schema optimizer
// ---------------------------------------------------------------------------

pub struct OptimizerDialog {
    server: ServerHandle,
    database: String,
    table: String,
    task: Task<Result<(TableDesign, Vec<Proposal>), String>>,
    design: Option<TableDesign>,
    proposals: Vec<(Proposal, bool)>,
    error: Option<String>,
}

impl OptimizerDialog {
    pub fn new(ctx: &egui::Context, server: ServerHandle, database: String, table: String) -> Self {
        let (d, t) = (database.clone(), table.clone());
        let task = with_conn(ctx, &server, |c| {
            Box::pin(async move {
                let design = c.table_design(&d, &t).await.map_err(err)?;
                let p = optimize::analyze(c.as_mysql().map_err(err)?, &d, &t).await.map_err(err)?;
                Ok((design, p))
            })
        });
        Self { server, database, table, task, design: None, proposals: Vec::new(), error: None }
    }

    /// `ALTER TABLE` for the ticked proposals.
    fn script(&self) -> Result<String, String> {
        let old = self.design.as_ref().ok_or(tr("Not analysed yet"))?;
        let mut new = old.clone();
        for (p, _) in self.proposals.iter().filter(|p| p.1) {
            if let Some(c) = new.columns.iter_mut().find(|c| c.name == p.column) {
                c.data_type = p.proposed.clone();
                if p.not_null {
                    c.nullable = false;
                    if c.default == sqlvanta_core::db::ddl::DefaultValue::Null {
                        c.default = sqlvanta_core::db::ddl::DefaultValue::None;
                    }
                }
            }
        }
        let st = sqlvanta_core::db::ddl::alter_table_sql(&self.database, old, &new).map_err(err)?;
        Ok(st.iter().map(|s| format!("{s};\n")).collect())
    }
}

impl Dialog for OptimizerDialog {
    fn ui(&mut self, ctx: &egui::Context, out: &mut Out) -> bool {
        if let Some(r) = self.task.take() {
            match r {
                Ok((d, p)) => {
                    self.design = Some(d);
                    self.proposals = p.into_iter().map(|p| (p, false)).collect();
                }
                Err(e) => self.error = Some(e),
            }
        }
        let title = tr!("Schema optimizer: {database}.{table}", database = self.database, table = self.table);
        let mut done = false;
        let keep = modal(ctx, "optimizer", &title, 680.0, |ui| {
            ui.label(tr("Types that fit the data the table holds now. Future rows may need more: decide before you apply."));
            if self.task.is_running() {
                ui.spinner();
            }
            egui::ScrollArea::both().max_height(340.0).auto_shrink([false, true]).show(ui, |ui| {
                egui::Grid::new("optimizer-grid").striped(true).num_columns(5).spacing([16.0, 4.0]).show(ui, |ui| {
                    for h in [tr("Column"), tr("Current type"), tr("Optimal type"), tr("No NULLs"), tr("Distinct values")] {
                        ui.strong(h);
                    }
                    ui.end_row();
                    for (p, on) in &mut self.proposals {
                        let differs = p.proposed != p.current || p.not_null;
                        ui.add_enabled(differs, egui::Checkbox::new(on, p.column.as_str()));
                        ui.label(&p.current);
                        ui.label(if p.proposed == p.current { RichText::new("-") } else { RichText::new(&p.proposed).strong() });
                        ui.label(if p.not_null { tr("NOT NULL possible") } else { "" });
                        ui.label(p.distinct.to_string());
                        ui.end_row();
                    }
                });
            });
            if let Some(e) = &self.error {
                ui.colored_label(theme::danger(), e);
            }
            let choice = buttons(ui, tr("Open ALTER script"), self.proposals.iter().any(|p| p.1));
            if choice == Some(true) {
                match self.script() {
                    Ok(sql) => {
                        out.actions.push(Action::OpenQuery { server: self.server.id, database: Some(self.database.clone()), sql });
                        done = true;
                    }
                    Err(e) => self.error = Some(e),
                }
            }
            choice != Some(false)
        });
        keep && !done
    }
}

// ---------------------------------------------------------------------------
// Object browser colour
// ---------------------------------------------------------------------------

pub struct ColourDialog {
    pub server: ServerHandle,
}

impl Dialog for ColourDialog {
    fn ui(&mut self, ctx: &egui::Context, out: &mut Out) -> bool {
        let mut done = false;
        let keep = modal(ctx, "colour", tr("Object browser colour"), 300.0, |ui| {
            let mut picked = None;
            ui.horizontal(|ui| {
                if ui.selectable_label(self.server.color.is_none(), tr("None")).clicked() {
                    picked = Some(None);
                }
                for c in theme::TAG_COLORS {
                    let (rect, r) = ui.allocate_exact_size(egui::vec2(20.0, 20.0), egui::Sense::click());
                    ui.painter().rect_filled(rect, 4.0, theme::rgb(c));
                    if self.server.color == Some(c) {
                        let stroke = egui::Stroke::new(2.0, ui.visuals().strong_text_color());
                        ui.painter().rect_stroke(rect, 4.0, stroke, egui::StrokeKind::Outside);
                    }
                    if r.clicked() {
                        picked = Some(Some(c));
                    }
                }
            });
            if let Some(color) = picked {
                out.actions.push(Action::SetColor { server: self.server.id, color });
                done = true;
            }
            let mut keep = true;
            ui.add_space(8.0);
            if ui.button(tr("Cancel")).clicked() {
                keep = false;
            }
            keep
        });
        keep && !done
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_names_make_safe_files() {
        assert_eq!(file_name("a/b:c", ExportFormat::Csv), "a_b_c.csv");
    }

    #[test]
    fn exported_tables_replace_no_file() {
        let dir = std::env::temp_dir().join(format!("sv_export_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("orders.csv"), "keep").unwrap();
        let mut used = BTreeSet::new();
        for t in ["Users", "users", "orders"] {
            create_table_file(&dir, &mut used, t, ExportFormat::Csv).unwrap();
        }
        let mut names: Vec<String> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        let kept = std::fs::read_to_string(dir.join("orders.csv")).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(names, ["Users.csv", "orders.csv", "orders_2.csv", "users_2.csv"]);
        assert_eq!(kept, "keep");
    }
}
