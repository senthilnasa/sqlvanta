//! Visual query builder: drop tables on a canvas, join them, tick the output
//! columns, add criteria and get the SELECT statement for the engine's dialect.

pub mod sqlgen;

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use egui::{Align2, Color32, CornerRadius, FontId, Pos2, Rect, RichText, Sense, Stroke, StrokeKind, Vec2};
use sqlvanta_core::db::meta::{ColumnInfo, ForeignKeyInfo};
use sqlvanta_core::db::{CancelToken, ExecOptions, ResultSet};
use sqlvanta_core::engine::Dialect;
use uuid::Uuid;

use self::sqlgen::{generate, Agg, CmpOp, Cond, HavingCond, JoinKind, JoinSpec, QuerySpec, SelectItem, SortDir, TableRef};
use super::er::model::{self, EdgeStyle, ROW_H};
use super::{Action, AppCtx, ServerHandle, TabView};
use crate::runtime::{self, Task};
use crate::theme;
use crate::widgets::grid::{self, GridOptions, GridState};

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
    cols: Vec<QbCol>,
}

impl QbNode {
    fn size(&self) -> [f32; 2] {
        let mut w = model::text_w(&self.alias) + 60.0;
        for c in &self.cols {
            w = w.max(34.0 + model::text_w(&c.name) + 24.0 + model::text_w(&c.ty) * 0.9);
        }
        [w.clamp(170.0, 340.0), QB_HEADER + self.cols.len().max(1) as f32 * ROW_H + 4.0]
    }
    fn rect(&self) -> [f32; 4] {
        let s = self.size();
        [self.pos[0], self.pos[1], s[0], s[1]]
    }
    fn row_y(&self, col: &str) -> f32 {
        let i = self.cols.iter().position(|c| c.name == col).unwrap_or(0);
        self.pos[1] + QB_HEADER + (i as f32 + 0.5) * ROW_H
    }
}

const QB_HEADER: f32 = 26.0;

struct QbJoin {
    a: u32,
    b: u32,
    kind: JoinKind,
    pairs: Vec<(String, String)>,
}

struct SelRow {
    node: u32,
    column: String,
    alias: String,
    agg: Agg,
    sort: SortDir,
    order: u32,
    group: bool,
}

struct WhereRow {
    node: u32,
    column: String,
    op: CmpOp,
    value: String,
    or: bool,
}

struct HavingRow {
    node: u32,
    column: String,
    agg: Agg,
    op: CmpOp,
    value: String,
    or: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Bottom {
    Columns,
    Where,
    Having,
    Sql,
    Results,
}

struct RunOut {
    result: Result<ResultSet, String>,
    elapsed: Duration,
}

enum RowOp {
    Remove(usize),
    Up(usize),
    Down(usize),
    Dup(usize),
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
    select: Vec<SelRow>,
    wheres: Vec<WhereRow>,
    havings: Vec<HavingRow>,
    distinct: bool,
    limit: String,
    offset: String,

    pan: Vec2,
    bottom: Bottom,
    edit_join: Option<usize>,
    edit_alias: Option<(u32, String)>,
    drag_from: Option<(u32, String)>,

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
            wheres: Vec::new(),
            havings: Vec::new(),
            distinct: false,
            limit: "1000".into(),
            offset: String::new(),
            pan: Vec2::new(20.0, 20.0),
            bottom: Bottom::Columns,
            edit_join: None,
            edit_alias: None,
            drag_from: None,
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

    fn add_table(&mut self, table: &str, at: Option<Pos2>) {
        let Some(cat) = &self.catalog else { return };
        let cols: Vec<QbCol> = cat
            .cols
            .get(table)
            .map(|v| {
                v.iter().map(|c| QbCol { name: c.name.clone(), ty: c.column_type.clone(), pk: c.key.eq_ignore_ascii_case("PRI") }).collect()
            })
            .unwrap_or_default();
        let n = self.nodes.len();
        let pos = at.map(|p| [p.x, p.y]).unwrap_or([30.0 + (n % 4) as f32 * 250.0, 30.0 + (n / 4) as f32 * 280.0]);
        let id = self.next_id;
        self.next_id += 1;
        let alias = unique_alias(&self.nodes, table);
        // Suggest joins from foreign keys to tables already on the canvas.
        let mut suggestions: Vec<QbJoin> = Vec::new();
        for fk in &cat.fks {
            let ref_here = fk.ref_schema.is_empty() || fk.ref_schema == self.database;
            if !ref_here {
                continue;
            }
            if fk.table == table {
                if let Some(other) = self.nodes.iter().rev().find(|o| o.table == fk.ref_table) {
                    suggestions.push(QbJoin {
                        a: id,
                        b: other.id,
                        kind: JoinKind::Inner,
                        pairs: fk.columns.iter().cloned().zip(fk.ref_columns.iter().cloned()).collect(),
                    });
                }
            }
            if fk.ref_table == table && fk.table != table {
                if let Some(other) = self.nodes.iter().rev().find(|o| o.table == fk.table) {
                    suggestions.push(QbJoin {
                        a: other.id,
                        b: id,
                        kind: JoinKind::Inner,
                        pairs: fk.columns.iter().cloned().zip(fk.ref_columns.iter().cloned()).collect(),
                    });
                }
            }
        }
        self.nodes.push(QbNode { id, table: table.to_string(), alias, pos, cols });
        for s in suggestions {
            let exists = self.joins.iter().any(|j| (j.a == s.a && j.b == s.b) || (j.a == s.b && j.b == s.a));
            if !exists {
                self.joins.push(s);
            }
        }
    }

