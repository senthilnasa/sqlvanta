//! Visual query builder: drop tables on a canvas, join them, then describe
//! the output in a grid with one column per field (show, aggregate, sort and
//! criteria) and get the SELECT statement for the engine's dialect.

mod canvas;
mod columns;
pub mod sqlgen;

use crate::i18n::tr;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use egui::{Rect, RichText, Sense, Vec2};
use serde::{Deserialize, Serialize};
use sqlvanta_core::db::meta::{ColumnInfo, ForeignKeyInfo};
use sqlvanta_core::db::{CancelToken, ExecOptions, ResultSet};
use sqlvanta_core::engine::Dialect;
use uuid::Uuid;

use self::sqlgen::{generate, JoinKind, JoinSpec, QuerySpec, SelectItem, TableRef};
use super::er::model::{self, ROW_H};
use super::{Action, AppCtx, Cmd, ServerHandle, TabView};
use crate::runtime::{self, Task};
use crate::theme;
use crate::widgets::grid::{self, GridState};

struct Catalog {
    /// (name, is_view)
    tables: Vec<(String, bool)>,
    cols: BTreeMap<String, Vec<ColumnInfo>>,
    fks: Vec<ForeignKeyInfo>,
}

struct QbCol {
    name: String,
    ty: String,
    pk: bool,
}

struct QbNode {
    id: u32,
    table: String,
    alias: String,
    pos: [f32; 2],
    /// Size set by dragging the corner.
    user_size: Option<[f32; 2]>,
    cols: Vec<QbCol>,
}

impl QbNode {
    fn size(&self) -> [f32; 2] {
        if let Some(s) = self.user_size {
            return s;
        }
        let mut w = model::text_w(&self.alias) + 60.0;
        for c in &self.cols {
            w = w.max(34.0 + model::text_w(&c.name) + 24.0 + model::text_w(&c.ty) * 0.9);
        }
        [w.clamp(170.0, 340.0), QB_HEADER + self.cols.len().max(1) as f32 * ROW_H + 4.0]
    }
    fn visible_rows(&self) -> usize {
        ((self.size()[1] - QB_HEADER) / ROW_H) as usize
    }
    fn rect(&self) -> [f32; 4] {
        let s = self.size();
        [self.pos[0], self.pos[1], s[0], s[1]]
    }
    fn row_y(&self, col: &str) -> f32 {
        let i = self.cols.iter().position(|c| c.name == col).unwrap_or(0);
        (self.pos[1] + QB_HEADER + (i as f32 + 0.5) * ROW_H).min(self.pos[1] + self.size()[1] - 4.0)
    }
}

const QB_HEADER: f32 = 26.0;

#[derive(Clone, Serialize, Deserialize)]
struct QbJoin {
    a: u32,
    b: u32,
    kind: JoinKind,
    pairs: Vec<(String, String)>,
}

/// Which related tables to add.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Related {
    Parents,
    Children,
    Both,
}

/// A saved query (`.sqlvanta-qb.json`).
#[derive(Serialize, Deserialize)]
struct Design {
    database: String,
    nodes: Vec<SavedNode>,
    joins: Vec<QbJoin>,
    columns: Vec<(u32, SelectItem)>,
    distinct: bool,
    limit: String,
    offset: String,
    qualify: bool,
    quote_all: bool,
}

#[derive(Serialize, Deserialize)]
struct SavedNode {
    id: u32,
    table: String,
    alias: String,
    pos: [f32; 2],
    size: Option<[f32; 2]>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Bottom {
    Sql,
    Results,
}

struct RunOut {
    result: Result<ResultSet, String>,
    elapsed: Duration,
}

pub struct QueryBuilderTab {
    server: ServerHandle,
    database: String,
    id: Uuid,
    catalog: Option<Catalog>,
    load: Task<Result<Catalog, String>>,
    load_err: Option<String>,
    filter: String,

    nodes: Vec<QbNode>,
    next_id: u32,
    joins: Vec<QbJoin>,
    /// Grid columns: the table box and what it outputs.
    select: Vec<(u32, SelectItem)>,
    distinct: bool,
    limit: String,
    offset: String,
    qualify: bool,
    quote_all: bool,
    /// Tables asked for before the catalog was read.
    wanted: Vec<String>,

    pan: Vec2,
    /// Heights of the canvas and of the grid, dragged by the dividers.
    split: [f32; 2],
    bottom: Bottom,
    edit_join: Option<usize>,
    menu_join: Option<usize>,
    edit_alias: Option<(u32, String)>,
    drag_from: Option<(u32, String)>,
    row_rects: Vec<(Rect, u32, String)>,
    grid_rect: Rect,
    grid_columns: Vec<Rect>,

    // files
    file: Option<PathBuf>,
    saved: String,
    opening: Task<Result<(PathBuf, Design), String>>,
    saving: Task<Result<PathBuf, String>>,
    notice: Option<String>,
    view_name: Option<String>,

