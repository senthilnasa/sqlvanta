//! Table / view tab: paged data browser with filters and inline editing,
//! plus structure (columns, indexes, foreign keys), DDL and information.

use egui::RichText;
use sqlvanta_core::db::data::{BrowseRequest, Filter, FilterOp, Page, RowChange};
use sqlvanta_core::db::meta::{ColumnInfo, ForeignKeyInfo, IndexInfo, ObjectKind};
use sqlvanta_core::db::Cell;
use uuid::Uuid;

use super::{Action, AppCtx, ServerHandle, TabView};
use crate::runtime::{self, Task};
use crate::theme;
use crate::widgets::grid::{self, GridEdits, GridOptions, GridState};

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

pub struct TableTab {
    id: Uuid,
    server: ServerHandle,
    pub database: String,
    pub table: String,
    is_view: bool,
    view: View,
    req: BrowseRequest,
    page: Option<Page>,
    page_task: Task<Result<Page, String>>,
    error: Option<String>,
    grid: GridState,
    edits: GridEdits,
    save_task: Task<Result<String, String>>,
    structure: Option<Result<Structure, String>>,
    structure_task: Task<Result<Structure, String>>,
    ddl: Option<Result<String, String>>,
    ddl_task: Task<Result<String, String>>,
    filter_draft: Vec<Filter>,
    where_draft: String,
    preview: Option<String>,
}

impl TableTab {
    pub fn new(server: ServerHandle, database: String, table: String, is_view: bool, page_size: usize) -> Self {
        Self {
            id: Uuid::new_v4(),
            req: BrowseRequest {
                db: database.clone(),
                table: table.clone(),
                limit: page_size as u64,
                ..Default::default()
            },
            server,
            database,
            table,
            is_view,
            view: View::Data,
            page: None,
            page_task: Task::idle(),
            error: None,
            grid: GridState::default(),
            edits: GridEdits::default(),
            save_task: Task::idle(),
            structure: None,
            structure_task: Task::idle(),
            ddl: None,
            ddl_task: Task::idle(),
            filter_draft: Vec::new(),
            where_draft: String::new(),
            preview: None,
        }
    }

    fn load(&mut self, ctx: &egui::Context) {
        let session = self.server.session.clone();
        let req = self.req.clone();
        self.page_task = runtime::spawn(ctx, async move {
            let mut c = session.conn().await.map_err(|e| e.to_string())?;
            c.browse(&req).await.map_err(|e| e.to_string())
        });
    }

    fn load_structure(&mut self, ctx: &egui::Context) {
        let session = self.server.session.clone();
        let (db, t) = (self.database.clone(), self.table.clone());
        self.structure_task = runtime::spawn(ctx, async move {
            let mut c = session.conn().await.map_err(|e| e.to_string())?;
            let columns = c.columns(&db, &t).await.map_err(|e| e.to_string())?;
            let indexes = c.indexes(&db, &t).await.unwrap_or_default();
            let fks = c.foreign_keys(&db, &t).await.unwrap_or_default();
            let referenced_by = c
                .all_foreign_keys(&db)
                .await
                .unwrap_or_default()
                .into_iter()
                .filter(|f| f.ref_table == t)
                .collect();
            Ok(Structure {
                columns,
                indexes,
                fks,
                referenced_by,
            })
        });
    }

    fn load_ddl(&mut self, ctx: &egui::Context) {
        let session = self.server.session.clone();
        let (db, t, kind) = (
            self.database.clone(),
            self.table.clone(),
            if self.is_view { ObjectKind::View } else { ObjectKind::Table },
        );
        self.ddl_task = runtime::spawn(ctx, async move {
            let mut c = session.conn().await.map_err(|e| e.to_string())?;
            c.show_create(kind, &db, &t).await.map_err(|e| e.to_string())
        });
    }

