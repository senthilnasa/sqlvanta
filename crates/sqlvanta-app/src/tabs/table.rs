//! Table data: paged browser with server-side filters, sorting and inline
//! editing, plus structure and DDL pages. Used as its own tab and as the
//! "Table Data" pane under the editor.

use crate::i18n::tr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use egui::RichText;
use sqlvanta_core::db::data::{BrowseRequest, RowChange};
use sqlvanta_core::db::meta::{ColumnInfo, ForeignKeyInfo, IndexInfo, ObjectKind};
use sqlvanta_core::db::ResultSet;
use sqlvanta_core::engine::Dialect;
use uuid::Uuid;

use super::{Action, AppCtx, Cmd, ServerHandle, TabStatus, TabView};
use crate::export::{ExportJob, ExportSource};
use crate::icons::Icon;
use crate::runtime::{self, Task};
use crate::theme;
use crate::widgets::data::{self, DataAct, DataOpts, DataView, Paging, ViewMode};
use crate::widgets::{grid, prefs};

#[derive(PartialEq, Clone, Copy)]
enum View {
    Data,
    Structure,
    Ddl,
}

struct Structure {
    columns: Vec<ColumnInfo>,
    indexes: Vec<IndexInfo>,
    fks: Vec<ForeignKeyInfo>,
    referenced_by: Vec<ForeignKeyInfo>,
}

struct Loaded {
    rs: Arc<ResultSet>,
    total: u64,
    keys: Vec<String>,
}

pub struct TableTab {
    id: Uuid,
    server: ServerHandle,
    pub database: String,
    pub table: String,
    is_view: bool,
    /// Drawn inside a query tab: no structure pages.
    embedded: bool,
    view: View,
    req: BrowseRequest,
    limit: bool,
    page: Option<Loaded>,
    page_task: Task<Result<sqlvanta_core::db::data::Page, String>>,
    elapsed: Option<std::time::Duration>,
    started: std::time::Instant,
    /// Server id of the connection loading the rows, for Stop.
    loading: Arc<AtomicU64>,
    error: Option<String>,
    pub data: DataView,
    save_task: Task<Result<String, String>>,
    structure: Option<Result<Structure, String>>,
    structure_task: Task<Result<Structure, String>>,
    ddl: Option<Result<String, String>>,
    ddl_task: Task<Result<String, String>>,
    preview: Option<String>,
    /// Row to select once the data arrives: (column, value) pairs and the
    /// column to put the cursor in.
    focus: Option<(Vec<(String, sqlvanta_core::db::Cell)>, String)>,
}

impl TableTab {
    pub fn new(server: ServerHandle, database: String, table: String, is_view: bool, page_size: usize) -> Self {
        let mut data = DataView::default();
        data.stoppable = true;
        data.session = Some(server.session.clone());
        data.target = Some((database.clone(), table.clone()));
        let key = limit_key(&server, &database, &table);
        let (limit, rows) = prefs::get(|p| p.limits.get(&key).copied()).unwrap_or((true, page_size as u64));
        Self {
            id: Uuid::new_v4(),
            req: BrowseRequest { db: database.clone(), table: table.clone(), limit: rows, ..Default::default() },
            limit,
            loading: Default::default(),
            server,
            database,
            table,
            is_view,
            embedded: false,
            view: View::Data,
            page: None,
            page_task: Task::idle(),
            elapsed: None,
            started: std::time::Instant::now(),
            error: None,
            data,
            save_task: Task::idle(),
            structure: None,
            structure_task: Task::idle(),
            ddl: None,
            ddl_task: Task::idle(),
            preview: None,
            focus: None,
        }
    }

    /// Show the rows matching `raw_where` with one of them selected (used by
    /// the data search).
    pub fn searched(mut self, raw_where: String, row: Vec<(String, sqlvanta_core::db::Cell)>, column: String, limit: u64) -> Self {
        self.req.raw_where = raw_where;
        self.req.limit = limit;
        self.focus = Some((row, column));
        self
    }