    run: Task<RunOut>,
    started: Option<Instant>,
    result: Option<Result<ResultSet, String>>,
    elapsed: Duration,
    grid: GridState,
}

/// Alias for a new instance of `table`: its name, numbered when taken.
fn unique_alias(nodes: &[QbNode], table: &str) -> String {
    let base = table.rsplit('.').next().unwrap_or(table).to_string();
    let taken = |a: &str| nodes.iter().any(|n| n.alias == a);
    if !taken(&base) {
        return base;
    }
    (2..).map(|i| format!("{base}_{i}")).find(|a| !taken(a)).unwrap_or(base)
}

fn parse_num(s: &str) -> Option<u64> {
    s.trim().parse::<u64>().ok()
}

/// A grid column showing `column` of a table.
fn shown(column: &str) -> SelectItem {
    SelectItem { column: column.to_string(), show: true, ..Default::default() }
}

impl QueryBuilderTab {
    pub fn new(server: ServerHandle, database: String) -> Self {
        Self {
            server,
            database,
            id: Uuid::new_v4(),
            catalog: None,
            load: Task::idle(),
            load_err: None,
            filter: String::new(),
            nodes: Vec::new(),
            next_id: 1,
            joins: Vec::new(),
            select: Vec::new(),
            distinct: false,
            limit: "1000".into(),
            offset: String::new(),
            qualify: true,
            quote_all: true,
            wanted: Vec::new(),
            pan: Vec2::new(20.0, 20.0),
            split: [230.0, 345.0],
            bottom: Bottom::Sql,
            edit_join: None,
            menu_join: None,
            edit_alias: None,
            drag_from: None,
            row_rects: Vec::new(),
            grid_rect: Rect::NOTHING,
            grid_columns: Vec::new(),
            file: None,
            saved: String::new(),
            opening: Task::idle(),
            saving: Task::idle(),
            notice: None,
            view_name: None,
            run: Task::idle(),
            started: None,
            result: None,
            elapsed: Duration::ZERO,
            grid: GridState::default(),
        }
    }

    fn start_load(&mut self, egui_ctx: &egui::Context) {
        let session = self.server.session.clone();
        let db = self.database.clone();
        self.load = runtime::spawn(egui_ctx, async move {
            let mut c = session.conn().await.map_err(|e| e.to_string())?;
            let objs = c.list_objects(&db).await.map_err(|e| e.to_string())?;
            let cols = c.all_columns(&db).await.map_err(|e| e.to_string())?;
            let fks = c.all_foreign_keys(&db).await.unwrap_or_default();
            let mut tables: Vec<(String, bool)> = objs.tables.iter().map(|t| (t.name.clone(), false)).collect();
            tables.extend(objs.views.iter().map(|v| (v.clone(), true)));
            tables.sort_by_key(|a| a.0.to_lowercase());
            Ok(Catalog { tables, cols, fks })
        });
        self.load_err = None;
    }

    fn dialect(&self) -> Dialect {
        self.server.session.dialect()
    }

    fn node_index(&self, id: u32) -> Option<usize> {
        self.nodes.iter().position(|n| n.id == id)
    }

    fn node(&self, id: u32) -> Option<&QbNode> {
        self.nodes.iter().find(|n| n.id == id)
    }

    // ---- model changes ---------------------------------------------------

    fn table_cols(&self, table: &str) -> Vec<QbCol> {
        let cols = self.catalog.as_ref().and_then(|c| c.cols.get(table));
        cols.map(|v| {
            v.iter().map(|c| QbCol { name: c.name.clone(), ty: c.column_type.clone(), pk: c.key.eq_ignore_ascii_case("PRI") }).collect()
        })
        .unwrap_or_default()
    }

    /// Put a table on the canvas, joined by its foreign keys; returns its id.
    fn add_table(&mut self, table: &str, at: Option<egui::Pos2>) -> Option<u32> {
        let cat = self.catalog.as_ref()?;
        let cols = self.table_cols(table);
        let n = self.nodes.len();
        let pos = at.map(|p| [p.x, p.y]).unwrap_or([30.0 + (n % 4) as f32 * 250.0, 30.0 + (n / 4) as f32 * 280.0]);
        let id = self.next_id;
        let alias = unique_alias(&self.nodes, table);
        // Suggest joins from foreign keys to tables already on the canvas.
        let mut suggestions: Vec<QbJoin> = Vec::new();
        for fk in &cat.fks {
            let ref_here = fk.ref_schema.is_empty() || fk.ref_schema == self.database;
            if !ref_here {
                continue;
            }
            let pairs = || fk.columns.iter().cloned().zip(fk.ref_columns.iter().cloned()).collect();
            if fk.table == table {
                if let Some(other) = self.nodes.iter().rev().find(|o| o.table == fk.ref_table) {
                    suggestions.push(QbJoin { a: id, b: other.id, kind: JoinKind::Inner, pairs: pairs() });
                }
            }
            if fk.ref_table == table && fk.table != table {
                if let Some(other) = self.nodes.iter().rev().find(|o| o.table == fk.table) {
                    suggestions.push(QbJoin { a: other.id, b: id, kind: JoinKind::Inner, pairs: pairs() });
                }
            }
        }
        self.next_id += 1;
        self.nodes.push(QbNode { id, table: table.to_string(), alias, pos, user_size: None, cols });
        for s in suggestions {
            let exists = self.joins.iter().any(|j| (j.a == s.a && j.b == s.b) || (j.a == s.b && j.b == s.a));
            if !exists {
                self.joins.push(s);
            }
        }
        Some(id)
    }