    /// Turn grid edits into row changes keyed by the primary key (or the
    /// whole original row when the table has none).
    fn build_changes(&self) -> Option<(Vec<RowChange>, bool)> {
        let page = self.page.as_ref()?;
        let rs = &page.result;
        let names: Vec<String> = rs.columns.iter().map(|c| c.name.clone()).collect();
        let whole_row = page.key_columns.is_empty();
        let key_of = |r: usize| -> Vec<(String, Cell)> {
            if whole_row {
                names.iter().cloned().zip(rs.rows[r].iter().cloned()).collect()
            } else {
                page.key_columns
                    .iter()
                    .filter_map(|k| names.iter().position(|n| n == k).map(|i| (k.clone(), rs.rows[r][i].clone())))
                    .collect()
            }
        };
        let mut changes = Vec::new();
        let mut rows: Vec<usize> = self.edits.changed.keys().map(|(r, _)| *r).collect();
        rows.sort();
        rows.dedup();
        for r in rows {
            if self.edits.deleted.contains(&r) {
                continue;
            }
            let set: Vec<(String, Cell)> = self
                .edits
                .changed
                .iter()
                .filter(|((rr, _), _)| *rr == r)
                .map(|((_, c), v)| (names[*c].clone(), v.clone()))
                .collect();
            changes.push(RowChange::Update { key: key_of(r), set });
        }
        for &r in &self.edits.deleted {
            changes.push(RowChange::Delete { key: key_of(r) });
        }
        for row in &self.edits.new_rows {
            let values: Vec<(String, Cell)> = names
                .iter()
                .cloned()
                .zip(row.iter().cloned())
                .zip(rs.columns.iter())
                // Leave NULL auto-increment columns out so the server assigns them.
                .filter(|((_, v), col)| !(v.is_null() && col.auto_increment))
                .map(|(nv, _)| nv)
                .collect();
            changes.push(RowChange::Insert { values });
        }
        Some((changes, whole_row))
    }

    fn save(&mut self, ctx: &egui::Context) {
        let Some((changes, whole_row)) = self.build_changes() else { return };
        if changes.is_empty() {
            return;
        }
        let session = self.server.session.clone();
        let (db, t) = (self.database.clone(), self.table.clone());
        self.save_task = runtime::spawn(ctx, async move {
            let mut c = session.conn().await.map_err(|e| e.to_string())?;
            let r = c.apply_changes(&db, &t, &changes, whole_row).await.map_err(|e| e.to_string())?;
            Ok(format!("Saved: {} inserted, {} updated, {} deleted", r.inserted, r.updated, r.deleted))
        });
    }

    fn new_row(&mut self) {
        if let Some(p) = &self.page {
            self.edits.new_rows.push(vec![Cell::Null; p.result.columns.len()]);
            self.grid.selected = Some((p.result.rows.len() + self.edits.new_rows.len() - 1, 0));
        }
    }

    fn data_ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        let egui_ctx = ui.ctx().clone();
        let columns: Vec<String> = self
            .page
            .as_ref()
            .map(|p| p.result.columns.iter().map(|c| c.name.clone()).collect())
            .unwrap_or_default();
        let editable = !self.is_view && !self.server.session.profile().read_only;