    fn remove_node(&mut self, id: u32) {
        self.nodes.retain(|n| n.id != id);
        self.joins.retain(|j| j.a != id && j.b != id);
        self.select.retain(|s| s.node != id);
        self.wheres.retain(|s| s.node != id);
        self.havings.retain(|s| s.node != id);
        self.edit_join = None;
    }

    fn toggle_column(&mut self, node: u32, column: &str) {
        if self.select.iter().any(|s| s.node == node && s.column == column) {
            self.select.retain(|s| !(s.node == node && s.column == column));
        } else {
            self.select.push(SelRow {
                node,
                column: column.to_string(),
                alias: String::new(),
                agg: Agg::None,
                sort: SortDir::None,
                order: self.select.len() as u32 + 1,
                group: false,
            });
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

    fn spec(&self) -> QuerySpec {
        let idx = |id: u32| self.node_index(id);
        let mut s = QuerySpec::new(self.dialect());
        s.tables =
            self.nodes.iter().map(|n| TableRef { db: self.database.clone(), table: n.table.clone(), alias: n.alias.clone() }).collect();
        s.joins =
            self.joins.iter().filter_map(|j| Some(JoinSpec { a: idx(j.a)?, b: idx(j.b)?, kind: j.kind, pairs: j.pairs.clone() })).collect();
        s.select = self
            .select
            .iter()
            .filter_map(|r| {
                Some(SelectItem {
                    table: idx(r.node)?,
                    column: r.column.clone(),
                    alias: r.alias.clone(),
                    agg: r.agg,
                    sort: r.sort,
                    sort_order: r.order,
                    group: r.group,
                })
            })
            .collect();
        s.wheres = self
            .wheres
            .iter()
            .filter_map(|r| Some(Cond { table: idx(r.node)?, column: r.column.clone(), op: r.op, value: r.value.clone(), or: r.or }))
            .collect();
        s.havings = self
            .havings
            .iter()
            .filter_map(|r| {
                Some(HavingCond { table: idx(r.node)?, column: r.column.clone(), agg: r.agg, op: r.op, value: r.value.clone(), or: r.or })
            })
            .collect();
        s.distinct = self.distinct;
        s.limit = parse_num(&self.limit);
        s.offset = parse_num(&self.offset);
        s
    }

    fn run_sql(&mut self, egui_ctx: &egui::Context, sql: String) {
        let session = self.server.session.clone();
        self.started = Some(Instant::now());
        self.run = runtime::spawn(egui_ctx, async move {
            let t0 = Instant::now();
            let result = async {
                let mut conn = session.conn().await.map_err(|e| e.to_string())?;
                let opts = ExecOptions { row_limit: 5000, stop_on_error: true, read_only: true };
                let out = conn.execute_script(&sql, &opts, &CancelToken::new(), |_, _| {}).await;
                let first = out.into_iter().next().ok_or_else(|| "The server returned nothing".to_string())?;
                if let Some(e) = first.error {
                    return Err(e);
                }
                first.result_sets.into_iter().next().ok_or_else(|| "The statement returned no result set".to_string())
            }
            .await;
            RunOut { result, elapsed: t0.elapsed() }
        });
    }

    // ---- UI pieces -------------------------------------------------------

    fn top_bar(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx, sql: &str) {
        ui.horizontal_wrapped(|ui| {
            let running = self.run.is_running();
            let can = !self.nodes.is_empty() && !sql.is_empty();
            if ui.add_enabled(can && !running, egui::Button::new("▶ Run").fill(theme::ACCENT)).clicked() {
                self.bottom = Bottom::Results;
                let egui_ctx = ui.ctx().clone();
                self.run_sql(&egui_ctx, sql.to_string());
            }
            if ui.add_enabled(can, egui::Button::new("Open in query tab")).clicked() {
                ctx.push(Action::OpenQuery { server: self.server.id, database: Some(self.database.clone()), sql: sql.to_string() });
            }
            if ui.add_enabled(can, egui::Button::new("Copy SQL")).clicked() {
                ui.ctx().copy_text(sql.to_string());
                ctx.toasts.info("SQL copied to the clipboard");
            }
            ui.separator();
            ui.checkbox(&mut self.distinct, "DISTINCT");
            ui.label("LIMIT");
            ui.add(egui::TextEdit::singleline(&mut self.limit).desired_width(60.0));
            ui.label("OFFSET");
            ui.add(egui::TextEdit::singleline(&mut self.offset).desired_width(60.0));
            if running {
                ui.spinner();
            }
            ui.separator();
            if ui.button("Clear").clicked() {
                self.nodes.clear();
                self.joins.clear();
                self.select.clear();
                self.wheres.clear();
                self.havings.clear();
            }
        });
    }

    fn table_list(&mut self, ui: &mut egui::Ui) {
        ui.heading("Tables");
        ui.add(egui::TextEdit::singleline(&mut self.filter).hint_text("Filter").desired_width(f32::INFINITY));
        ui.weak("Double-click or drag onto the canvas");
        ui.separator();
        let Some(cat) = &self.catalog else {
            if let Some(e) = &self.load_err {
                ui.colored_label(theme::DANGER, e);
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
                let r = ui.add(egui::Label::new(text).sense(Sense::click_and_drag()));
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

    fn canvas(&mut self, ui: &mut egui::Ui, ctx: &AppCtx) {
        let avail = ui.available_size();
        let (rect, bg) = ui.allocate_exact_size(avail, Sense::click_and_drag());
        let dark = ctx.dark;
        let (bg_col, body, border, text_col, muted, line) = if dark {
            (
                Color32::from_rgb(0x16, 0x1a, 0x22),
                Color32::from_rgb(0x1f, 0x24, 0x30),
                Color32::from_rgb(0x3a, 0x42, 0x56),
                Color32::from_rgb(0xd8, 0xdc, 0xe6),
                Color32::from_rgb(0x8a, 0x93, 0xa6),
                Color32::from_rgb(0x8f, 0xa3, 0xc8),
            )
        } else {
            (
                Color32::from_rgb(0xf7, 0xf8, 0xfa),
                Color32::WHITE,
                Color32::from_rgb(0xc5, 0xca, 0xd6),
                Color32::from_rgb(0x1f, 0x29, 0x37),
                Color32::from_rgb(0x6b, 0x72, 0x80),
                Color32::from_rgb(0x5b, 0x6b, 0x8c),
            )
        };
        if bg.dragged_by(egui::PointerButton::Primary) {
            self.pan += bg.drag_delta();
        }
        if ui.rect_contains_pointer(rect) {
            let s = ui.input(|i| i.smooth_scroll_delta);
            self.pan += s;
            if ui.input(|i| i.pointer.middle_down()) {
                self.pan += ui.input(|i| i.pointer.delta());
            }
        }
        let origin = rect.min + self.pan;
        let ptr = ui.input(|i| i.pointer.hover_pos()).filter(|p| rect.contains(*p));

        // Tables dropped from the list.
        if ui.input(|i| i.pointer.any_released()) {
            if let Some(p) = ptr {
                if let Some(t) = egui::DragAndDrop::take_payload::<String>(ui.ctx()) {
                    self.add_table(&t, Some(Pos2::new(p.x - origin.x, p.y - origin.y)));
                }
            }
        }

        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 0.0, bg_col);
        let font = FontId::proportional(12.0);
        let hint = |s: &str| painter.text(rect.center(), Align2::CENTER_CENTER, s, FontId::proportional(15.0), muted);
        if self.nodes.is_empty() {
            hint("Double-click a table in the list to start");
        }

        // Interaction with nodes.
        enum Ev {
            Toggle(u32, String),
            Remove(u32),
            Move(u32, Vec2),
            Alias(u32),
        }
        let mut evs: Vec<Ev> = Vec::new();
        let mut row_rects: Vec<(Rect, u32, String)> = Vec::new();
        let mut started_drag: Option<(u32, String)> = None;
        let screen = |n: &QbNode| {
            let r = n.rect();
            Rect::from_min_size(Pos2::new(origin.x + r[0], origin.y + r[1]), Vec2::new(r[2], r[3]))
        };
        let uid = egui::Id::unique(self.id);
        for n in &self.nodes {
            let r = screen(n);
            let hdr = Rect::from_min_size(r.min, Vec2::new(r.width(), QB_HEADER));
            let hresp = ui.interact(hdr.intersect(rect), uid.with(("hdr", n.id)), Sense::click_and_drag());
            if hresp.dragged_by(egui::PointerButton::Primary) {
                evs.push(Ev::Move(n.id, hresp.drag_delta()));
            }
            if hresp.double_clicked() {
                evs.push(Ev::Alias(n.id));
            }
            let nid = n.id;
            hresp.context_menu(|ui| {
                if ui.button("Set alias…").clicked() {
                    evs.push(Ev::Alias(nid));
                    ui.close();
                }
                if ui.button("Remove table").clicked() {
                    evs.push(Ev::Remove(nid));
                    ui.close();
                }
            });
            let close = Rect::from_center_size(Pos2::new(hdr.max.x - 12.0, hdr.center().y), Vec2::splat(18.0));
            if ui.interact(close.intersect(rect), uid.with(("close", n.id)), Sense::click()).clicked() {
                evs.push(Ev::Remove(n.id));
            }
            for (ri, c) in n.cols.iter().enumerate() {
                let rr = Rect::from_min_size(Pos2::new(r.min.x, r.min.y + QB_HEADER + ri as f32 * ROW_H), Vec2::new(r.width(), ROW_H));
                row_rects.push((rr, n.id, c.name.clone()));
                let resp = ui.interact(rr.intersect(rect), uid.with(("row", n.id, ri)), Sense::click_and_drag());
                if resp.clicked() {
                    evs.push(Ev::Toggle(n.id, c.name.clone()));
                }
                if resp.drag_started() {
                    started_drag = Some((n.id, c.name.clone()));
                }
            }
        }
        if started_drag.is_some() {
            self.drag_from = started_drag;
        }

        // Joins.
        let mut hits: Vec<(usize, Vec<[f32; 2]>)> = Vec::new();
        for (ji, j) in self.joins.iter().enumerate() {
            let (Some(a), Some(b)) = (self.node(j.a), self.node(j.b)) else { continue };
            let active = self.edit_join == Some(ji);
            let stroke = Stroke::new(if active { 2.8 } else { 1.8 }, if active { theme::ACCENT } else { line });
            let pairs: Vec<(String, String)> = if j.pairs.is_empty() {
                vec![(
                    a.cols.first().map(|c| c.name.clone()).unwrap_or_default(),
                    b.cols.first().map(|c| c.name.clone()).unwrap_or_default(),
                )]
            } else {
                j.pairs.clone()
            };
            for (ca, cb) in &pairs {
                let r = model::route(a.rect(), a.row_y(ca), b.rect(), b.row_y(cb), EdgeStyle::Orthogonal);
                let pts = r.flatten();
                let sp: Vec<Pos2> = pts.iter().map(|p| Pos2::new(origin.x + p[0], origin.y + p[1])).collect();
                painter.add(egui::Shape::line(sp.clone(), stroke));
                painter.circle_filled(sp[0], 3.5, stroke.color);
                painter.circle_filled(*sp.last().unwrap_or(&sp[0]), 3.5, stroke.color);
                let mid = sp[sp.len() / 2];
                let label = j.kind.label();
                let lr = painter.text(mid, Align2::CENTER_CENTER, label, FontId::proportional(10.0), stroke.color);
                painter.rect_stroke(
                    lr.expand(2.0),
                    CornerRadius::same(3),
                    Stroke::new(1.0, stroke.color.gamma_multiply(0.6)),
                    StrokeKind::Outside,
                );
                hits.push((ji, pts.iter().map(|p| [p[0] + origin.x, p[1] + origin.y]).collect()));
            }
        }
        if bg.clicked() {
            self.edit_join = None;
            if let Some(p) = bg.interact_pointer_pos() {
                let best = hits
                    .iter()
                    .map(|(ji, pts)| (*ji, pts.windows(2).map(|w| model::dist_to_segment([p.x, p.y], w[0], w[1])).fold(f32::MAX, f32::min)))
                    .filter(|(_, d)| *d < 7.0)
                    .min_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
                self.edit_join = best.map(|(ji, _)| ji);
            }
        }

        // Nodes.
        let radius = CornerRadius::same(6);
        for n in &self.nodes {
            let r = screen(n);
            if !r.intersects(rect) {
                continue;
            }
            painter.rect_filled(r, radius, body);
            let hdr = Rect::from_min_size(r.min, Vec2::new(r.width(), QB_HEADER));
            painter.rect_filled(hdr, CornerRadius { nw: 6, ne: 6, sw: 0, se: 0 }, theme::ACCENT.gamma_multiply(0.85));
            painter.rect_stroke(r, radius, Stroke::new(1.0, border), StrokeKind::Inside);
            let title = if n.alias == n.table { n.alias.clone() } else { format!("{}  ({})", n.alias, n.table) };
            let clip = painter.with_clip_rect(r.intersect(rect));
            clip.text(hdr.min + Vec2::new(10.0, QB_HEADER / 2.0), Align2::LEFT_CENTER, title, FontId::proportional(13.0), Color32::WHITE);
            clip.text(
                Pos2::new(hdr.max.x - 12.0, hdr.center().y),
                Align2::CENTER_CENTER,
                "✖",
                FontId::proportional(11.0),
                Color32::from_white_alpha(210),
            );
            for (ri, c) in n.cols.iter().enumerate() {
                let y = r.min.y + QB_HEADER + ri as f32 * ROW_H;
                let cy = y + ROW_H / 2.0;
                let checked = self.select.iter().any(|s| s.node == n.id && s.column == c.name);
                let bx = Rect::from_center_size(Pos2::new(r.min.x + 14.0, cy), Vec2::splat(12.0));
                clip.rect_stroke(bx, CornerRadius::same(2), Stroke::new(1.0, muted), StrokeKind::Inside);
                if checked {
                    clip.rect_filled(bx.shrink(2.0), CornerRadius::same(1), theme::ACCENT);
                }
                let name_col = if c.pk { Color32::from_rgb(0xe0, 0xb8, 0x4a) } else { text_col };
                clip.text(
                    Pos2::new(r.min.x + 28.0, cy),
                    Align2::LEFT_CENTER,
                    if c.pk { format!("🔑 {}", c.name) } else { c.name.clone() },
                    font.clone(),
                    name_col,
                );
                clip.text(Pos2::new(r.max.x - 8.0, cy), Align2::RIGHT_CENTER, &c.ty, FontId::proportional(11.0), muted);
            }
        }

        // Dragging a column onto another column creates a join.
        if let Some((nid, col)) = self.drag_from.clone() {
            if let (Some(p), Some(n)) = (ui.input(|i| i.pointer.interact_pos()), self.node(nid)) {
                let a = Pos2::new(origin.x + n.pos[0] + n.size()[0], origin.y + n.row_y(&col));
                painter.line_segment([a, p], Stroke::new(2.0, theme::ACCENT));
            }
            if ui.input(|i| i.pointer.any_released()) {
                if let Some(p) = ui.input(|i| i.pointer.interact_pos()) {
                    if let Some((_, tn, tc)) = row_rects.iter().find(|(r, tn, _)| r.contains(p) && *tn != nid) {
                        let (tn, tc) = (*tn, tc.clone());
                        self.add_join((nid, col), (tn, tc));
                    }
                }
                self.drag_from = None;
            }
        }

        for ev in evs {
            match ev {
                Ev::Toggle(n, c) => self.toggle_column(n, &c),
                Ev::Remove(n) => self.remove_node(n),
                Ev::Move(n, d) => {
                    if let Some(i) = self.node_index(n) {
                        self.nodes[i].pos[0] += d.x;
                        self.nodes[i].pos[1] += d.y;
                    }
                }
                Ev::Alias(n) => {
                    if let Some(node) = self.node(n) {
                        self.edit_alias = Some((n, node.alias.clone()));
                    }
                }
            }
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
                egui::Window::new(format!("Join {} ➡ {}", alias(aid), alias(bid)))
                    .id(egui::Id::unique(self.id).with("join_win"))
                    .open(&mut open)
                    .collapsible(false)
                    .resizable(false)
                    .show(egui_ctx, |ui| {
                        ui.horizontal(|ui| {
                            ui.label("Type");
                            egui::ComboBox::from_id_salt("qb_join_kind").selected_text(j.kind.label()).show_ui(ui, |ui| {
                                for k in JoinKind::ALL {
                                    if k.supported(dialect) {
                                        ui.selectable_value(&mut j.kind, k, k.label());
                                    }
                                }
                            });
                            if dialect == Dialect::Sqlite {
                                ui.weak("SQLite: INNER and LEFT only");
                            } else if dialect == Dialect::MySql {
                                ui.weak("MySQL has no FULL JOIN");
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
                        if ui.button("➕ Column pair").clicked() {
                            j.pairs.push((a_cols.first().cloned().unwrap_or_default(), b_cols.first().cloned().unwrap_or_default()));
                        }
                        ui.separator();
                        if ui.button(RichText::new("Delete join").color(theme::DANGER)).clicked() {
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
            egui::Window::new("Table alias").id(egui::Id::unique(self.id).with("alias_win")).collapsible(false).resizable(false).show(
                egui_ctx,
                |ui| {
                    let r = ui.text_edit_singleline(&mut text);
                    r.request_focus();
                    ui.horizontal(|ui| {
                        if ui.button("OK").clicked() || (r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter))) {
                            apply = true;
                            keep = false;
                        }
                        if ui.button("Cancel").clicked() {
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
            for (b, label) in [
                (Bottom::Columns, format!("Columns ({})", self.select.len())),
                (Bottom::Where, format!("Where ({})", self.wheres.len())),
                (Bottom::Having, format!("Having ({})", self.havings.len())),
                (Bottom::Sql, "SQL".to_string()),
                (Bottom::Results, "Results".to_string()),
            ] {
                if ui.selectable_label(self.bottom == b, label).clicked() {
                    self.bottom = b;
                }
            }
            for w in sqlgen::warnings(spec) {
                ui.colored_label(theme::WARNING, format!("⚠ {w}"));
            }
        });
        ui.separator();
        match self.bottom {
            Bottom::Columns => self.columns_grid(ui),
            Bottom::Where => self.where_grid(ui),
            Bottom::Having => self.having_grid(ui),
            Bottom::Sql => {
                let mut s = sql;
                egui::ScrollArea::both().auto_shrink([false, false]).show(ui, |ui| {
                    ui.add(egui::TextEdit::multiline(&mut s).code_editor().desired_width(f32::INFINITY).desired_rows(8));
                });
            }
            Bottom::Results => self.results(ui, ctx),
        }
    }

    fn columns_grid(&mut self, ui: &mut egui::Ui) {
        if self.select.is_empty() {
            ui.weak("Tick columns in the tables above to select them. All columns (*) are returned when nothing is ticked.");
        }
        let mut op: Option<RowOp> = None;
        let nodes = &self.nodes;
        let n_rows = self.select.len();
        egui::ScrollArea::both().auto_shrink([false, false]).show(ui, |ui| {
            egui::Grid::new("qb_cols").striped(true).num_columns(9).show(ui, |ui| {
                for h in ["", "Column", "Alias", "Aggregate", "Sort", "Order", "Group by", "", ""] {
                    ui.strong(h);
                }
                ui.end_row();
                for (i, r) in self.select.iter_mut().enumerate() {
                    if ui.small_button("✖").clicked() {
                        op = Some(RowOp::Remove(i));
                    }
                    let alias = nodes.iter().find(|n| n.id == r.node).map(|n| n.alias.as_str()).unwrap_or("?");
                    ui.label(if r.column == "*" { "*".to_string() } else { format!("{alias}.{}", r.column) });
                    ui.add(egui::TextEdit::singleline(&mut r.alias).desired_width(110.0));
                    egui::ComboBox::from_id_salt(("qb_agg", i)).selected_text(r.agg.label()).width(80.0).show_ui(ui, |ui| {
                        for a in Agg::ALL {
                            ui.selectable_value(&mut r.agg, a, a.label());
                        }
                    });
                    egui::ComboBox::from_id_salt(("qb_sort", i)).selected_text(r.sort.label()).width(64.0).show_ui(ui, |ui| {
                        for s in SortDir::ALL {
                            ui.selectable_value(&mut r.sort, s, s.label());
                        }
                    });
                    ui.add_enabled(r.sort != SortDir::None, egui::DragValue::new(&mut r.order).range(0..=99));
                    ui.checkbox(&mut r.group, "");
                    ui.horizontal(|ui| {
                        if ui.add_enabled(i > 0, egui::Button::new("⏶").small()).clicked() {
                            op = Some(RowOp::Up(i));
                        }
                        if ui.add_enabled(i + 1 < n_rows, egui::Button::new("⏷").small()).clicked() {
                            op = Some(RowOp::Down(i));
                        }
                    });
                    if ui.small_button("🗐").on_hover_text("Duplicate (e.g. with another aggregate)").clicked() {
                        op = Some(RowOp::Dup(i));
                    }
                    ui.end_row();
                }
            });
        });
        ui.horizontal(|ui| {
            if ui.add_enabled(!self.nodes.is_empty(), egui::Button::new("➕ COUNT(*)")).clicked() {
                if let Some(first) = self.nodes.first() {
                    self.select.push(SelRow {
                        node: first.id,
                        column: "*".into(),
                        alias: "count".into(),
                        agg: Agg::Count,
                        sort: SortDir::None,
                        order: 0,
                        group: false,
                    });
                }
            }
            if ui.button("Clear columns").clicked() {
                self.select.clear();
            }
        });
        match op {
            Some(RowOp::Remove(i)) => {
                self.select.remove(i);
            }
            Some(RowOp::Up(i)) => self.select.swap(i, i - 1),
            Some(RowOp::Down(i)) => self.select.swap(i, i + 1),
            Some(RowOp::Dup(i)) => {
                let r = &self.select[i];
                let copy = SelRow {
                    node: r.node,
                    column: r.column.clone(),
                    alias: String::new(),
                    agg: r.agg,
                    sort: SortDir::None,
                    order: 0,
                    group: r.group,
                };
                self.select.insert(i + 1, copy);
            }
            None => {}
        }
    }

    fn where_grid(&mut self, ui: &mut egui::Ui) {
        let mut remove = None;
        let nodes = &self.nodes;
        egui::ScrollArea::both().auto_shrink([false, false]).show(ui, |ui| {
            egui::Grid::new("qb_where").striped(true).show(ui, |ui| {
                for (i, w) in self.wheres.iter_mut().enumerate() {
                    if i == 0 {
                        ui.label("WHERE");
                    } else {
                        egui::ComboBox::from_id_salt(("qb_wor", i)).selected_text(if w.or { "OR" } else { "AND" }).width(60.0).show_ui(
                            ui,
                            |ui| {
                                ui.selectable_value(&mut w.or, false, "AND");
                                ui.selectable_value(&mut w.or, true, "OR");
                            },
                        );
                    }
                    column_combo(ui, ("qb_wc", i), nodes, &mut w.node, &mut w.column, false);
                    egui::ComboBox::from_id_salt(("qb_wo", i)).selected_text(w.op.label()).width(90.0).show_ui(ui, |ui| {
                        for o in CmpOp::ALL {
                            ui.selectable_value(&mut w.op, o, o.label());
                        }
                    });
                    ui.add_enabled(
                        w.op.needs_value(),
                        egui::TextEdit::singleline(&mut w.value).desired_width(180.0).hint_text(match w.op {
                            CmpOp::In | CmpOp::NotIn => "a, b, c",
                            CmpOp::Between => "low, high",
                            _ => "value",
                        }),
                    );
                    if ui.small_button("✖").clicked() {
                        remove = Some(i);
                    }
                    ui.end_row();
                }
            });
        });
        if let Some(i) = remove {
            self.wheres.remove(i);
        }
        if ui.add_enabled(!self.nodes.is_empty(), egui::Button::new("➕ Condition")).clicked() {
            if let Some(n) = self.nodes.first() {
                self.wheres.push(WhereRow {
                    node: n.id,
                    column: n.cols.first().map(|c| c.name.clone()).unwrap_or_default(),
                    op: CmpOp::Eq,
                    value: String::new(),
                    or: false,
                });
            }
        }
    }

    fn having_grid(&mut self, ui: &mut egui::Ui) {
        let mut remove = None;
        let nodes = &self.nodes;
        egui::ScrollArea::both().auto_shrink([false, false]).show(ui, |ui| {
            egui::Grid::new("qb_having").striped(true).show(ui, |ui| {
                for (i, w) in self.havings.iter_mut().enumerate() {
                    if i == 0 {
                        ui.label("HAVING");
                    } else {
                        egui::ComboBox::from_id_salt(("qb_hor", i)).selected_text(if w.or { "OR" } else { "AND" }).width(60.0).show_ui(
                            ui,
                            |ui| {
                                ui.selectable_value(&mut w.or, false, "AND");
                                ui.selectable_value(&mut w.or, true, "OR");
                            },
                        );
                    }
                    egui::ComboBox::from_id_salt(("qb_hagg", i)).selected_text(w.agg.label()).width(80.0).show_ui(ui, |ui| {
                        for a in Agg::ALL {
                            ui.selectable_value(&mut w.agg, a, a.label());
                        }
                    });
                    column_combo(ui, ("qb_hc", i), nodes, &mut w.node, &mut w.column, true);
                    egui::ComboBox::from_id_salt(("qb_ho", i)).selected_text(w.op.label()).width(90.0).show_ui(ui, |ui| {
                        for o in CmpOp::ALL {
                            ui.selectable_value(&mut w.op, o, o.label());
                        }
                    });
                    ui.add_enabled(w.op.needs_value(), egui::TextEdit::singleline(&mut w.value).desired_width(180.0));
                    if ui.small_button("✖").clicked() {
                        remove = Some(i);
                    }
                    ui.end_row();
                }
            });
        });
        if let Some(i) = remove {
            self.havings.remove(i);
        }
        if ui.add_enabled(!self.nodes.is_empty(), egui::Button::new("➕ Condition")).clicked() {
            if let Some(n) = self.nodes.first() {
                self.havings.push(HavingRow {
                    node: n.id,
                    column: "*".into(),
                    agg: Agg::Count,
                    op: CmpOp::Gt,
                    value: "1".into(),
                    or: false,
                });
            }
        }
    }

    fn results(&mut self, ui: &mut egui::Ui, ctx: &AppCtx) {
        if self.run.is_running() {
            let secs = self.started.map(|s| s.elapsed().as_secs_f32()).unwrap_or(0.0);
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(format!("Running… {secs:.1}s"));
            });
            ui.ctx().request_repaint_after(Duration::from_millis(200));
            return;
        }
        match &self.result {
            None => {
                ui.weak("Press Run to execute the query.");
            }
            Some(Err(e)) => {
                ui.colored_label(theme::DANGER, e);
            }
            Some(Ok(rs)) => {
                ui.weak(format!(
                    "{} row(s){} in {:.0} ms",
                    rs.rows.len(),
                    if rs.truncated { " (truncated)" } else { "" },
                    self.elapsed.as_secs_f64() * 1000.0
                ));
                grid::result_grid(
                    ui,
                    egui::Id::unique(self.id).with("qb_grid"),
                    rs,
                    &mut self.grid,
                    None,
                    &GridOptions { editable: false, font_size: ctx.settings.font_size, server_sort: None },
                );
            }
        }
    }
}

/// Combo box choosing "alias.column" among all nodes (and `*` when allowed).
fn column_combo(
    ui: &mut egui::Ui,
    salt: impl std::hash::Hash + std::fmt::Debug,
    nodes: &[QbNode],
    node: &mut u32,
    col: &mut String,
    allow_star: bool,
) {
    let alias = nodes.iter().find(|n| n.id == *node).map(|n| n.alias.clone()).unwrap_or_else(|| "?".into());
    let label = if col == "*" { "*".to_string() } else { format!("{alias}.{col}") };
    egui::ComboBox::from_id_salt(salt).selected_text(label).width(170.0).show_ui(ui, |ui| {
        if allow_star && ui.selectable_label(col == "*", "*").clicked() {
            if let Some(n) = nodes.first() {
                *node = n.id;
            }
            *col = "*".into();
        }
        for n in nodes {
            for c in &n.cols {
                if ui.selectable_label(n.id == *node && *col == c.name, format!("{}.{}", n.alias, c.name)).clicked() {
                    *node = n.id;
                    *col = c.name.clone();
                }
            }
        }
    });
}

impl TabView for QueryBuilderTab {
    fn title(&self) -> String {
        format!("Builder · {}", self.database)
    }
    fn icon(&self) -> &'static str {
        "🔧"
    }
    fn server(&self) -> Option<Uuid> {
        Some(self.server.id)
    }

    fn ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        let egui_ctx = ui.ctx().clone();
        if self.catalog.is_none() && !self.load.is_running() && self.load_err.is_none() {
            self.start_load(&egui_ctx);
        }
        if let Some(r) = self.load.take() {
            match r {
                Ok(c) => self.catalog = Some(c),
                Err(e) => self.load_err = Some(e),
            }
        }
        if let Some(out) = self.run.take() {
            self.elapsed = out.elapsed;
            self.result = Some(out.result);
            self.grid = GridState::default();
        }

        let spec = self.spec();
        let sql = generate(&spec);
        self.top_bar(ui, ctx, &sql);
        ui.separator();

        egui::Panel::left("qb_tables").resizable(true).default_size(190.0).show(ui, |ui| {
            self.table_list(ui);
        });
        // Explicit split: the grids below use scroll areas that fill their
        // space, which would push a resizable bottom panel over the canvas.
        egui::CentralPanel::default().show(ui, |ui| {
            let total = ui.available_height();
            let canvas_h = (total * 0.55).max(160.0);
            let w = ui.available_width();
            ui.allocate_ui(egui::vec2(w, canvas_h), |ui| {
                ui.set_min_height(canvas_h);
                self.canvas(ui, ctx);
            });
            ui.separator();
            let rest = ui.available_size();
            ui.allocate_ui(rest, |ui| {
                ui.set_max_height(rest.y);
                self.bottom_panel(ui, ctx, &sql, &spec);
            });
        });
        self.windows(&egui_ctx);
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