    /// Add the tables referenced by, or referencing, a table of the canvas.
    fn add_related(&mut self, id: u32, which: Related) {
        let (Some(cat), Some(n)) = (&self.catalog, self.node(id)) else { return };
        let mine = n.table.clone();
        let mut names = Vec::new();
        for fk in cat.fks.iter().filter(|f| f.ref_schema.is_empty() || f.ref_schema == self.database) {
            if fk.table == mine && which != Related::Children {
                names.push(fk.ref_table.clone());
            }
            if fk.ref_table == mine && which != Related::Parents {
                names.push(fk.table.clone());
            }
        }
        names.sort();
        names.dedup();
        names.retain(|t| !self.nodes.iter().any(|n| n.table == *t));
        if names.is_empty() {
            self.notice = Some(tr("No further related tables").into());
        }
        for t in names {
            self.add_table(&t, None);
        }
    }

    fn remove_node(&mut self, id: u32) {
        self.nodes.retain(|n| n.id != id);
        self.joins.retain(|j| j.a != id && j.b != id);
        self.select.retain(|s| s.0 != id);
        self.edit_join = None;
    }

    fn clear(&mut self) {
        self.nodes.clear();
        self.joins.clear();
        self.select.clear();
        self.edit_join = None;
    }

    fn toggle_column(&mut self, node: u32, column: &str) {
        let plain = |s: &(u32, SelectItem)| s.0 == node && s.1.column == column && s.1.expr.is_empty();
        if self.select.iter().any(plain) {
            self.select.retain(|s| !plain(s));
        } else {
            self.select.push((node, shown(column)));
        }
    }

    fn insert_column(&mut self, at: usize, node: u32, column: &str) {
        self.select.insert(at.min(self.select.len()), (node, shown(column)));
    }

    fn select_all(&mut self, node: u32, on: bool) {
        let Some(cols) = self.node(node).map(|n| n.cols.iter().map(|c| c.name.clone()).collect::<Vec<_>>()) else { return };
        for c in cols {
            let has = self.select.iter().any(|s| s.0 == node && s.1.column == c && s.1.expr.is_empty());
            if has != on {
                self.toggle_column(node, &c);
            }
        }
    }

    fn add_join(&mut self, a: (u32, String), b: (u32, String)) {
        if a.0 == b.0 {
            return;
        }
        if let Some(j) = self.joins.iter_mut().find(|j| (j.a == a.0 && j.b == b.0) || (j.a == b.0 && j.b == a.0)) {
            let pair = if j.a == a.0 { (a.1, b.1) } else { (b.1, a.1) };
            if !j.pairs.contains(&pair) {
                j.pairs.push(pair);
            }
            return;
        }
        self.joins.push(QbJoin { a: a.0, b: b.0, kind: JoinKind::Inner, pairs: vec![(a.1, b.1)] });
    }

    /// A dragged column was let go: over another table it joins the two,
    /// over the grid it is added at that place.
    fn drop_column(&mut self, egui: &egui::Context) {
        if self.drag_from.is_none() || !egui.input(|i| i.pointer.any_released()) {
            return;
        }
        let Some((node, column)) = self.drag_from.take() else { return };
        let Some(p) = egui.input(|i| i.pointer.interact_pos()) else { return };
        if self.grid_rect.contains(p) {
            let at = self.grid_columns.iter().position(|r| p.x < r.max.x).unwrap_or(self.select.len());
            self.insert_column(at, node, &column);
        } else if let Some((_, to, c)) = self.row_rects.iter().find(|(r, to, _)| r.contains(p) && *to != node) {
            let (to, c) = (*to, c.clone());
            self.add_join((node, column), (to, c));
        }
    }