    fn apply_focus(&mut self) {
        let Some((row, column)) = self.focus.take() else { return };
        let Some(p) = &self.page else { return };
        let row: Vec<(usize, &sqlvanta_core::db::Cell)> = row.iter().filter_map(|(c, v)| Some((p.rs.column_index(c)?, v))).collect();
        let found = p.rs.rows.iter().position(|r| row.iter().all(|(i, v)| r.get(*i).map(|c| c.display()) == Some(v.display())));
        if let Some(r) = found {
            self.data.grid.selected = Some((r, p.rs.column_index(&column).unwrap_or(0)));
            self.data.grid.select_row(r);
        }
    }

    /// Whether rows are loaded page by page (the preference).
    pub fn paged(mut self, on: bool) -> Self {
        self.limit = on;
        self
    }

    pub fn embedded(mut self) -> Self {
        self.embedded = true;
        self
    }

    fn load(&mut self, ctx: &egui::Context) {
        let session = self.server.session.clone();
        let mut req = self.req.clone();
        if !self.limit {
            req.limit = 0;
            req.offset = 0;
        }
        self.started = std::time::Instant::now();
        let loading = self.loading.clone();
        loading.store(0, Ordering::SeqCst);
        self.page_task = runtime::spawn(ctx, async move {
            let mut c = session.conn().await.map_err(|e| e.to_string())?;
            loading.store(c.id(), Ordering::SeqCst);
            c.browse(&req).await.map_err(|e| e.to_string())
        });
    }

    /// Stop loading: cancel the query on the server and keep what is shown.
    fn stop(&mut self) {
        let id = self.loading.load(Ordering::SeqCst);
        if id != 0 {
            let session = self.server.session.clone();
            runtime::handle().spawn(async move { session.cancel(id).await });
        }
        self.page_task = Task::idle();
        self.data.save_failed();
        if self.page.is_none() {
            self.error = Some(tr("Loading was stopped.").into());
        }
    }

    fn load_structure(&mut self, ctx: &egui::Context) {
        let session = self.server.session.clone();
        let (db, t) = (self.database.clone(), self.table.clone());
        self.structure_task = runtime::spawn(ctx, async move {
            let mut c = session.conn().await.map_err(|e| e.to_string())?;
            let columns = c.columns(&db, &t).await.map_err(|e| e.to_string())?;
            let indexes = c.indexes(&db, &t).await.unwrap_or_default();
            let fks = c.foreign_keys(&db, &t).await.unwrap_or_default();
            let referenced_by = c.all_foreign_keys(&db).await.unwrap_or_default().into_iter().filter(|f| f.ref_table == t).collect();
            Ok(Structure { columns, indexes, fks, referenced_by })
        });
    }

    fn load_ddl(&mut self, ctx: &egui::Context) {
        let session = self.server.session.clone();
        let (db, t, kind) = (self.database.clone(), self.table.clone(), if self.is_view { ObjectKind::View } else { ObjectKind::Table });
        self.ddl_task = runtime::spawn(ctx, async move {
            let mut c = session.conn().await.map_err(|e| e.to_string())?;
            c.show_create(kind, &db, &t).await.map_err(|e| e.to_string())
        });
    }

    /// Pending edits keyed by the primary key, or by the whole row without one.
    fn changes(&self) -> (Vec<RowChange>, bool) {
        let Some(p) = &self.page else { return (Vec::new(), false) };
        let names: Vec<Option<String>> = p.rs.columns.iter().map(|c| Some(c.name.clone())).collect();
        let whole = p.keys.is_empty();
        (data::build_changes(&p.rs, &self.data.edits, &names, &p.keys, whole), whole)
    }

    fn save(&mut self, ctx: &egui::Context) {
        let (changes, whole_row) = self.changes();
        if changes.is_empty() || self.save_task.is_running() {
            return;
        }
        self.data.saving(!whole_row);
        let session = self.server.session.clone();
        let (db, t, server) = (self.database.clone(), self.table.clone(), self.server.name.clone());
        self.save_task = runtime::spawn(ctx, async move {
            let mut c = session.conn().await.map_err(|e| e.to_string())?;
            let started = std::time::Instant::now();
            let sql = c.preview_changes(&db, &t, &changes, whole_row, &[]);
            let r = c.apply_changes(&db, &t, &changes, whole_row).await;
            crate::tabs::log_sql(&server, &db, &sql, r.is_ok(), started.elapsed());
            let r = r.map_err(|e| e.to_string())?;
            Ok(tr!(
                "Saved: {inserted} inserted, {updated} updated, {deleted} deleted",
                inserted = r.inserted,
                updated = r.updated,
                deleted = r.deleted
            ))
        });
    }