        // Toolbar.
        ui.horizontal(|ui| {
            if ui.button("⟳ Refresh").on_hover_text("F5").clicked() || ui.input(|i| i.key_pressed(egui::Key::F5)) {
                if self.edits.is_empty() {
                    self.load(&egui_ctx);
                } else {
                    ctx.toasts.warn("Save or discard your changes before refreshing.");
                }
            }
            if editable {
                ui.separator();
                if ui.button("＋ Row").clicked() {
                    self.new_row();
                }
                let n = self.edits.count();
                let save_label = if n > 0 { format!("💾 Save ({n})") } else { "💾 Save".to_string() };
                if ui
                    .add_enabled(n > 0 && !self.save_task.is_running(), egui::Button::new(RichText::new(save_label).color(if n > 0 { theme::SUCCESS } else { ui.visuals().text_color() })))
                    .on_hover_text("Write all pending changes in one transaction (Ctrl+S)")
                    .clicked()
                    || (n > 0 && ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::S)))
                {
                    self.save(&egui_ctx);
                }
                if ui.add_enabled(n > 0, egui::Button::new("↺ Discard")).clicked() {
                    self.edits.clear();
                }
                if ui.add_enabled(n > 0, egui::Button::new("SQL")).on_hover_text("Preview the statements").clicked() {
                    if let (Some((changes, whole)), Some(p)) = (self.build_changes(), &self.page) {
                        let numeric: Vec<String> = p.result.columns.iter().filter(|c| c.numeric).map(|c| c.name.clone()).collect();
                        let db = self.database.clone();
                        let t = self.table.clone();
                        let s = self.server.session.clone();
                        // Preview does not need a live connection for MySQL; other engines format their own.
                        let text = runtime::handle().block_on(async move {
                            match s.conn().await {
                                Ok(c) => c.preview_changes(&db, &t, &changes, whole, &numeric),
                                Err(e) => format!("-- {e}"),
                            }
                        });
                        self.preview = Some(text);
                    }
                }
            }
            ui.separator();
            if let Some(p) = &self.page {
                let start = if p.total == 0 { 0 } else { self.req.offset + 1 };
                let end = (self.req.offset + p.result.rows.len() as u64).min(p.total.max(self.req.offset + p.result.rows.len() as u64));
                ui.label(format!("{start}–{end} of {}", p.total));
                if p.key_columns.is_empty() && editable {
                    ui.label(RichText::new("⚠ no primary key: rows are matched by all values").color(theme::WARNING).small());
                }
                let total = p.total;
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let lim = self.req.limit.max(1);
                    let last = if total == 0 { 0 } else { (total - 1) / lim * lim };
                    let mut go = None;
                    if ui.add_enabled(self.req.offset < last, egui::Button::new("⏭")).clicked() {
                        go = Some(last);
                    }
                    if ui.add_enabled(self.req.offset + lim < total, egui::Button::new("▶")).clicked() {
                        go = Some(self.req.offset + lim);
                    }
                    ui.label(format!("page {}/{}", self.req.offset / lim + 1, last / lim + 1));
                    if ui.add_enabled(self.req.offset > 0, egui::Button::new("◀")).clicked() {
                        go = Some(self.req.offset.saturating_sub(lim));
                    }
                    if ui.add_enabled(self.req.offset > 0, egui::Button::new("⏮")).clicked() {
                        go = Some(0);
                    }
                    if let Some(o) = go {
                        if self.edits.is_empty() {
                            self.req.offset = o;
                            self.load(&egui_ctx);
                        } else {
                            ctx.toasts.warn("Save or discard your changes first.");
                        }
                    }
                    if let Some(rs) = self.page.as_ref().map(|p| p.result.clone()) {
                        crate::export::export_menu(ui, ctx, &rs, &self.table);
                    }
                });
            }
        });

        // Filters.
        ui.horizontal_wrapped(|ui| {
            ui.label("Filter:");
            let mut remove = None;
            for (i, f) in self.filter_draft.iter_mut().enumerate() {
                egui::ComboBox::from_id_salt((self.id, "fcol", i))
                    .selected_text(if f.column.is_empty() { "column" } else { &f.column })
                    .width(130.0)
                    .show_ui(ui, |ui| {
                        for c in &columns {
                            ui.selectable_value(&mut f.column, c.clone(), c);
                        }
                    });
                egui::ComboBox::from_id_salt((self.id, "fop", i))
                    .selected_text(f.op.label())
                    .width(90.0)
                    .show_ui(ui, |ui| {
                        for op in FilterOp::ALL {
                            ui.selectable_value(&mut f.op, op, op.label());
                        }
                    });
                if f.op.needs_value() {
                    ui.add(egui::TextEdit::singleline(&mut f.value).desired_width(120.0));
                }
                if ui.small_button("✖").clicked() {
                    remove = Some(i);
                }
            }
            if let Some(i) = remove {
                self.filter_draft.remove(i);
            }
            if ui.small_button("＋ condition").clicked() {
                self.filter_draft.push(Filter {
                    column: columns.first().cloned().unwrap_or_default(),
                    ..Default::default()
                });
            }
            ui.label("WHERE");
            let w = ui.add(egui::TextEdit::singleline(&mut self.where_draft).hint_text("raw SQL condition, e.g. score > 90").desired_width(220.0));
            let enter = w.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if ui.button("Apply").clicked() || enter {
                self.req.filters = self.filter_draft.clone();
                self.req.raw_where = self.where_draft.clone();
                self.req.offset = 0;
                self.edits.clear();
                self.load(&egui_ctx);
            }
            if (!self.req.filters.is_empty() || !self.req.raw_where.is_empty()) && ui.button("Clear").clicked() {
                self.filter_draft.clear();
                self.where_draft.clear();
                self.req.filters.clear();
                self.req.raw_where.clear();
                self.req.offset = 0;
                self.load(&egui_ctx);
            }
        });

        if let Some(e) = &self.error {
            ui.colored_label(theme::DANGER, e);
        }
        if self.page_task.is_running() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Loading…");
            });
        }
        if let Some(p) = &self.page {
            let rs = p.result.clone();
            let opts = GridOptions {
                editable,
                font_size: ctx.settings.font_size,
                server_sort: Some(self.req.order_by.clone().unwrap_or_default()),
            };
            let r = grid::result_grid(ui, egui::Id::unique(self.id).with("grid"), &rs, &mut self.grid, Some(&mut self.edits), &opts);
            if let Some(ci) = r.sort_clicked {
                let name = rs.columns[ci].name.clone();
                self.req.order_by = match &self.req.order_by {
                    Some((n, false)) if *n == name => Some((name, true)),
                    Some((n, true)) if *n == name => None,
                    _ => Some((name, false)),
                };
                if self.edits.is_empty() {
                    self.load(&egui_ctx);
                }
            }
        }

        if let Some(text) = self.preview.clone() {
            let mut open = true;
            egui::Window::new("Pending changes (SQL)")
                .id(egui::Id::unique(self.id).with("preview"))
                .open(&mut open)
                .default_size([600.0, 300.0])
                .show(ui.ctx(), |ui| {
                    if ui.button("📋 Copy").clicked() {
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
                ui.colored_label(theme::DANGER, e);
            }
            Some(Ok(s)) => {
                egui::ScrollArea::both().auto_shrink([false, false]).show(ui, |ui| {
                    ui.heading("Columns");
                    egui::Grid::new((self.id, "cols")).striped(true).num_columns(7).show(ui, |ui| {
                        for h in ["Name", "Type", "Null", "Key", "Default", "Extra", "Comment"] {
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
                    ui.heading("Indexes");
                    if s.indexes.is_empty() {
                        ui.label(RichText::new("No indexes").color(theme::muted(ui)));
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
                            if i.is_primary() { "🔑" } else if i.unique { "◆" } else { "◇" },
                            i.name,
                            i.index_type,
                            cols.join(", ")
                        ));
                    }
                    ui.add_space(8.0);
                    ui.heading("Foreign keys");
                    if s.fks.is_empty() {
                        ui.label(RichText::new("None").color(theme::muted(ui)));
                    }
                    for f in &s.fks {
                        ui.label(format!(
                            "{}: ({}) → {}.{} ({})  ON DELETE {} ON UPDATE {}",
                            f.name,
                            f.columns.join(", "),
                            f.ref_schema,
                            f.ref_table,
                            f.ref_columns.join(", "),
                            f.on_delete,
                            f.on_update
                        ));
                    }
                    ui.add_space(8.0);
                    ui.heading("Referenced by");
                    if s.referenced_by.is_empty() {
                        ui.label(RichText::new("No other table references this one").color(theme::muted(ui)));
                    }
                    for f in &s.referenced_by {
                        ui.label(format!("{}.({}) via {}", f.table, f.columns.join(", "), f.name));
                    }
                });
            }
        }
    }
}

impl TabView for TableTab {
    fn title(&self) -> String {
        if self.edits.is_empty() {
            self.table.clone()
        } else {
            format!("{} •", self.table)
        }
    }
    fn icon(&self) -> &'static str {
        if self.is_view {
            "👁"
        } else {
            "▦"
        }
    }
    fn server(&self) -> Option<Uuid> {
        Some(self.server.id)
    }
    fn dirty(&self) -> bool {
        !self.edits.is_empty()
    }
    fn key(&self) -> Option<String> {
        Some(format!("table:{}:{}:{}", self.server.id, self.database, self.table))
    }

    fn ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        let egui_ctx = ui.ctx().clone();
        if self.page.is_none() && !self.page_task.is_running() && self.error.is_none() {
            self.load(&egui_ctx);
        }
        if let Some(r) = self.page_task.take() {
            match r {
                Ok(p) => {
                    self.page = Some(p);
                    self.error = None;
                    self.grid = GridState::default();
                }
                Err(e) => self.error = Some(e),
            }
        }
        if let Some(r) = self.save_task.take() {
            match r {
                Ok(msg) => {
                    ctx.toasts.success(msg);
                    self.edits.clear();
                    self.load(&egui_ctx);
                }
                Err(e) => ctx.toasts.error(e),
            }
        }
        if let Some(s) = self.structure_task.take() {
            self.structure = Some(s);
        }
        if let Some(d) = self.ddl_task.take() {
            self.ddl = Some(d);
        }

        ui.horizontal(|ui| {
            ui.label(RichText::new(format!("{}.{}", self.database, self.table)).strong());
            ui.separator();
            ui.selectable_value(&mut self.view, View::Data, "Data");
            if ui.selectable_value(&mut self.view, View::Structure, "Structure").clicked() && self.structure.is_none() {
                self.load_structure(&egui_ctx);
            }
            if ui.selectable_value(&mut self.view, View::Ddl, "DDL").clicked() && self.ddl.is_none() {
                self.load_ddl(&egui_ctx);
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("🖹 Query").on_hover_text("Open a query tab on this table").clicked() {
                    let d = self.server.session.dialect();
                    ctx.push(Action::OpenQuery {
                        server: self.server.id,
                        database: Some(self.database.clone()),
                        sql: format!("{};\n", d.select_limit(&self.database, &self.table, 100)),
                    });
                }
                if !self.is_view && ui.button("✏ Design").clicked() {
                    ctx.push(Action::OpenTab(Box::new(crate::tabs::designer::DesignerTab::open(
                        self.server.clone(),
                        self.database.clone(),
                        Some(self.table.clone()),
                    ))));
                }
            });
        });
        ui.separator();
        match self.view {
            View::Data => self.data_ui(ui, ctx),
            View::Structure => self.structure_ui(ui),
            View::Ddl => match &self.ddl {
                None => {
                    ui.spinner();
                }
                Some(Err(e)) => {
                    ui.colored_label(theme::DANGER, e);
                }
                Some(Ok(d)) => {
                    let d = d.clone();
                    ui.horizontal(|ui| {
                        if ui.button("📋 Copy").clicked() {
                            ui.ctx().copy_text(d.clone());
                        }
                        if ui.button("🖹 Open in editor").clicked() {
                            ctx.push(Action::OpenQuery {
                                server: self.server.id,
                                database: Some(self.database.clone()),
                                sql: d.clone(),
                            });
                        }
                    });
                    egui::ScrollArea::both().auto_shrink([false, false]).show(ui, |ui| {
                        let job = crate::widgets::highlight::layout(&d, egui::FontId::monospace(ctx.settings.font_size), &theme::syntax(ctx.dark));
                        ui.add(egui::Label::new(job).selectable(true));
                    });
                }
            },
        }
    }
}