    fn spec(&self) -> QuerySpec {
        let idx = |id: u32| self.node_index(id);
        let mut s = QuerySpec::new(self.dialect());
        s.tables =
            self.nodes.iter().map(|n| TableRef { db: self.database.clone(), table: n.table.clone(), alias: n.alias.clone() }).collect();
        s.joins =
            self.joins.iter().filter_map(|j| Some(JoinSpec { a: idx(j.a)?, b: idx(j.b)?, kind: j.kind, pairs: j.pairs.clone() })).collect();
        s.select = self.select.iter().filter_map(|(id, item)| Some(SelectItem { table: idx(*id)?, ..item.clone() })).collect();
        s.distinct = self.distinct;
        s.limit = parse_num(&self.limit);
        s.offset = parse_num(&self.offset);
        s.qualify = self.qualify;
        s.quote_all = self.quote_all;
        s
    }

    fn run_sql(&mut self, egui_ctx: &egui::Context, sql: String) {
        let session = self.server.session.clone();
        let db = self.database.clone();
        self.started = Some(Instant::now());
        self.run = runtime::spawn(egui_ctx, async move {
            let t0 = Instant::now();
            let result = async {
                let mut conn = session.conn().await.map_err(|e| e.to_string())?;
                // Unqualified names are looked up in this database.
                let _ = conn.use_database(&db).await;
                let opts = ExecOptions { row_limit: 5000, stop_on_error: true, read_only: true };
                let out = conn.execute_script(&sql, &opts, &CancelToken::new(), |_, _| {}).await;
                let first = out.into_iter().next().ok_or_else(|| tr("The server returned nothing").to_string())?;
                if let Some(e) = first.error {
                    return Err(e);
                }
                first.result_sets.into_iter().next().ok_or_else(|| tr("The statement returned no result set").to_string())
            }
            .await;
            RunOut { result, elapsed: t0.elapsed() }
        });
    }

    // ---- files -----------------------------------------------------------

    fn design(&self) -> Design {
        Design {
            database: self.database.clone(),
            nodes: self
                .nodes
                .iter()
                .map(|n| SavedNode { id: n.id, table: n.table.clone(), alias: n.alias.clone(), pos: n.pos, size: n.user_size })
                .collect(),
            joins: self.joins.clone(),
            columns: self.select.clone(),
            distinct: self.distinct,
            limit: self.limit.clone(),
            offset: self.offset.clone(),
            qualify: self.qualify,
            quote_all: self.quote_all,
        }
    }

    fn save(&mut self, egui: &egui::Context, choose: bool) {
        let path = match self.file.clone().filter(|_| !choose) {
            Some(p) => p,
            None => {
                let dialog = rfd::FileDialog::new().add_filter(tr("Query design"), &["json"]);
                let Some(p) = dialog.set_file_name("query.sqlvanta-qb.json").save_file() else { return };
                p
            }
        };
        let text = serde_json::to_string_pretty(&self.design()).unwrap_or_default();
        self.saved = text.clone();
        self.saving = runtime::spawn(egui, async move {
            std::fs::write(&path, text).map_err(|e| tr!("Could not save the query: {e}", e = e))?;
            Ok(path)
        });
    }

    fn open(&mut self, egui: &egui::Context) {
        let Some(path) = rfd::FileDialog::new().add_filter(tr("Query design"), &["json"]).pick_file() else { return };
        self.opening = runtime::spawn(egui, async move {
            let text = std::fs::read_to_string(&path).map_err(|e| tr!("Could not read the file: {e}", e = e))?;
            let design = serde_json::from_str(&text).map_err(|e| tr!("Not a query design: {e}", e = e))?;
            Ok((path, design))
        });
    }

    /// Rebuild a saved query, leaving out what no longer exists.
    fn apply(&mut self, d: Design) {
        let Some(cat) = &self.catalog else { return };
        let mut gone = Vec::new();
        let nodes: Vec<SavedNode> = d
            .nodes
            .into_iter()
            .filter(|n| {
                let found = cat.cols.contains_key(&n.table);
                if !found {
                    gone.push(tr!("table {table}", table = n.table));
                }
                found
            })
            .collect();
        self.clear();
        for n in nodes {
            let cols = self.table_cols(&n.table);
            self.next_id = self.next_id.max(n.id + 1);
            self.nodes.push(QbNode { id: n.id, table: n.table, alias: n.alias, pos: n.pos, user_size: n.size, cols });
        }
        let has = |id: u32, col: &str| self.nodes.iter().find(|n| n.id == id).map(|n| n.cols.iter().any(|c| c.name == col));
        let mut missing = |id: u32, col: &str| match has(id, col) {
            Some(false) => {
                let table = self.nodes.iter().find(|n| n.id == id).map(|n| n.table.clone()).unwrap_or_default();
                gone.push(tr!("column {table}.{col}", table = table, col = col));
                true
            }
            found => found.is_none(),
        };
        let columns = d
            .columns
            .into_iter()
            .filter(
                |(id, item)| {
                    if item.column == "*" || !item.expr.is_empty() {
                        has(*id, "").is_some()
                    } else {
                        !missing(*id, &item.column)
                    }
                },
            )
            .collect();
        let joins = d
            .joins
            .into_iter()
            .filter_map(|mut j| {
                j.pairs.retain(|(a, b)| !missing(j.a, a) && !missing(j.b, b));
                (has(j.a, "").is_some() && has(j.b, "").is_some()).then_some(j)
            })
            .collect();
        self.select = columns;
        self.joins = joins;
        self.distinct = d.distinct;
        self.limit = d.limit;
        self.offset = d.offset;
        self.qualify = d.qualify;
        self.quote_all = d.quote_all;
        self.saved = serde_json::to_string_pretty(&self.design()).unwrap_or_default();
        if !gone.is_empty() {
            gone.dedup();
            self.notice = Some(tr!("No longer in the database, left out: {gone}", gone = gone.join(", ")));
        }
    }