    fn poll(&mut self, ctx: &mut AppCtx, egui: &egui::Context) {
        if self.page.is_none() && !self.page_task.is_running() && self.error.is_none() {
            self.load(egui);
        }
        if let Some(r) = self.page_task.take() {
            self.elapsed = Some(self.started.elapsed());
            match r {
                // Typing went on after a save: fetched again when done.
                Ok(_) if self.data.stale && !self.data.idle() => {}
                Ok(p) => {
                    self.page = Some(Loaded { rs: Arc::new(p.result), total: p.total, keys: p.key_columns });
                    self.error = None;
                    self.data.reset();
                    self.apply_focus();
                }
                Err(e) => {
                    self.data.save_failed();
                    self.error = Some(e);
                }
            }
        }
        if let Some(r) = self.save_task.take() {
            match r {
                Ok(msg) => {
                    ctx.toasts.success(msg);
                    if !self.page.as_mut().is_some_and(|p| self.data.saved(Arc::make_mut(&mut p.rs))) {
                        self.data.edits.clear();
                    }
                }
                Err(e) => {
                    self.data.save_failed();
                    ctx.toasts.error(e);
                }
            }
        }
        if self.data.stale && self.data.idle() && !self.page_task.is_running() && !self.save_task.is_running() {
            self.load(egui);
        }
        if let Some(s) = self.structure_task.take() {
            self.structure = Some(s);
        }
        if let Some(d) = self.ddl_task.take() {
            self.ddl = Some(d);
        }
    }

    fn preview_sql(&mut self) {
        let (changes, whole) = self.changes();
        let Some(p) = &self.page else { return };
        let numeric: Vec<String> = p.rs.columns.iter().filter(|c| c.numeric).map(|c| c.name.clone()).collect();
        let (db, t, s) = (self.database.clone(), self.table.clone(), self.server.session.clone());
        self.preview = Some(runtime::handle().block_on(async move {
            match s.conn().await {
                Ok(c) => c.preview_changes(&db, &t, &changes, whole, &numeric),
                Err(e) => format!("-- {}", sqlvanta_core::sql::comment_text(&e.to_string())),
            }
        }));
    }

    fn export(&self, ctx: &mut AppCtx) {
        let mut req = self.req.clone();
        req.limit = 0;
        req.offset = 0;
        ctx.push(Action::Export(Box::new(ExportJob::new(
            ExportSource::Table { session: self.server.session.clone(), req },
            self.page.as_ref().map(|p| p.rs.clone()),
            &self.table,
            self.server.session.dialect(),
        ))));
    }

    fn act(&mut self, a: DataAct, ctx: &mut AppCtx, egui: &egui::Context) {
        // Loading new rows would throw away pending edits.
        let reload = matches!(a, DataAct::Refresh | DataAct::Page(_) | DataAct::Filters(_) | DataAct::Sort(_));
        if reload && self.data.dirty() {
            ctx.toasts.warn(tr("Save or cancel your changes first."));
            return;
        }
        match a {
            DataAct::Save => self.save(egui),
            DataAct::PreviewSql => self.preview_sql(),
            DataAct::ExportAll => self.export(ctx),
            DataAct::PickSource(_) => {}
            DataAct::Stop => self.stop(),
            DataAct::Refresh => self.load(egui),
            DataAct::Page(p) => {
                self.limit = p.limit;
                self.req.offset = p.first;
                self.req.limit = p.rows;
                let key = limit_key(&self.server, &self.database, &self.table);
                prefs::update(|x| {
                    x.limits.insert(key, (p.limit, p.rows));
                });
                self.load(egui);
            }
            DataAct::Filters(f) => {
                self.req.filters = f;
                self.req.offset = 0;
                self.load(egui);
            }
            DataAct::Sort(s) => {
                self.req.order_by = s;
                self.load(egui);
            }
            DataAct::Notice(Ok(m)) => ctx.toasts.success(m),
            DataAct::Notice(Err(e)) => ctx.toasts.error(e),
        }
    }