    fn poll(&mut self, ctx: &mut AppCtx) {
        if let Some(r) = self.load.take() {
            match r {
                Ok(c) => {
                    self.catalog = Some(c);
                    for t in std::mem::take(&mut self.wanted) {
                        self.add_table(&t, None);
                    }
                }
                Err(e) => self.load_err = Some(e),
            }
        }
        if let Some(out) = self.run.take() {
            self.elapsed = out.elapsed;
            self.result = Some(out.result);
            self.grid = GridState::default();
        }
        if let Some(r) = self.saving.take() {
            match r {
                Ok(p) => {
                    ctx.toasts.success(tr!("Saved {path}", path = p.display()));
                    self.file = Some(p);
                }
                Err(e) => {
                    self.saved.clear();
                    ctx.toasts.error(e);
                }
            }
        }
        if let Some(r) = self.opening.take() {
            match r {
                Ok((path, d)) if d.database == self.database => {
                    self.file = Some(path);
                    self.apply(d);
                }
                Ok((_, d)) => self.notice = Some(tr!("The query belongs to {database}. Open the builder there.", database = d.database)),
                Err(e) => ctx.toasts.error(e),
            }
        }
    }

    // ---- UI pieces -------------------------------------------------------

    fn top_bar(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx, sql: &str) {
        ui.horizontal_wrapped(|ui| {
            let running = self.run.is_running();
            let can = !self.nodes.is_empty() && !sql.is_empty();
            if ui.add_enabled(can && !running, egui::Button::new(tr("▶ Run")).fill(theme::ACCENT)).clicked() {
                self.bottom = Bottom::Results;
                let egui_ctx = ui.ctx().clone();
                self.run_sql(&egui_ctx, sql.to_string());
            }
            if ui.add_enabled(can, egui::Button::new(tr("Copy to query tab"))).clicked() {
                ctx.push(Action::OpenQuery { server: self.server.id, database: Some(self.database.clone()), sql: sql.to_string() });
            }
            if ui.add_enabled(can, egui::Button::new(tr("Copy to clipboard"))).clicked() {
                ui.ctx().copy_text(sql.to_string());
                ctx.toasts.info(tr("SQL copied to the clipboard"));
            }
            let writable = !self.server.session.profile().read_only;
            if ui.add_enabled(can && writable, egui::Button::new(tr("Create view…"))).clicked() {
                self.view_name = Some(String::new());
            }
            ui.separator();
            if ui.button(tr("Open…")).clicked() {
                self.open(ui.ctx());
            }
            if ui.add_enabled(!self.nodes.is_empty(), egui::Button::new(tr("Save"))).on_hover_text(crate::icons::keys("Ctrl+S")).clicked() {
                self.save(ui.ctx(), false);
            }
            if ui.add_enabled(!self.nodes.is_empty(), egui::Button::new(tr("Save as…"))).clicked() {
                self.save(ui.ctx(), true);
            }
            ui.separator();
            ui.checkbox(&mut self.distinct, "DISTINCT");
            ui.label("LIMIT");
            ui.add(egui::TextEdit::singleline(&mut self.limit).desired_width(60.0));
            ui.label("OFFSET");
            ui.add(egui::TextEdit::singleline(&mut self.offset).desired_width(60.0));
            ui.checkbox(&mut self.qualify, tr("Database names")).on_hover_text(tr("Write the database before table names"));
            ui.checkbox(&mut self.quote_all, tr("Quote all names")).on_hover_text(tr("Otherwise only names that need it"));
            if running {
                ui.spinner();
            }
            ui.separator();
            if ui.button(tr("Clear")).clicked() {
                self.clear();
            }
        });
        if let Some(n) = self.notice.clone() {
            ui.horizontal(|ui| {
                ui.colored_label(theme::warning(), n);
                if ui.small_button("✖").clicked() {
                    self.notice = None;
                }
            });
        }
    }

    fn view_dialog(&mut self, ctx: &mut AppCtx, egui: &egui::Context, spec: &QuerySpec) {
        let Some(mut name) = self.view_name.take() else { return };
        // A view has no page of its own.
        let body = generate(&QuerySpec { limit: None, offset: None, ..spec.clone() });
        let d = self.dialect();
        let target = if d == Dialect::SqlServer { d.quote_ident(name.trim()) } else { d.qualified(&self.database, name.trim()) };
        let sql = format!("CREATE VIEW {target} AS\n{body}");
        let (mut keep, mut create) = (true, false);
        egui::Modal::new(egui::Id::unique(self.id).with("view")).show(egui, |ui| {
            ui.set_width(520.0);
            ui.heading(tr("Create view from this query"));
            ui.horizontal(|ui| {
                ui.label(tr("View name"));
                ui.text_edit_singleline(&mut name);
            });
            egui::ScrollArea::vertical().max_height(260.0).show(ui, |ui| {
                ui.add(egui::TextEdit::multiline(&mut sql.as_str()).code_editor().desired_width(f32::INFINITY));
            });
            ui.horizontal(|ui| {
                if ui.add_enabled(!name.trim().is_empty(), egui::Button::new(tr("Create"))).clicked() {
                    create = true;
                    keep = false;
                }
                if ui.button(tr("Cancel")).clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                    keep = false;
                }
            });
        });
        if create {
            ctx.push(Action::RunSql {
                server: self.server.id,
                database: Some(self.database.clone()),
                statements: vec![sql],
                success: tr!("Created view {name}", name = name.trim()),
                refresh: true,
            });
        }
        if keep {
            self.view_name = Some(name);
        }
    }