    fn data_ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        let egui = ui.ctx().clone();
        let ro = self.is_view || self.server.session.profile().read_only;
        if let Some(e) = &self.error {
            ui.colored_label(theme::danger(), e);
        }
        let Some(p) = &self.page else {
            if self.page_task.is_running() {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(tr("Loading…"));
                    if ui.button(tr("Stop")).clicked() {
                        self.stop();
                    }
                });
            } else if ui.button(tr("Load again")).clicked() {
                self.error = None;
            }
            return;
        };
        let rs = p.rs.clone();
        let editable: Vec<bool> = rs.columns.iter().map(|_| !ro).collect();
        let (order, filters) = (self.req.order_by.clone(), self.req.filters.clone());
        let opts = DataOpts {
            paging_off: None,
            locked: None,
            id: egui::Id::unique(self.id).with("data"),
            font_size: ctx.settings.font_size,
            editable: &editable,
            sources: &[],
            source: None,
            server: Some((&order, &filters)),
            paging: Some(Paging { limit: self.limit, first: self.req.offset, rows: self.req.limit.max(1) }),
            total: Some(p.total),
            busy: self.page_task.is_running() || self.save_task.is_running(),
        };
        let dialect = self.server.session.dialect();
        let nokey = p.keys.is_empty() && !ro;
        let footer = 22.0;
        let rect = ui.available_rect_before_wrap();
        let mut body = ui.new_child(egui::UiBuilder::new().max_rect(rect.with_max_y(rect.bottom() - footer)));
        body.set_clip_rect(rect.with_max_y(rect.bottom() - footer).intersect(ui.clip_rect()));
        let acts = self.data.ui(&mut body, &rs, &opts, &mut |ui, g| copy_menu(ui, &rs, g, dialect));
        for a in acts {
            self.act(a, ctx, &egui);
        }
        let total = self.page.as_ref().map(|p| p.total).unwrap_or(0);
        let mut text =
            tr!("Database: {database}    Table: {table}    Rows: {total}", database = self.database, table = self.table, total = total);
        if nokey {
            text.push_str(tr("    No primary key: rows are matched by all their values"));
        }
        footer_strip(ui, rect.with_min_y(rect.bottom() - footer), &text);
        ui.advance_cursor_after_rect(rect);

        if let Some(text) = self.preview.clone() {
            let mut open = true;
            egui::Window::new(tr("Pending changes (SQL)"))
                .id(egui::Id::unique(self.id).with("preview"))
                .open(&mut open)
                .default_size([600.0, 300.0])
                .show(ui.ctx(), |ui| {
                    if ui.button(tr("Copy")).clicked() {
                        ui.ctx().copy_text(text.clone());
                    }
                    egui::ScrollArea::both().show(ui, |ui| {
                        ui.add(egui::Label::new(RichText::new(&text).monospace()).selectable(true));
                    });
                });
            if !open {
                self.preview = None;
            }
        }
    }

    fn structure_ui(&mut self, ui: &mut egui::Ui) {
        match &self.structure {
            None => {
                ui.spinner();
            }
            Some(Err(e)) => {
                ui.colored_label(theme::danger(), e);
            }
            Some(Ok(s)) => {
                egui::ScrollArea::both().auto_shrink([false, false]).show(ui, |ui| {
                    ui.heading(tr("Columns"));
                    egui::Grid::new((self.id, "cols")).striped(true).num_columns(7).show(ui, |ui| {
                        for h in [tr("Name"), tr("Type"), tr("Null"), tr("Key"), tr("Default"), tr("Extra"), tr("Comment")] {
                            ui.label(RichText::new(h).strong());
                        }
                        ui.end_row();
                        for c in &s.columns {
                            ui.label(RichText::new(&c.name).monospace());
                            ui.label(&c.column_type);
                            ui.label(if c.nullable { "YES" } else { "NO" });
                            ui.label(&c.key);
                            ui.label(c.default.clone().unwrap_or_else(|| "—".into()));
                            ui.label(&c.extra);
                            ui.label(&c.comment);
                            ui.end_row();
                        }
                    });
                    ui.add_space(8.0);
                    ui.heading(tr("Indexes"));
                    if s.indexes.is_empty() {
                        ui.label(RichText::new(tr("No indexes")).color(theme::muted(ui)));
                    }
                    for i in &s.indexes {
                        let cols: Vec<String> = i
                            .columns
                            .iter()
                            .map(|c| match c.sub_part {
                                Some(n) => format!("{}({n})", c.name),
                                None => c.name.clone(),
                            })
                            .collect();
                        ui.label(format!(
                            "{} {} [{}] ({})",
                            if i.is_primary() {
                                "🔑"
                            } else if i.unique {
                                "♦"
                            } else {
                                "☆"
                            },
                            i.name,
                            i.index_type,
                            cols.join(", ")
                        ));
                    }
                    ui.add_space(8.0);
                    ui.heading(tr("Foreign keys"));
                    if s.fks.is_empty() {
                        ui.label(RichText::new(tr("None")).color(theme::muted(ui)));
                    }
                    for f in &s.fks {
                        ui.label(tr!(
                            "{name}: ({columns}) ➡ {ref_schema}.{ref_table} ({ref_columns})  ON DELETE {on_delete} ON UPDATE {on_update}",
                            name = f.name,
                            columns = f.columns.join(", "),
                            ref_schema = f.ref_schema,
                            ref_table = f.ref_table,
                            ref_columns = f.ref_columns.join(", "),
                            on_delete = f.on_delete,
                            on_update = f.on_update
                        ));
                    }
                    ui.add_space(8.0);
                    ui.heading(tr("Referenced by"));
                    if s.referenced_by.is_empty() {
                        ui.label(RichText::new(tr("No other table references this one")).color(theme::muted(ui)));
                    }
                    for f in &s.referenced_by {
                        ui.label(tr!("{table}.({columns}) via {name}", table = f.table, columns = f.columns.join(", "), name = f.name));
                    }
                });
            }
        }
    }
}