    fn table_list(&mut self, ui: &mut egui::Ui) {
        ui.heading(tr("Tables"));
        ui.add(egui::TextEdit::singleline(&mut self.filter).hint_text(tr("Filter")).desired_width(f32::INFINITY));
        ui.weak(tr("Double-click or drag onto the canvas"));
        ui.separator();
        let Some(cat) = &self.catalog else {
            if let Some(e) = &self.load_err {
                ui.colored_label(theme::danger(), e);
            } else {
                ui.spinner();
            }
            return;
        };
        let f = self.filter.to_lowercase();
        let mut add: Option<String> = None;
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            for (name, is_view) in cat.tables.iter().filter(|(n, _)| f.is_empty() || n.to_lowercase().contains(&f)) {
                let text = if *is_view { format!("👁 {name}") } else { format!("⊞ {name}") };
                let r = ui.add(egui::Label::new(text).truncate().selectable(false).sense(Sense::click_and_drag()));
                if r.double_clicked() {
                    add = Some(name.clone());
                }
                if r.drag_started() {
                    egui::DragAndDrop::set_payload(ui.ctx(), name.clone());
                }
                r.on_hover_cursor(egui::CursorIcon::Grab);
            }
        });
        if let Some(t) = add {
            self.add_table(&t, None);
        }
    }

    fn windows(&mut self, egui_ctx: &egui::Context) {
        // Join editor.
        if let Some(ji) = self.edit_join {
            if ji >= self.joins.len() {
                self.edit_join = None;
            } else {
                let dialect = self.dialect();
                let names: Vec<(u32, String)> = self.nodes.iter().map(|n| (n.id, n.alias.clone())).collect();
                let alias = |id: u32| names.iter().find(|(i, _)| *i == id).map(|(_, a)| a.clone()).unwrap_or_default();
                let (aid, bid) = (self.joins[ji].a, self.joins[ji].b);
                let a_cols: Vec<String> = self.node(aid).map(|n| n.cols.iter().map(|c| c.name.clone()).collect()).unwrap_or_default();
                let b_cols: Vec<String> = self.node(bid).map(|n| n.cols.iter().map(|c| c.name.clone()).collect()).unwrap_or_default();
                let mut open = true;
                let mut delete = false;
                let j = &mut self.joins[ji];
                egui::Window::new(tr!("Join {alias} ➡ {alias2}", alias = alias(aid), alias2 = alias(bid)))
                    .id(egui::Id::unique(self.id).with("join_win"))
                    .open(&mut open)
                    .collapsible(false)
                    .resizable(false)
                    .show(egui_ctx, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(tr("Type"));
                            egui::ComboBox::from_id_salt("qb_join_kind").selected_text(j.kind.label()).show_ui(ui, |ui| {
                                for k in JoinKind::ALL {
                                    if k.supported(dialect) {
                                        ui.selectable_value(&mut j.kind, k, k.label());
                                    }
                                }
                            });
                            if dialect == Dialect::Sqlite {
                                ui.weak(tr("SQLite: INNER and LEFT only"));
                            } else if dialect == Dialect::MySql {
                                ui.weak(tr("MySQL has no FULL JOIN"));
                            }
                        });
                        ui.separator();
                        let mut remove = None;
                        for (pi, (ca, cb)) in j.pairs.iter_mut().enumerate() {
                            ui.horizontal(|ui| {
                                egui::ComboBox::from_id_salt(("qb_pa", pi)).selected_text(format!("{}.{}", alias(aid), ca)).show_ui(
                                    ui,
                                    |ui| {
                                        for c in &a_cols {
                                            ui.selectable_value(ca, c.clone(), c);
                                        }
                                    },
                                );
                                ui.label("=");
                                egui::ComboBox::from_id_salt(("qb_pb", pi)).selected_text(format!("{}.{}", alias(bid), cb)).show_ui(
                                    ui,
                                    |ui| {
                                        for c in &b_cols {
                                            ui.selectable_value(cb, c.clone(), c);
                                        }
                                    },
                                );
                                if ui.small_button("✖").clicked() {
                                    remove = Some(pi);
                                }
                            });
                        }
                        if let Some(p) = remove {
                            j.pairs.remove(p);
                        }
                        if ui.button(tr("➕ Column pair")).clicked() {
                            j.pairs.push((a_cols.first().cloned().unwrap_or_default(), b_cols.first().cloned().unwrap_or_default()));
                        }
                        ui.separator();
                        if ui.button(RichText::new(tr("Delete join")).color(theme::danger())).clicked() {
                            delete = true;
                        }
                    });
                if delete {
                    self.joins.remove(ji);
                    self.edit_join = None;
                } else if !open {
                    self.edit_join = None;
                }
            }
        }
        // Alias editor.
        if let Some((id, mut text)) = self.edit_alias.take() {
            let mut keep = true;
            let mut apply = false;
            egui::Window::new(tr("Table alias")).id(egui::Id::unique(self.id).with("alias_win")).collapsible(false).resizable(false).show(
                egui_ctx,
                |ui| {
                    let r = ui.text_edit_singleline(&mut text);
                    r.request_focus();
                    ui.horizontal(|ui| {
                        if ui.button("OK").clicked() || (r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter))) {
                            apply = true;
                            keep = false;
                        }
                        if ui.button(tr("Cancel")).clicked() {
                            keep = false;
                        }
                    });
                },
            );
            if apply {
                let t = text.trim().to_string();
                if !t.is_empty() {
                    if let Some(i) = self.node_index(id) {
                        self.nodes[i].alias = t;
                    }
                }
            }
            if keep {
                self.edit_alias = Some((id, text));
            }
        }
    }

    fn bottom_panel(&mut self, ui: &mut egui::Ui, ctx: &AppCtx, sql: &str, spec: &QuerySpec) {
        ui.horizontal(|ui| {
            for (b, label) in [(Bottom::Sql, "SQL"), (Bottom::Results, tr("Results"))] {
                if ui.selectable_label(self.bottom == b, label).clicked() {
                    self.bottom = b;
                }
            }
            for w in sqlgen::warnings(spec) {
                ui.colored_label(theme::warning(), format!("⚠ {w}"));
            }
        });
        match self.bottom {
            Bottom::Sql => {
                let mut s = sql;
                egui::ScrollArea::both().auto_shrink([false, false]).show(ui, |ui| {
                    ui.add(egui::TextEdit::multiline(&mut s).code_editor().desired_width(f32::INFINITY));
                });
            }
            Bottom::Results => self.results(ui, ctx),
        }
    }

    fn results(&mut self, ui: &mut egui::Ui, ctx: &AppCtx) {
        if self.run.is_running() {
            let secs = self.started.map(|s| s.elapsed().as_secs_f32()).unwrap_or(0.0);
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(tr!("Running… {secs}s", secs = format!("{:.1}", secs)));
            });
            ui.ctx().request_repaint_after(Duration::from_millis(200));
            return;
        }
        match &self.result {
            None => {
                ui.weak(tr("Press Run to execute the query."));
            }
            Some(Err(e)) => {
                ui.colored_label(theme::danger(), e);
            }
            Some(Ok(rs)) => {
                ui.weak(trn!("{count} row{else} in {as_secs_f64} ms", "{count} rows{else} in {as_secs_f64} ms", rs.rows.len(), count = rs.rows.len(), else = if rs.truncated { tr(" (truncated)") } else { "" }, as_secs_f64 = format!("{:.0}", self.elapsed.as_secs_f64() * 1000.0)));
                grid::simple_grid(ui, egui::Id::unique(self.id).with("qb_grid"), rs, &mut self.grid, ctx.settings.font_size);
            }
        }
    }
}

/// A bar that changes the height above it when dragged.
fn divider(ui: &mut egui::Ui, height: &mut f32) {
    let (r, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 7.0), Sense::drag());
    let resp = resp.on_hover_cursor(egui::CursorIcon::ResizeVertical);
    let color = if resp.hovered() || resp.dragged() { theme::ACCENT } else { ui.visuals().widgets.noninteractive.bg_stroke.color };
    ui.painter().hline(r.x_range(), r.center().y, egui::Stroke::new(1.5, color));
    *height = (*height + resp.drag_delta().y).clamp(80.0, 2000.0);
}

impl TabView for QueryBuilderTab {
    fn title(&self) -> String {
        tr!("Builder · {database}", database = self.database)
    }
    fn icon(&self) -> crate::icons::Icon {
        crate::icons::Icon::Builder
    }
    fn server(&self) -> Option<Uuid> {
        Some(self.server.id)
    }
    fn dirty(&self) -> bool {
        !self.nodes.is_empty() && serde_json::to_string_pretty(&self.design()).ok().as_deref() != Some(&self.saved)
    }
    fn command(&mut self, cmd: &Cmd, _ctx: &mut AppCtx, egui: &egui::Context) -> bool {
        match cmd {
            // Double-click in the object browser adds the table.
            Cmd::ShowTable { database, table, .. } if *database == self.database => {
                if self.catalog.is_some() {
                    self.add_table(table, None);
                } else {
                    self.wanted.push(table.clone());
                }
            }
            Cmd::Save => self.save(egui, false),
            _ => return false,
        }
        true
    }

    fn ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        let egui_ctx = ui.ctx().clone();
        if self.catalog.is_none() && !self.load.is_running() && self.load_err.is_none() {
            self.start_load(&egui_ctx);
        }
        self.poll(ctx);
        // Screenshot mode: `builder:teams,users`.
        if self.catalog.is_some() {
            let id = egui::Id::unique("dev-builder");
            if let Some(tables) = egui_ctx.data_mut(|d| d.remove_temp::<String>(id)) {
                for t in tables.split(',') {
                    if let Some(n) = self.add_table(t, None) {
                        self.select_all(n, true);
                    }
                }
            }
        }

        let spec = self.spec();
        let mut sql = generate(&spec);
        if !ctx.settings.backquotes {
            sql = sqlvanta_core::sql::ident::unquote_plain(&sql);
        }
        self.top_bar(ui, ctx, &sql);
        ui.separator();

        egui::Panel::left("qb_tables").resizable(true).default_size(190.0).show(ui, |ui| {
            self.table_list(ui);
        });
        egui::CentralPanel::default().show(ui, |ui| {
            // Explicit heights: the scroll areas below would fill any space.
            let total = ui.available_height();
            let [mut canvas_h, mut grid_h] = self.split;
            canvas_h = canvas_h.min(total - 300.0).max(100.0);
            grid_h = grid_h.min(total - canvas_h - 170.0).max(80.0);
            let w = ui.available_width();
            ui.allocate_ui(egui::vec2(w, canvas_h), |ui| {
                ui.set_min_height(canvas_h);
                ui.set_max_height(canvas_h);
                self.canvas(ui, ctx);
            });
            divider(ui, &mut canvas_h);
            ui.allocate_ui(egui::vec2(w, grid_h), |ui| {
                ui.set_min_height(grid_h);
                ui.set_max_height(grid_h);
                self.columns_grid(ui);
            });
            divider(ui, &mut grid_h);
            self.split = [canvas_h, grid_h];
            let rest = ui.available_size();
            ui.allocate_ui(rest, |ui| {
                ui.set_max_height(rest.y);
                self.bottom_panel(ui, ctx, &sql, &spec);
            });
        });
        self.drop_column(&egui_ctx);
        self.windows(&egui_ctx);
        self.view_dialog(ctx, &egui_ctx, &spec);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn n(id: u32, table: &str, alias: &str) -> QbNode {
        QbNode {
            id,
            table: table.into(),
            alias: alias.into(),
            pos: [0.0, 0.0],
            user_size: None,
            cols: vec![QbCol { name: "id".into(), ty: "int".into(), pk: true }],
        }
    }

    #[test]
    fn aliases_are_unique() {
        let mut nodes = vec![];
        assert_eq!(unique_alias(&nodes, "users"), "users");
        nodes.push(n(1, "users", "users"));
        assert_eq!(unique_alias(&nodes, "users"), "users_2");
        nodes.push(n(2, "users", "users_2"));
        assert_eq!(unique_alias(&nodes, "users"), "users_3");
        assert_eq!(unique_alias(&nodes, "dbo.orders"), "orders");
    }

    #[test]
    fn node_geometry() {
        let node = n(1, "t", "t");
        let r = node.rect();
        assert!(r[2] >= 170.0);
        assert_eq!(node.row_y("id"), QB_HEADER + ROW_H / 2.0);
    }

    #[test]
    fn number_parsing() {
        assert_eq!(parse_num(" 25 "), Some(25));
        assert_eq!(parse_num(""), None);
        assert_eq!(parse_num("-1"), None);
        assert_eq!(parse_num("x"), None);
    }
}