/// Where the row limit of a table is remembered.
fn limit_key(server: &ServerHandle, database: &str, table: &str) -> String {
    format!("{}|{database}|{table}", server.session.profile().id)
}

/// Coloured line under a result, as in "Database: x  Table: y".
pub fn footer_strip(ui: &egui::Ui, rect: egui::Rect, text: &str) {
    ui.painter().rect_filled(rect, 0.0, theme::strip(ui.visuals().dark_mode));
    let font = egui::TextStyle::Small.resolve(ui.style());
    let line: String = text.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(400).collect();
    let line = if text.contains("    ") { text.to_string() } else { line };
    ui.painter().with_clip_rect(rect).text(
        rect.left_center() + egui::vec2(8.0, 0.0),
        egui::Align2::LEFT_CENTER,
        line,
        font,
        egui::Color32::WHITE,
    );
}

/// The toolbar's "Copy" menu.
pub fn copy_menu(ui: &mut egui::Ui, rs: &ResultSet, g: &grid::GridState, dialect: Dialect) {
    use crate::export::{render, Format};
    let selected = g.targets();
    let picked: Vec<usize> = g.order().iter().copied().filter(|r| selected.contains(r)).collect();
    for (label, rows) in [(tr("All rows"), g.order().to_vec()), (tr("Selected rows"), picked)] {
        ui.add_enabled_ui(!rows.is_empty(), |ui| {
            ui.menu_button(label, |ui| {
                for f in Format::ALL {
                    if ui.button(f.label()).clicked() {
                        ui.close();
                        let sub = ResultSet {
                            columns: rs.columns.clone(),
                            rows: rows.iter().filter_map(|r| rs.rows.get(*r).cloned()).collect(),
                            truncated: false,
                            total_rows: rows.len() as u64,
                        };
                        let name = rs.columns.iter().map(|c| &c.org_table).find(|t| !t.is_empty()).cloned();
                        ui.ctx().copy_text(render(&sub, f, name.as_deref().unwrap_or("result"), dialect));
                    }
                }
            });
        });
    }
}

impl TabView for TableTab {
    fn title(&self) -> String {
        if self.data.dirty() {
            format!("{} •", self.table)
        } else {
            self.table.clone()
        }
    }
    fn tip(&self) -> String {
        format!("{}.{}", self.database, self.table)
    }
    fn icon(&self) -> Icon {
        if self.is_view {
            Icon::View
        } else {
            Icon::Table
        }
    }
    fn server(&self) -> Option<Uuid> {
        Some(self.server.id)
    }
    fn dirty(&self) -> bool {
        self.data.dirty()
    }
    fn key(&self) -> Option<String> {
        Some(format!("table:{}:{}:{}", self.server.id, self.database, self.table))
    }
    fn database(&self) -> Option<String> {
        Some(self.database.clone())
    }
    fn status(&self) -> TabStatus {
        TabStatus {
            message: if self.page_task.is_running() { tr("Loading…").into() } else { String::new() },
            total: self.elapsed,
            rows: self.page.as_ref().map(|p| p.rs.rows.len() as u64),
            ..Default::default()
        }
    }

    fn command(&mut self, cmd: &Cmd, ctx: &mut AppCtx, egui: &egui::Context) -> bool {
        match cmd {
            Cmd::Save => self.save(egui),
            Cmd::RefreshData => self.act(DataAct::Refresh, ctx, egui),
            Cmd::ExportResult => self.export(ctx),
            Cmd::Find => self.data.find(false),
            Cmd::FindNext => self.data.find(true),
            Cmd::NextView => self.data.mode = next_view(self.data.mode),
            Cmd::ShowChart => self.data.mode = toggle_chart(self.data.mode),
            Cmd::ShowTable { database, table, .. } if *database == self.database && *table == self.table => {}
            _ => return false,
        }
        true
    }

    fn ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        let egui = ui.ctx().clone();
        self.poll(ctx, &egui);
        if self.embedded {
            self.data_ui(ui, ctx);
            return;
        }
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.view, View::Data, tr("Data"));
            if ui.selectable_value(&mut self.view, View::Structure, tr("Structure")).clicked() && self.structure.is_none() {
                self.load_structure(&egui);
            }
            if ui.selectable_value(&mut self.view, View::Ddl, "DDL").clicked() && self.ddl.is_none() {
                self.load_ddl(&egui);
            }
        });
        match self.view {
            View::Data => self.data_ui(ui, ctx),
            View::Structure => self.structure_ui(ui),
            View::Ddl => match &self.ddl {
                None => {
                    ui.spinner();
                }
                Some(Err(e)) => {
                    ui.colored_label(theme::danger(), e);
                }
                Some(Ok(d)) => {
                    let d = d.clone();
                    ui.horizontal(|ui| {
                        if ui.button(tr("Copy")).clicked() {
                            ui.ctx().copy_text(d.clone());
                        }
                        if ui.button(tr("Open in editor")).clicked() {
                            ctx.push(Action::OpenQuery { server: self.server.id, database: Some(self.database.clone()), sql: d.clone() });
                        }
                    });
                    egui::ScrollArea::both().auto_shrink([false, false]).show(ui, |ui| {
                        let font = egui::FontId::monospace(ctx.settings.font_size);
                        let job = crate::widgets::highlight::layout(&d, font, &theme::syntax(ctx.dark));
                        ui.add(egui::Label::new(job).selectable(true));
                    });
                }
            },
        }
    }
}

pub fn next_view(m: ViewMode) -> ViewMode {
    match m {
        ViewMode::Grid => ViewMode::Form,
        ViewMode::Form => ViewMode::Text,
        ViewMode::Text => ViewMode::Chart,
        ViewMode::Chart => ViewMode::Grid,
    }
}

/// The chart shortcut goes to the chart and back.
pub fn toggle_chart(m: ViewMode) -> ViewMode {
    if m == ViewMode::Chart {
        ViewMode::Grid
    } else {
        ViewMode::Chart
    }
}
