//! ER diagram tab: tables of one or more databases (possibly on different
//! connections), foreign-key and virtual relations, auto layout, SVG / PNG
//! export and saved layouts.

mod file;
pub mod layout;
pub mod model;
mod print;
mod relate;
pub mod svg;

use crate::i18n::tr;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use egui::{Align2, Color32, CornerRadius, FontId, Pos2, Rect, Sense, Shape, Stroke, StrokeKind, Vec2};
use serde::{Deserialize, Serialize};
use sqlvanta_core::db::ddl::{ForeignKeyDef, TableDesign};
use sqlvanta_core::db::meta::{ColumnInfo, ForeignKeyInfo, IndexInfo};
use sqlvanta_core::engine::Dialect;
use sqlvanta_core::msix::StorePackage;
use uuid::Uuid;

use self::layout::{Algo, LNode};
use self::model::{EdgeStyle, EndStyle, HEADER_H, ROW_H};
use self::relate::RelDialog;
use super::designer::DesignerTab;
use super::{Action, AppCtx, Cmd, DraggedTable, ServerHandle, TabView};
use crate::icons::{self, Icon};
use crate::runtime::{self, Task};
use crate::theme;

// ---------------------------------------------------------------------------
// Data model
// ---------------------------------------------------------------------------

/// Identity of a table node: server, database (schema) and table.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct NodeKey {
    pub server: Uuid,
    pub database: String,
    pub table: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColRef {
    pub key: NodeKey,
    pub column: String,
}

/// A relation drawn by the user between any two columns (dashed).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VirtualRel {
    /// The "many" side.
    pub from: ColRef,
    /// The referenced side.
    pub to: ColRef,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileNode {
    #[serde(flatten)]
    pub key: NodeKey,
    pub x: f32,
    pub y: f32,
    /// Size set by dragging the corner.
    #[serde(default)]
    pub size: Option<[f32; 2]>,
    /// Column types shown.
    #[serde(default = "yes")]
    pub types: bool,
    /// `CREATE` statement and design when the file was saved.
    #[serde(default)]
    pub create: String,
    #[serde(default)]
    pub design: Option<TableDesign>,
}

fn yes() -> bool {
    true
}

/// Saved diagram (`.sqlvanta-er.json`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErFile {
    pub version: u32,
    pub nodes: Vec<FileNode>,
    #[serde(default)]
    pub virtuals: Vec<VirtualRel>,
    /// Server names, so a file can be reopened with different connection ids.
    #[serde(default)]
    pub server_names: BTreeMap<Uuid, String>,
    #[serde(default)]
    pub database: String,
}

struct ErCol {
    name: String,
    ty: String,
    pk: bool,
    fk: bool,
    /// Used by a relation (so it stays visible with "keys only").
    keyish: bool,
}

struct ErNode {
    key: NodeKey,
    server_name: String,
    color: [u8; 3],
    is_view: bool,
    cols: Vec<ErCol>,
    visible: Vec<usize>,
    pos: [f32; 2],
    size: [f32; 2],
    user_size: Option<[f32; 2]>,
    types: bool,
}

impl ErNode {
    fn rect(&self) -> [f32; 4] {
        [self.pos[0], self.pos[1], self.size[0], self.size[1]]
    }
    fn subtitle(&self) -> String {
        format!("{} · {}", self.server_name, self.key.database)
    }
    fn title(&self) -> String {
        if self.is_view {
            tr!("{table} (view)", table = self.key.table)
        } else {
            self.key.table.clone()
        }
    }
    fn row_of(&self, col: usize) -> usize {
        self.visible.iter().position(|&c| c == col).unwrap_or(0)
    }
}

#[derive(Default)]
struct DbData {
    cols: BTreeMap<String, Vec<ColumnInfo>>,
    fks: Vec<ForeignKeyInfo>,
    views: HashSet<String>,
    /// Indexes of the tables that take part in a foreign key.
    indexes: HashMap<String, Vec<IndexInfo>>,
    error: Option<String>,
}

impl DbData {
    /// Whether one value of `column` occurs in one row only.
    fn unique(&self, table: &str, column: &str) -> bool {
        let indexed =
            self.indexes.get(table).is_some_and(|v| v.iter().any(|i| i.unique && i.columns.len() == 1 && i.columns[0].name == column));
        indexed
            || self
                .cols
                .get(table)
                .is_some_and(|c| c.iter().filter(|c| c.key.eq_ignore_ascii_case("PRI")).map(|c| c.name.as_str()).eq([column]))
    }
}

struct LoadOut {
    cols: Result<BTreeMap<String, Vec<ColumnInfo>>, String>,
    fks: Result<Vec<ForeignKeyInfo>, String>,
    views: HashSet<String>,
    indexes: HashMap<String, Vec<IndexInfo>>,
}

struct LoadJob {
    server: Uuid,
    db: String,
    task: Task<LoadOut>,
}

struct DbList {
    names: Option<Vec<String>>,
    error: Option<String>,
    task: Task<Result<Vec<String>, String>>,
}

struct PendingAdd {
    server: Uuid,
    db: String,
    /// `None` = every table.
    tables: Option<Vec<String>>,
    pos: HashMap<String, [f32; 2]>,
}

/// One drawn relation: column `ac` of node `a` references column `bc` of `b`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Edge {
    a: usize,
    ac: usize,
    b: usize,
    bc: usize,
    virt: bool,
}

enum Deferred {
    Menu(usize, crate::explorer::ObjCmd),
    Designer(usize, DesignerPage),
    Remove(usize),
    SelectRelated(usize),
}

#[derive(Clone, Copy)]
enum DesignerPage {
    Columns,
    Indexes,
    ForeignKeys,
}

/// What a drag that started on a node is doing.
#[derive(Clone, Copy)]
enum Drag {
    /// Drawing a relation from this column.
    Link(usize, usize),
    Resize,
}

// ---------------------------------------------------------------------------
// Pure helpers
// ---------------------------------------------------------------------------

fn fnv(s: &str) -> usize {
    let mut h: u32 = 0x811c_9dc5;
    for b in s.bytes() {
        h ^= b as u32;
        h = h.wrapping_mul(0x0100_0193);
    }
    h as usize
}

/// Header colour: the connection colour, else one per database.
fn node_color(server_color: Option<[u8; 3]>, db: &str) -> [u8; 3] {
    server_color.unwrap_or(theme::TAG_COLORS[fnv(db) % theme::TAG_COLORS.len()])
}

/// All relations between the tables currently in the diagram: foreign keys
/// (also across databases of one server) and virtual relations. Marks the
/// columns that take part in a relation.
fn build_edges(nodes: &mut [ErNode], store: &BTreeMap<(Uuid, String), DbData>, virtuals: &[VirtualRel]) -> Vec<Edge> {
    let index: HashMap<NodeKey, usize> = nodes.iter().enumerate().map(|(i, n)| (n.key.clone(), i)).collect();
    for n in nodes.iter_mut() {
        for c in &mut n.cols {
            c.keyish = c.pk || c.fk;
        }
    }
    let col_idx = |nodes: &[ErNode], n: usize, name: &str| nodes[n].cols.iter().position(|c| c.name == name);
    let mut edges = Vec::new();
    for ((server, db), data) in store {
        for fk in &data.fks {
            let src = NodeKey { server: *server, database: db.clone(), table: fk.table.clone() };
            let Some(&a) = index.get(&src) else { continue };
            let rdb = if fk.ref_schema.is_empty() { db.clone() } else { fk.ref_schema.clone() };
            let dst = NodeKey { server: *server, database: rdb, table: fk.ref_table.clone() };
            let Some(&b) = index.get(&dst) else { continue };
            for (c, rc) in fk.columns.iter().zip(&fk.ref_columns) {
                if let (Some(ac), Some(bc)) = (col_idx(nodes, a, c), col_idx(nodes, b, rc)) {
                    edges.push(Edge { a, ac, b, bc, virt: false });
                }
            }
        }
    }
    for v in virtuals {
        let (Some(&a), Some(&b)) = (index.get(&v.from.key), index.get(&v.to.key)) else { continue };
        if let (Some(ac), Some(bc)) = (col_idx(nodes, a, &v.from.column), col_idx(nodes, b, &v.to.column)) {
            edges.push(Edge { a, ac, b, bc, virt: true });
        }
    }
    for e in &edges {
        nodes[e.a].cols[e.ac].keyish = true;
        nodes[e.b].cols[e.bc].keyish = true;
    }
    edges
}

/// Crop an RGBA buffer. Coordinates are clamped to the image.
pub fn crop_rgba(raw: &[u8], size: [usize; 2], x0: usize, y0: usize, x1: usize, y1: usize) -> Option<(Vec<u8>, u32, u32)> {
    let (x1, y1) = (x1.min(size[0]), y1.min(size[1]));
    if x0 >= x1 || y0 >= y1 || raw.len() < size[0] * size[1] * 4 {
        return None;
    }
    let mut out = Vec::with_capacity((x1 - x0) * (y1 - y0) * 4);
    for y in y0..y1 {
        let start = (y * size[0] + x0) * 4;
        out.extend_from_slice(&raw[start..start + (x1 - x0) * 4]);
    }
    Some((out, (x1 - x0) as u32, (y1 - y0) as u32))
}

pub fn encode_png(rgba: &[u8], w: u32, h: u32) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, w, h);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().map_err(|e| e.to_string())?;
        writer.write_image_data(rgba).map_err(|e| e.to_string())?;
    }
    Ok(out)
}

const MIN_W: f32 = 120.0;
/// Width the header icons take.
const ICONS_W: f32 = 70.0;

/// Icons on a table's header, right to left: what they are, their tooltip and
/// the designer page they open (`None` shows or hides the column types).
fn header_icons(view: bool) -> Vec<(Icon, &'static str, Option<DesignerPage>)> {
    let mut v = vec![(Icon::Text, tr("Names only, or names and types"), None)];
    if !view {
        v.push((Icon::TableKey, tr("Foreign keys"), Some(DesignerPage::ForeignKeys)));
        v.push((Icon::Index, tr("Indexes"), Some(DesignerPage::Indexes)));
        v.push((Icon::TableEdit, tr("Alter table"), Some(DesignerPage::Columns)));
    }
    v
}

/// A name in as many lines as fit `space`, in the largest size that shows all
/// of it.
fn name_in(painter: &egui::Painter, name: &str, space: Vec2, color: Color32) -> Arc<egui::Galley> {
    let mut sizes = [13.0, 11.0, 9.5, 8.0, 7.0, 6.0].into_iter().peekable();
    loop {
        let size = sizes.next().unwrap_or(6.0);
        let mut job = egui::text::LayoutJob::simple(name.to_string(), FontId::proportional(size), color, space.x.max(8.0));
        job.halign = egui::Align::Center;
        job.wrap.max_rows = ((space.y / (size * 1.33)) as usize).max(1);
        let galley = painter.layout_job(job);
        // A line that ends inside a word reads worse than a smaller size.
        let broken = galley.rows.iter().rev().skip(1).any(|r| !r.text().ends_with(['_', ' ', '-', '.']));
        if (!galley.elided && !broken) || sizes.peek().is_none() {
            return galley;
        }
    }
}

/// Text on one line, vertically centred at `at` and shortened with "…" to
/// `width`. Returns the width used.
fn elided(painter: &egui::Painter, at: Pos2, text: String, font: FontId, color: Color32, width: f32) -> f32 {
    let mut job = egui::text::LayoutJob::simple_singleline(text, font, color);
    job.wrap = egui::text::TextWrapping::truncate_at_width(width.max(1.0));
    let galley = painter.layout_job(job);
    let size = galley.size();
    painter.galley(at - Vec2::new(0.0, size.y / 2.0), galley, color);
    size.x
}

fn icon_rect(node: Rect, zoom: f32, slot: usize) -> Rect {
    let size = 14.0 * zoom;
    let min = Pos2::new(node.max.x - (slot as f32 + 1.0) * (size + 2.0 * zoom) - 2.0 * zoom, node.min.y + 5.0 * zoom);
    Rect::from_min_size(min, Vec2::splat(size))
}

// ---------------------------------------------------------------------------
// The tab
// ---------------------------------------------------------------------------

pub struct ErTab {
    server: ServerHandle,
    database: String,
    id: Uuid,

    nodes: Vec<ErNode>,
    store: BTreeMap<(Uuid, String), DbData>,
    loads: Vec<LoadJob>,
    pending: Vec<PendingAdd>,
    virtuals: Vec<VirtualRel>,
    db_lists: HashMap<Uuid, DbList>,

    // view
    pan: Vec2,
    zoom: f32,
    selected: BTreeSet<usize>,
    want_fit: bool,
    /// Canvas size the view was last fitted to, while the user has not moved it.
    fitted: Option<Vec2>,
    fitted_view: Option<(f32, Vec2)>,
    canvas_rect: Rect,

    // options
    show_types: bool,
    keys_only: bool,
    edge_style: EdgeStyle,
    end_style: EndStyle,
    algo: Algo,
    clusters: bool,

    // virtual relation drawing
    link_mode: bool,
    link_src: Option<(usize, usize)>,

    // add panel
    add_open: bool,
    add_server: Option<Uuid>,
    add_db: Option<String>,
    add_filter: String,
    add_checked: BTreeSet<String>,

    exporting: Task<Result<PathBuf, String>>,
    /// Layout file to load on the next frame (a recent file).
    open_file: Option<std::path::PathBuf>,

    drag: Option<Drag>,
    /// The relation that was right-clicked.
    menu_edge: Option<Edge>,
    rel: Option<RelDialog>,
    /// Sizes and view options of tables about to be added again.
    restore: HashMap<NodeKey, (Option<[f32; 2]>, bool)>,

    // layout file
    modified: bool,
    file_path: Option<PathBuf>,
    recent: Option<Vec<PathBuf>>,
    saving: Task<Result<PathBuf, String>>,
    opening: Task<Result<file::Check, String>>,
    sync: Option<Sync>,
    print: Option<print::PageSetup>,
}

/// The "layout is out of sync" dialog.
struct Sync {
    check: file::Check,
    /// Where missing tables are created.
    database: String,
    /// Statements awaiting approval.
    sql: Option<(Vec<String>, bool)>,
    run: Task<Result<(), String>>,
    plan: Task<Result<Vec<String>, String>>,
    error: Option<String>,
}

impl ErTab {
    pub fn new(server: ServerHandle, database: String) -> Self {
        let pending = vec![PendingAdd { server: server.id, db: database.clone(), tables: None, pos: HashMap::new() }];
        Self {
            add_server: Some(server.id),
            add_db: Some(database.clone()),
            server,
            database,
            id: Uuid::new_v4(),
            nodes: Vec::new(),
            store: BTreeMap::new(),
            loads: Vec::new(),
            pending,
            virtuals: Vec::new(),
            db_lists: HashMap::new(),
            pan: Vec2::ZERO,
            zoom: 1.0,
            selected: BTreeSet::new(),
            want_fit: true,
            fitted: None,
            fitted_view: None,
            canvas_rect: Rect::NOTHING,
            show_types: true,
            keys_only: false,
            edge_style: EdgeStyle::Orthogonal,
            end_style: EndStyle::Numbers,
            algo: Algo::Layered,
            clusters: true,
            link_mode: false,
            link_src: None,
            add_open: false,
            add_filter: String::new(),
            add_checked: BTreeSet::new(),
            exporting: Task::idle(),
            open_file: None,
            drag: None,
            menu_edge: None,
            rel: None,
            restore: HashMap::new(),
            modified: false,
            file_path: None,
            recent: None,
            saving: Task::idle(),
            opening: Task::idle(),
            sync: None,
            print: None,
        }
    }

    /// Open a saved layout once the tab is shown.
    pub fn with_layout(mut self, path: std::path::PathBuf) -> Self {
        self.pending.clear();
        self.open_file = Some(path);
        self
    }

    fn handle(&self, ctx: &AppCtx, id: Uuid) -> Option<ServerHandle> {
        ctx.servers.get(&id).cloned().or_else(|| (id == self.server.id).then(|| self.server.clone()))
    }

    // ---- loading ---------------------------------------------------------

    fn ensure_load(&mut self, egui_ctx: &egui::Context, h: &ServerHandle, db: &str) {
        let key = (h.id, db.to_string());
        if self.store.contains_key(&key) || self.loads.iter().any(|l| l.server == h.id && l.db == db) {
            return;
        }
        let session = h.session.clone();
        let dbn = db.to_string();
        let task = runtime::spawn(egui_ctx, async move {
            let mut conn = match session.conn().await {
                Ok(c) => c,
                Err(e) => {
                    let m = e.to_string();
                    return LoadOut { cols: Err(m.clone()), fks: Err(m), views: HashSet::new(), indexes: HashMap::new() };
                }
            };
            let cols = conn.all_columns(&dbn).await.map_err(|e| e.to_string());
            let fks = conn.all_foreign_keys(&dbn).await.map_err(|e| e.to_string());
            let views = conn.list_objects(&dbn).await.map(|o| o.views.into_iter().collect()).unwrap_or_default();
            let mut indexes = HashMap::new();
            let related: BTreeSet<&str> = fks.iter().flatten().flat_map(|f| [f.table.as_str(), f.ref_table.as_str()]).collect();
            for t in related {
                if let Ok(i) = conn.indexes(&dbn, t).await {
                    indexes.insert(t.to_string(), i);
                }
            }
            LoadOut { cols, fks, views, indexes }
        });
        self.loads.push(LoadJob { server: h.id, db: db.to_string(), task });
    }

    fn ensure_db_list(&mut self, egui_ctx: &egui::Context, h: &ServerHandle) {
        if self.db_lists.contains_key(&h.id) {
            return;
        }
        let session = h.session.clone();
        let task = runtime::spawn(egui_ctx, async move {
            let mut conn = session.conn().await.map_err(|e| e.to_string())?;
            conn.list_databases().await.map(|l| l.into_iter().map(|d| d.name).collect()).map_err(|e| e.to_string())
        });
        self.db_lists.insert(h.id, DbList { names: None, error: None, task });
    }

    fn poll(&mut self) {
        let mut i = 0;
        while i < self.loads.len() {
            if let Some(out) = self.loads[i].task.take() {
                let job = self.loads.remove(i);
                let mut data = DbData::default();
                match out.cols {
                    Ok(c) => {
                        data.cols = c;
                        data.fks = out.fks.unwrap_or_default();
                        data.views = out.views;
                        data.indexes = out.indexes;
                    }
                    Err(e) => data.error = Some(e),
                }
                self.store.insert((job.server, job.db), data);
            } else {
                i += 1;
            }
        }
        for l in self.db_lists.values_mut() {
            if let Some(r) = l.task.take() {
                match r {
                    Ok(n) => l.names = Some(n),
                    Err(e) => l.error = Some(e),
                }
            }
        }
    }

    fn process_pending(&mut self, ctx: &mut AppCtx, egui_ctx: &egui::Context) {
        if self.pending.is_empty() {
            return;
        }
        let pend = std::mem::take(&mut self.pending);
        let mut keep = Vec::new();
        let was_empty = self.nodes.is_empty();
        let mut unplaced: Vec<usize> = Vec::new();
        let mut placed_any = false;
        for p in pend {
            let Some(h) = self.handle(ctx, p.server) else {
                ctx.toasts.warn(tr("A server of the diagram is not connected"));
                continue;
            };
            let Some(data) = self.store.get(&(p.server, p.db.clone())) else {
                self.ensure_load(egui_ctx, &h, &p.db);
                keep.push(p);
                continue;
            };
            if let Some(e) = &data.error {
                ctx.toasts.error(tr!("Could not load {db}: {e}", db = p.db, e = e));
                continue;
            }
            let tables: Vec<String> = match &p.tables {
                Some(t) => t.clone(),
                None => data.cols.keys().cloned().collect(),
            };
            let color = node_color(h.color, &p.db);
            for t in tables {
                let key = NodeKey { server: p.server, database: p.db.clone(), table: t.clone() };
                if self.nodes.iter().any(|n| n.key == key) {
                    continue;
                }
                let Some(cols) = data.cols.get(&t) else { continue };
                let fk_cols: HashSet<&str> =
                    data.fks.iter().filter(|f| f.table == t).flat_map(|f| f.columns.iter().map(|c| c.as_str())).collect();
                let cols: Vec<ErCol> = cols
                    .iter()
                    .map(|c| ErCol {
                        name: c.name.clone(),
                        ty: c.column_type.clone(),
                        pk: c.key.eq_ignore_ascii_case("PRI"),
                        fk: fk_cols.contains(c.name.as_str()),
                        keyish: false,
                    })
                    .collect();
                let pos = p.pos.get(&t).copied();
                let (user_size, types) = self.restore.remove(&key).unwrap_or((None, self.show_types));
                self.nodes.push(ErNode {
                    user_size,
                    types,
                    key,
                    server_name: h.name.clone(),
                    color,
                    is_view: data.views.contains(&t),
                    cols,
                    visible: Vec::new(),
                    pos: pos.unwrap_or([0.0, 0.0]),
                    size: [150.0, 60.0],
                });
                if pos.is_none() {
                    unplaced.push(self.nodes.len() - 1);
                } else {
                    placed_any = true;
                }
            }
        }
        self.pending = keep;
        if unplaced.is_empty() {
            if placed_any {
                self.want_fit = true;
            }
            return;
        }
        self.refresh();
        if was_empty && !placed_any {
            self.auto_layout();
        } else {
            // Put new tables in a grid to the right of the existing ones.
            let existing: Vec<usize> = (0..self.nodes.len()).filter(|i| !unplaced.contains(i)).collect();
            let (mut right, mut top) = (0.0f32, f32::MAX);
            for &i in &existing {
                right = right.max(self.nodes[i].pos[0] + self.nodes[i].size[0]);
                top = top.min(self.nodes[i].pos[1]);
            }
            if existing.is_empty() {
                right = -layout::GAP_X;
                top = 0.0;
            }
            let sizes: Vec<[f32; 2]> = unplaced.iter().map(|&i| self.nodes[i].size).collect();
            let pos = layout::grid_place(&sizes);
            for (k, &i) in unplaced.iter().enumerate() {
                self.nodes[i].pos = [right + layout::GAP_X + pos[k][0], top + pos[k][1]];
            }
            self.want_fit = true;
        }
    }

    // ---- geometry --------------------------------------------------------

    /// Recompute relations, visible rows and node sizes.
    fn refresh(&mut self) -> Vec<Edge> {
        let edges = build_edges(&mut self.nodes, &self.store, &self.virtuals);
        for n in &mut self.nodes {
            n.visible = (0..n.cols.len()).filter(|&i| !self.keys_only || n.cols[i].keyish).collect();
            let rows: Vec<(&str, &str)> = n.visible.iter().map(|&i| (n.cols[i].name.as_str(), n.cols[i].ty.as_str())).collect();
            n.size = model::node_size(&n.title(), &n.subtitle(), &rows, n.types);
            // Room for the icons in the header.
            n.size[0] = n.size[0].max(model::text_w(&n.title()) * 1.08 + 28.0 + ICONS_W);
            if let Some([w, h]) = n.user_size {
                n.size = [w.max(MIN_W), h.max(HEADER_H + ROW_H)];
            }
        }
        edges
    }

    fn group_ids(&self) -> Vec<usize> {
        let groups: BTreeSet<(Uuid, &str)> = self.nodes.iter().map(|n| (n.key.server, n.key.database.as_str())).collect();
        let groups: Vec<(Uuid, &str)> = groups.into_iter().collect();
        self.nodes.iter().map(|n| groups.iter().position(|g| *g == (n.key.server, n.key.database.as_str())).unwrap_or(0)).collect()
    }

    fn lnodes(&self) -> Vec<LNode> {
        let groups = self.group_ids();
        self.nodes.iter().zip(&groups).map(|(n, &g)| LNode { w: n.size[0], h: n.size[1], group: g }).collect()
    }

    fn auto_layout(&mut self) {
        let edges = self.refresh();
        let ln = self.lnodes();
        let e: Vec<(usize, usize)> = edges.iter().map(|e| (e.a, e.b)).collect();
        let pos = layout::layout(&ln, &e, self.algo, self.clusters);
        for (n, p) in self.nodes.iter_mut().zip(pos) {
            n.pos = p;
        }
        self.want_fit = true;
    }

    fn bounds(&self) -> Option<Rect> {
        let mut r: Option<Rect> = None;
        for n in &self.nodes {
            let nr = Rect::from_min_size(Pos2::new(n.pos[0], n.pos[1]), Vec2::new(n.size[0], n.size[1]));
            r = Some(r.map_or(nr, |r| r.union(nr)));
        }
        r.map(|r| if self.clusters { r.expand(layout::CLUSTER_PAD + layout::CLUSTER_LABEL) } else { r.expand(10.0) })
    }

    fn fit(&mut self, canvas: Rect, max_zoom: f32) {
        self.fitted = Some(canvas.size());
        let Some(b) = self.bounds() else { return };
        let avail = canvas.shrink(20.0).size();
        let z = (avail.x / b.width().max(1.0)).min(avail.y / b.height().max(1.0)).clamp(0.05, max_zoom);
        self.zoom = z;
        self.pan = (canvas.size() - b.size() * z) / 2.0 - b.min.to_vec2() * z;
    }

    fn cluster_list(&self) -> Vec<(String, [f32; 4], [u8; 3])> {
        let groups = self.group_ids();
        let ln = self.lnodes();
        let pos: Vec<[f32; 2]> = self.nodes.iter().map(|n| n.pos).collect();
        let rects = layout::cluster_rects(&ln, &pos);
        // A frame around everything would say nothing.
        if rects.len() < 2 {
            return Vec::new();
        }
        rects
            .into_iter()
            .filter_map(|(g, r)| {
                let n = self.nodes.iter().zip(&groups).find(|(_, &gg)| gg == g).map(|(n, _)| n)?;
                Some((format!("{} · {}", n.server_name, n.key.database), r, n.color))
            })
            .collect()
    }

    // ---- export ----------------------------------------------------------

    fn scene(&mut self, dark: bool) -> svg::Scene {
        let edges = self.refresh();
        let nodes = self
            .nodes
            .iter()
            .map(|n| svg::SceneNode {
                title: n.title(),
                subtitle: n.subtitle(),
                color: n.color,
                rect: n.rect(),
                rows: n
                    .visible
                    .iter()
                    .map(|&i| svg::SceneRow {
                        name: n.cols[i].name.clone(),
                        ty: n.types.then(|| n.cols[i].ty.clone()),
                        pk: n.cols[i].pk,
                        fk: n.cols[i].fk,
                    })
                    .take(((n.size[1] - HEADER_H) / ROW_H) as usize)
                    .collect(),
            })
            .collect();
        let edges = edges
            .iter()
            .map(|e| {
                let (a_one, b_one) = self.ones(e);
                svg::SceneEdge { route: self.route(e), dashed: e.virt, a_one, b_one }
            })
            .collect();
        let clusters = if self.clusters {
            self.cluster_list().into_iter().map(|(label, rect, color)| svg::SceneCluster { label, rect, color }).collect()
        } else {
            Vec::new()
        };
        svg::Scene { nodes, edges, clusters, end_style: self.end_style, dark }
    }

    fn export_svg(&mut self, ctx: &mut AppCtx) {
        let doc = svg::render(&self.scene(ctx.dark));
        if let Some(p) = crate::devshot::save_dialog(rfd::FileDialog::new().add_filter("SVG", &["svg"]), "diagram.svg") {
            match std::fs::write(&p, doc) {
                Ok(()) => ctx.toasts.success(tr!("Saved {path}", path = p.display())),
                Err(e) => ctx.toasts.error(tr!("Could not save SVG: {e}", e = e)),
            }
        }
    }

    // ---- save / load -----------------------------------------------------

    fn to_file(&self) -> ErFile {
        ErFile {
            version: 2,
            database: self.database.clone(),
            nodes: self
                .nodes
                .iter()
                .map(|n| FileNode {
                    key: n.key.clone(),
                    x: n.pos[0],
                    y: n.pos[1],
                    size: n.user_size,
                    types: n.types,
                    create: String::new(),
                    design: None,
                })
                .collect(),
            virtuals: self.virtuals.clone(),
            server_names: self.nodes.iter().map(|n| (n.key.server, n.server_name.clone())).collect(),
        }
    }

    fn servers(&self, ctx: &AppCtx) -> HashMap<Uuid, ServerHandle> {
        let mut m: HashMap<Uuid, ServerHandle> =
            ctx.servers.iter().filter(|s| s.1.session.kind().is_sql()).map(|(k, v)| (*k, v.clone())).collect();
        m.entry(self.server.id).or_insert_with(|| self.server.clone());
        m
    }

    fn save_layout(&mut self, ctx: &mut AppCtx, egui: &egui::Context, choose: bool) {
        let path = match self.file_path.clone().filter(|_| !choose) {
            Some(p) => p,
            None => {
                let dialog = rfd::FileDialog::new().add_filter(tr("Schema design"), &["json"]);
                let Some(p) = crate::devshot::save_dialog(dialog, "diagram.sqlvanta-er.json") else { return };
                p
            }
        };
        self.modified = false;
        self.saving = runtime::spawn(egui, file::save(path, self.to_file(), self.servers(ctx)));
    }

    fn open_layout(&mut self, ctx: &mut AppCtx, egui: &egui::Context, path: Option<PathBuf>) {
        let pick = || crate::devshot::open_dialog(rfd::FileDialog::new().add_filter(tr("Schema design"), &["json"]));
        if let Some(p) = path.or_else(pick) {
            self.opening = runtime::spawn(egui, file::open(p, self.servers(ctx)));
        }
    }

    fn apply_file(&mut self, ctx: &mut AppCtx, file: ErFile) {
        let mut skipped = 0;
        let mut batches: BTreeMap<(Uuid, String), PendingAdd> = BTreeMap::new();
        self.restore.clear();
        for n in &file.nodes {
            if self.handle(ctx, n.key.server).is_none() {
                skipped += 1;
                continue;
            }
            let b = batches.entry((n.key.server, n.key.database.clone())).or_insert_with(|| PendingAdd {
                server: n.key.server,
                db: n.key.database.clone(),
                tables: Some(Vec::new()),
                pos: HashMap::new(),
            });
            if let Some(t) = b.tables.as_mut() {
                t.push(n.key.table.clone());
            }
            b.pos.insert(n.key.table.clone(), [n.x, n.y]);
            self.restore.insert(n.key.clone(), (n.size, n.types));
        }
        self.nodes.clear();
        self.store.clear();
        self.loads.clear();
        self.selected.clear();
        self.link_src = None;
        self.virtuals = file.virtuals;
        self.pending = batches.into_values().collect();
        self.modified = false;
        if skipped > 0 {
            ctx.toasts.warn(trn!(
                "{skipped} table(s) skipped: their connection is not open",
                "{skipped} table(s) skipped: their connection is not open",
                skipped,
                skipped = skipped
            ));
        }
    }

    /// Read the tables again, keeping the layout.
    fn reload(&mut self) {
        let mut batches: BTreeMap<(Uuid, String), PendingAdd> = BTreeMap::new();
        for n in &self.nodes {
            let b = batches.entry((n.key.server, n.key.database.clone())).or_insert_with(|| PendingAdd {
                server: n.key.server,
                db: n.key.database.clone(),
                tables: Some(Vec::new()),
                pos: HashMap::new(),
            });
            if let Some(t) = b.tables.as_mut() {
                t.push(n.key.table.clone());
            }
            b.pos.insert(n.key.table.clone(), n.pos);
            self.restore.insert(n.key.clone(), (n.user_size, n.types));
        }
        self.nodes.clear();
        self.store.clear();
        self.loads.clear();
        self.selected.clear();
        self.link_src = None;
        self.pending.extend(batches.into_values());
    }

    /// Add one table of `server` at a point of the diagram.
    fn add_table(&mut self, server: Uuid, db: String, table: String, pos: Option<[f32; 2]>) {
        if self.nodes.iter().any(|n| n.key.server == server && n.key.database == db && n.key.table == table) {
            return;
        }
        let pos = pos.map(|p| HashMap::from([(table.clone(), p)])).unwrap_or_default();
        self.pending.push(PendingAdd { server, db, tables: Some(vec![table]), pos });
        self.modified = true;
    }

    // ---- relations -------------------------------------------------------

    fn route(&self, e: &Edge) -> model::Route {
        let (a, b) = (&self.nodes[e.a], &self.nodes[e.b]);
        // Rows cut off by a resized box end at its bottom edge.
        let y = |n: &ErNode, c: usize| model::row_center_y(n.pos[1], n.row_of(c)).min(n.pos[1] + n.size[1] - 4.0);
        model::route(a.rect(), y(a, e.ac), b.rect(), y(b, e.bc), self.edge_style)
    }

    /// Whether each end of a relation is its "one" side.
    fn ones(&self, e: &Edge) -> (bool, bool) {
        let one = |n: usize, c: usize| {
            let k = &self.nodes[n].key;
            self.store.get(&(k.server, k.database.clone())).is_some_and(|d| d.unique(&k.table, &self.nodes[n].cols[c].name))
        };
        // The referenced side is one row by definition.
        (one(e.a, e.ac), one(e.b, e.bc) || !e.virt)
    }

    /// The foreign key a drawn line stands for.
    fn foreign_key(&self, e: &Edge) -> Option<ForeignKeyDef> {
        let (a, b) = (&self.nodes[e.a], &self.nodes[e.b]);
        let data = self.store.get(&(a.key.server, a.key.database.clone()))?;
        let f = data.fks.iter().find(|f| {
            f.table == a.key.table
                && f.ref_table == b.key.table
                && f.columns.iter().zip(&f.ref_columns).any(|(c, r)| *c == a.cols[e.ac].name && *r == b.cols[e.bc].name)
        })?;
        Some(ForeignKeyDef {
            name: f.name.clone(),
            columns: f.columns.clone(),
            ref_schema: f.ref_schema.clone(),
            ref_table: f.ref_table.clone(),
            ref_columns: f.ref_columns.clone(),
            on_delete: f.on_delete.clone(),
            on_update: f.on_update.clone(),
            original_name: Some(f.name.clone()),
        })
    }

    /// A line was drawn from a child column to a parent table.
    fn link(&mut self, ctx: &mut AppCtx, (a, ac): (usize, usize), b: usize, bc: Option<usize>, virt: bool) {
        // Dropped on the header: the primary key, else the first unique column.
        let bc = bc.or_else(|| {
            let n = &self.nodes[b];
            let data = self.store.get(&(n.key.server, n.key.database.clone()))?;
            n.cols.iter().position(|c| c.pk).or_else(|| n.cols.iter().position(|c| data.unique(&n.key.table, &c.name)))
        });
        let Some(bc) = bc else {
            ctx.toasts.warn(tr("The table has no primary key: drop the line on a column"));
            return;
        };
        if (a, ac) == (b, bc) {
            return;
        }
        let (from, to) = (self.nodes[a].key.clone(), self.nodes[b].key.clone());
        let (fc, tc) = (self.nodes[a].cols[ac].name.clone(), self.nodes[b].cols[bc].name.clone());
        let Some(h) = self.handle(ctx, from.server) else { return };
        let dialect = h.session.dialect();
        let real = !virt
            && from.server == to.server
            && (from.database == to.database || matches!(dialect, Dialect::MySql | Dialect::Postgres | Dialect::Oracle));
        if !real {
            if !virt {
                ctx.toasts.info(tr("A foreign key cannot reach there; added as a virtual relation"));
            }
            let rel = VirtualRel { from: ColRef { key: from, column: fc }, to: ColRef { key: to, column: tc } };
            if !self.virtuals.contains(&rel) {
                self.virtuals.push(rel);
                self.modified = true;
            }
            return;
        }
        let ref_schema = if from.database == to.database { String::new() } else { to.database.clone() };
        let fk = ForeignKeyDef { columns: vec![fc], ref_schema, ref_table: to.table, ref_columns: vec![tc], ..Default::default() };
        self.rel = Some(RelDialog::create(h, from.database, from.table, fk));
    }

    /// Menu of a right-clicked relation.
    fn edge_menu(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx, e: Edge) {
        let (from, to) = (&self.nodes[e.a], &self.nodes[e.b]);
        let (fk_col, pk_col) = (&from.cols[e.ac].name, &to.cols[e.bc].name);
        ui.label(egui::RichText::new(format!("{}.{fk_col} ➡ {}.{pk_col}", from.key.table, to.key.table)).strong());
        if e.virt {
            if ui.button(tr("Remove virtual relation")).clicked() {
                let rel = VirtualRel {
                    from: ColRef { key: from.key.clone(), column: fk_col.clone() },
                    to: ColRef { key: to.key.clone(), column: pk_col.clone() },
                };
                self.virtuals.retain(|v| *v != rel);
                self.modified = true;
                ui.close();
            }
            return;
        }
        let key = from.key.clone();
        let Some(h) = self.handle(ctx, key.server) else { return };
        let rw = !h.session.profile().read_only;
        let (edit, drop) = (
            ui.add_enabled(rw, egui::Button::new(tr("Edit relationship…"))).clicked(),
            ui.add_enabled(rw, egui::Button::new(tr("Drop relationship…"))).clicked(),
        );
        if edit || drop {
            if let Some(fk) = self.foreign_key(&e) {
                self.rel = Some(if edit {
                    RelDialog::edit(h, key.database, key.table, fk)
                } else {
                    RelDialog::drop_key(ui.ctx(), h, key.database, key.table, fk)
                });
            }
            ui.close();
        }
    }

    fn open_designer(&mut self, ctx: &mut AppCtx, server: Uuid, db: String, table: Option<String>, page: DesignerPage) {
        let Some(h) = self.handle(ctx, server) else { return };
        let mut tab = DesignerTab::open(h, db, table);
        match page {
            DesignerPage::Columns => {}
            DesignerPage::Indexes => tab = tab.on_indexes(),
            DesignerPage::ForeignKeys => tab = tab.on_foreign_keys(),
        }
        ctx.push(Action::OpenTab(Box::new(tab)));
    }

    fn print_to_html(&mut self, ctx: &mut AppCtx, egui: &egui::Context, setup: print::PageSetup) {
        let scene = self.scene(false);
        let html = print::html(&scene, setup, &tr!("Schema of {database}", database = self.database));
        let dir = ctx.data_dir.join("print");
        let path = dir.join("schema.html");
        match std::fs::create_dir_all(&dir).and_then(|()| std::fs::write(&path, html)) {
            Ok(()) => {
                // The browser is outside a Store package.
                let path = StorePackage::current().map_or(path.clone(), |p| p.outside(&path));
                let url = path.display().to_string().replace('\\', "/").replace(' ', "%20").replace('#', "%23");
                egui.open_url(egui::OpenUrl::new_tab(format!("file:///{}", url.trim_start_matches('/'))));
                ctx.toasts.info(tr!("Opened {path} to print from the browser", path = path.display()));
            }
            Err(e) => ctx.toasts.error(tr!("Could not write the page: {e}", e = e)),
        }
    }

    // ---- dialogs ---------------------------------------------------------

    fn poll_files(&mut self, ctx: &mut AppCtx) {
        if let Some(r) = self.saving.take() {
            match r {
                Ok(p) => {
                    let list = self.recent.get_or_insert_with(|| file::recent(ctx.data_dir));
                    file::remember(ctx.data_dir, list, &p);
                    ctx.toasts.success(tr!("Saved {path}", path = p.display()));
                    self.file_path = Some(p);
                }
                Err(e) => {
                    self.modified = true;
                    ctx.toasts.error(e);
                }
            }
        }
        if let Some(r) = self.opening.take() {
            match r {
                Ok(check) => {
                    let list = self.recent.get_or_insert_with(|| file::recent(ctx.data_dir));
                    file::remember(ctx.data_dir, list, &check.path);
                    self.file_path = Some(check.path.clone());
                    if check.missing.is_empty() && check.differing.is_empty() {
                        self.apply_file(ctx, check.file);
                    } else {
                        self.sync = Some(Sync {
                            database: self.database.clone(),
                            check,
                            sql: None,
                            run: Task::idle(),
                            plan: Task::idle(),
                            error: None,
                        });
                    }
                }
                Err(e) => ctx.toasts.error(e),
            }
        }
    }

    fn sync_dialog(&mut self, ctx: &mut AppCtx, egui: &egui::Context) {
        let Some(mut sync) = self.sync.take() else { return };
        if let Some(r) = sync.plan.take() {
            match r {
                Ok(v) if v.is_empty() => sync.error = Some(tr("The file holds no definitions for these tables").into()),
                Ok(v) => sync.sql = sync.sql.take().map(|(_, create)| (v, create)),
                Err(e) => {
                    sync.sql = None;
                    sync.error = Some(e);
                }
            }
        }
        let mut update = false;
        if let Some(r) = sync.run.take() {
            match r {
                Ok(()) => {
                    // Created tables are now where the user asked for them.
                    if sync.sql.as_ref().is_some_and(|s| s.1) {
                        for n in &mut sync.check.file.nodes {
                            if sync.check.missing.contains(&n.key) {
                                n.key.database = sync.database.clone();
                            }
                        }
                        ctx.push(Action::Refresh { server: self.server.id, database: Some(sync.database.clone()) });
                    }
                    ctx.toasts.success(tr("Database changed"));
                    update = true;
                }
                Err(e) => sync.error = Some(e),
            }
        }
        let read_only = self.server.session.profile().read_only;
        let names = self.db_lists.get(&self.server.id).and_then(|l| l.names.clone()).unwrap_or_default();
        self.ensure_db_list(egui, &self.server.clone());
        let mut keep = true;
        let mut start: Option<bool> = None;
        egui::Modal::new(egui::Id::unique(self.id).with("sync")).show(egui, |ui| {
            ui.set_width(560.0);
            ui.heading(tr("Layout is out of sync"));
            ui.label(tr("The tables in the database differ from the ones in this file."));
            let list = |ui: &mut egui::Ui, title: &str, v: &[NodeKey]| {
                if !v.is_empty() {
                    ui.label(egui::RichText::new(title).strong());
                    let names: Vec<String> = v.iter().map(|k| format!("{}.{}", k.database, k.table)).collect();
                    egui::ScrollArea::vertical().id_salt(title).max_height(90.0).show(ui, |ui| ui.label(names.join(", ")));
                }
            };
            list(ui, tr("Not in the database"), &sync.check.missing);
            list(ui, tr("Changed since the file was saved"), &sync.check.differing);
            ui.add_space(6.0);
            if let Some((sql, _)) = &sync.sql {
                if sql.is_empty() {
                    ui.spinner();
                } else {
                    let text = sql.iter().map(|s| format!("{s};")).collect::<Vec<_>>().join("\n");
                    egui::ScrollArea::vertical().id_salt("sync-sql").max_height(220.0).show(ui, |ui| {
                        ui.add(egui::TextEdit::multiline(&mut text.as_str()).font(egui::TextStyle::Monospace).desired_width(f32::INFINITY));
                    });
                }
            } else {
                if !sync.check.missing.is_empty() {
                    ui.horizontal(|ui| {
                        ui.label(tr("Create missing tables in"));
                        egui::ComboBox::from_id_salt("sync-db").selected_text(sync.database.clone()).show_ui(ui, |ui| {
                            for n in &names {
                                ui.selectable_value(&mut sync.database, n.clone(), n);
                            }
                        });
                        if ui.add_enabled(!read_only, egui::Button::new(tr("Create…"))).clicked() {
                            start = Some(true);
                        }
                    });
                }
                if !sync.check.differing.is_empty()
                    && ui.add_enabled(!read_only, egui::Button::new(tr("Change tables to match the layout…"))).clicked()
                {
                    start = Some(false);
                }
            }
            if let Some(e) = &sync.error {
                ui.colored_label(theme::danger(), e);
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if sync.run.is_running() {
                    ui.spinner();
                } else if let Some((sql, _)) = sync.sql.clone().filter(|s| !s.0.is_empty()) {
                    if ui.button(tr("Run")).clicked() {
                        let session = self.server.session.clone();
                        sync.error = None;
                        sync.run = runtime::spawn(ui.ctx(), async move {
                            let mut conn = session.conn().await.map_err(|e| e.to_string())?;
                            conn.apply_ddl(&sql).await.map_err(|e| e.to_string())
                        });
                    }
                }
                if ui.button(tr("Update layout to match the database")).clicked() {
                    update = true;
                }
                if ui.button(tr("Cancel")).clicked() {
                    keep = false;
                }
            });
        });
        if let Some(create) = start {
            sync.sql = Some((Vec::new(), create));
            sync.error = None;
            let session = self.server.session.clone();
            let database = sync.database.clone();
            let wanted = if create { &sync.check.missing } else { &sync.check.differing };
            let nodes: Vec<FileNode> =
                sync.check.file.nodes.iter().filter(|n| n.key.server == self.server.id && wanted.contains(&n.key)).cloned().collect();
            sync.plan = runtime::spawn(egui, async move {
                let mut conn = session.conn().await.map_err(|e| e.to_string())?;
                if create {
                    return file::create_sql(&conn, &database, &nodes.iter().collect::<Vec<_>>());
                }
                let mut out = Vec::new();
                for n in &nodes {
                    let Some(want) = &n.design else { continue };
                    let now = conn.table_design(&n.key.database, &n.key.table).await.map_err(|e| e.to_string())?;
                    let mut new = file::comparable(want);
                    // Mark what exists, so it is altered rather than re-added.
                    for c in &mut new.columns {
                        c.original_name = now.columns.iter().find(|x| x.name == c.name).map(|x| x.name.clone());
                    }
                    for i in &mut new.indexes {
                        i.original_name = now.indexes.iter().find(|x| x.name == i.name).and_then(|x| x.original_name.clone());
                    }
                    for f in &mut new.foreign_keys {
                        f.original_name = now.foreign_keys.iter().find(|x| x.name == f.name).and_then(|x| x.original_name.clone());
                    }
                    for c in &mut new.checks {
                        c.original_name = now.checks.iter().find(|x| x.name == c.name).and_then(|x| x.original_name.clone());
                    }
                    new.original_name = now.original_name.clone();
                    out.extend(conn.design_sql(&n.key.database, Some(&now), &new).map_err(|e| e.to_string())?);
                }
                Ok(out)
            });
        }
        if update {
            self.apply_file(ctx, sync.check.file);
        } else if keep {
            self.sync = Some(sync);
        }
    }

    fn print_dialog(&mut self, ctx: &mut AppCtx, egui: &egui::Context) {
        let Some(mut setup) = self.print else { return };
        let scene = self.scene(false);
        let size = print::svg_size(&svg::render(&scene));
        let (mut keep, mut go) = (true, false);
        egui::Modal::new(egui::Id::unique(self.id).with("print")).show(egui, |ui| {
            ui.set_width(520.0);
            ui.heading(tr("Print schema"));
            ui.horizontal(|ui| {
                ui.radio_value(&mut setup.letter, false, "A4");
                ui.radio_value(&mut setup.letter, true, tr("Letter"));
                ui.separator();
                ui.checkbox(&mut setup.landscape, tr("Landscape"));
                ui.separator();
                ui.checkbox(&mut setup.one_page, tr("Fit on one page"));
                ui.add_enabled(!setup.one_page, egui::DragValue::new(&mut setup.scale).range(10..=400).suffix(" %"));
            });
            // Preview: the pages with the table boxes on them.
            let (s, nx, ny) = setup.layout(size);
            ui.label(trn!("1 page", "{n} pages", nx * ny, n = nx * ny));
            let page = setup.page();
            let (rect, _) = ui.allocate_exact_size(Vec2::new(500.0, 280.0), Sense::hover());
            let k = (rect.width() / (page[0] * nx as f32)).min(rect.height() / (page[1] * ny as f32));
            let painter = ui.painter_at(rect);
            for y in 0..ny {
                for x in 0..nx {
                    let min = rect.min + Vec2::new(x as f32 * page[0], y as f32 * page[1]) * k;
                    let r = Rect::from_min_size(min, Vec2::new(page[0], page[1]) * k).shrink(1.0);
                    painter.rect_filled(r, 0.0, Color32::WHITE);
                    painter.rect_stroke(r, 0.0, Stroke::new(1.0, Color32::GRAY), StrokeKind::Inside);
                }
            }
            let [ox, oy] = svg::offset(&scene);
            for n in &self.nodes {
                let at = Vec2::new(n.pos[0] + ox, n.pos[1] + oy) * (s * k);
                let r = Rect::from_min_size(rect.min + at, Vec2::new(n.size[0], n.size[1]) * (s * k));
                painter.rect_filled(r, 1.0, theme::rgb(n.color).gamma_multiply(0.6));
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button(tr("Print…")).on_hover_text(tr("Opens a page in the browser, which prints it or saves a PDF")).clicked() {
                    go = true;
                    keep = false;
                }
                if ui.button(tr("Cancel")).clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                    keep = false;
                }
            });
        });
        self.print = keep.then_some(setup);
        if go {
            self.print_to_html(ctx, egui, setup);
        }
    }

    // ---- UI --------------------------------------------------------------

    fn toolbar(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        ui.horizontal_wrapped(|ui| {
            if ui.selectable_label(self.add_open, tr("➕ Add tables…")).clicked() {
                self.add_open = !self.add_open;
            }
            ui.separator();
            let before = (self.algo, self.clusters);
            egui::ComboBox::from_id_salt("er_algo").selected_text(self.algo.label()).show_ui(ui, |ui| {
                for a in Algo::ALL {
                    ui.selectable_value(&mut self.algo, a, a.label());
                }
            });
            if ui.button(tr("Auto layout")).clicked() {
                self.auto_layout();
            }
            ui.checkbox(&mut self.clusters, tr("Clusters")).on_hover_text(tr("Group tables by connection and database"));
            // A choice shows at once, without pressing Auto layout.
            if before != (self.algo, self.clusters) {
                self.auto_layout();
                self.modified = true;
            }
            ui.separator();
            let mut resized = ui.checkbox(&mut self.show_types, tr("Types")).changed();
            if resized {
                for n in &mut self.nodes {
                    n.types = self.show_types;
                    n.user_size = None;
                }
            }
            resized |=
                ui.checkbox(&mut self.keys_only, tr("Keys only")).on_hover_text(tr("Show only key columns and related columns")).changed();
            if resized {
                // Tables that grew must not cover their neighbours.
                self.refresh();
                let sizes: Vec<[f32; 2]> = self.nodes.iter().map(|n| n.size).collect();
                let pos: Vec<[f32; 2]> = self.nodes.iter().map(|n| n.pos).collect();
                if !self.modified || layout::has_overlap(&sizes, &pos) {
                    self.auto_layout();
                }
            }
            let mut line = (self.edge_style, self.end_style);
            ui.menu_button(tr("Lines ⏷"), |ui| {
                ui.radio_value(&mut line.0, EdgeStyle::Orthogonal, tr("Right angles"));
                ui.radio_value(&mut line.0, EdgeStyle::Bezier, tr("Curved"));
                ui.separator();
                ui.label(tr("Ends"));
                ui.radio_value(&mut line.1, EndStyle::Numbers, "1 / ∞");
                ui.radio_value(&mut line.1, EndStyle::CrowsFoot, tr("Crow's foot"));
                ui.radio_value(&mut line.1, EndStyle::Arrow, tr("Arrows"));
            });
            (self.edge_style, self.end_style) = line;
            ui.separator();
            if ui
                .selectable_label(self.link_mode, tr("↪ Virtual relation"))
                .on_hover_text(tr("Click a source column, then a target column"))
                .clicked()
            {
                self.link_mode = !self.link_mode;
                self.link_src = None;
            }
            ui.separator();
            ui.menu_button(tr("Export ⏷"), |ui| {
                if ui.button(tr("SVG file…")).clicked() {
                    ui.close();
                    self.export_svg(ctx);
                }
                if ui.button(tr("PNG image…")).clicked() {
                    ui.close();
                    self.save_png(ctx.dark, ui.ctx());
                }
                if ui.button(tr("Copy as SVG")).clicked() {
                    ui.close();
                    let doc = svg::render(&self.scene(ctx.dark));
                    ui.ctx().copy_text(doc);
                    ctx.toasts.info(tr("SVG copied to the clipboard"));
                }
                ui.separator();
                if ui.button(tr("Print…")).clicked() {
                    ui.close();
                    self.print = Some(print::PageSetup::default());
                }
            });
            if self.exporting.is_running() {
                ui.spinner().on_hover_text(tr("Saving the picture…"));
            }
            if ui.button(tr("💾 Save")).on_hover_text(crate::icons::keys(tr("Save the layout file (Ctrl+S)"))).clicked() {
                self.save_layout(ctx, ui.ctx(), false);
            }
            ui.menu_button(tr("📂 Layout file ⏷"), |ui| {
                if ui.button(tr("Save as…")).clicked() {
                    ui.close();
                    self.save_layout(ctx, ui.ctx(), true);
                }
                if ui.button(tr("Open…")).clicked() {
                    ui.close();
                    self.open_layout(ctx, ui.ctx(), None);
                }
                let recent = self.recent.get_or_insert_with(|| file::recent(ctx.data_dir)).clone();
                if !recent.is_empty() {
                    ui.separator();
                    ui.label(tr("Recent"));
                    for p in recent {
                        let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                        if ui.button(name).on_hover_text(p.display().to_string()).clicked() {
                            ui.close();
                            self.open_layout(ctx, ui.ctx(), Some(p));
                        }
                    }
                }
            });
        });
    }

    fn save_png(&mut self, dark: bool, egui: &egui::Context) {
        if let Some(p) = crate::devshot::save_dialog(rfd::FileDialog::new().add_filter("PNG", &["png"]), "diagram.png") {
            // The whole drawing, not what the window shows of it.
            let doc = svg::render(&self.scene(dark));
            self.exporting = runtime::spawn(egui, async move {
                tokio::task::spawn_blocking(move || {
                    svg::picture(&doc).and_then(|b| std::fs::write(&p, b).map_err(|e| e.to_string())).map(|()| p)
                })
                .await
                .map_err(|e| e.to_string())?
            });
        }
    }

    /// Zoom buttons in the lower right corner of the drawing.
    fn zoom_controls(&mut self, ui: &mut egui::Ui, rect: Rect) {
        let area =
            Rect::from_min_max(Pos2::new((rect.right() - 230.0).max(rect.left()), rect.bottom() - 34.0), rect.max - Vec2::splat(8.0));
        let layout = egui::Layout::right_to_left(egui::Align::Center);
        let mut ui = ui.new_child(egui::UiBuilder::new().max_rect(area).layout(layout));
        egui::Frame::new().fill(ui.visuals().panel_fill).corner_radius(3.0).inner_margin(2.0).show(&mut ui, |ui| {
            if ui.button(tr("Fit")).on_hover_text(tr("Show the whole diagram")).clicked() {
                self.want_fit = true;
            }
            if ui.button("100%").on_hover_text(tr("Original size")).clicked() {
                self.zoom_about_center(1.0 / self.zoom);
            }
            if ui.button("+").on_hover_text(crate::icons::keys(tr("Zoom in (Ctrl+mouse wheel)"))).clicked() {
                self.zoom_about_center(1.2);
            }
            ui.add_sized([38.0, 18.0], egui::Label::new(format!("{:.0}%", self.zoom * 100.0)));
            if ui.button("−").on_hover_text(crate::icons::keys(tr("Zoom out (Ctrl+mouse wheel)"))).clicked() {
                self.zoom_about_center(1.0 / 1.2);
            }
        });
    }

    fn zoom_about_center(&mut self, f: f32) {
        let c = self.canvas_rect.size() / 2.0;
        let world = (c - self.pan) / self.zoom;
        self.zoom = (self.zoom * f).clamp(0.05, 3.0);
        self.pan = c - world * self.zoom;
    }

    fn add_panel(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        ui.heading(tr("Add tables"));
        let mut servers: Vec<(Uuid, String)> =
            ctx.servers.values().filter(|s| s.session.kind().is_sql()).map(|s| (s.id, s.name.clone())).collect();
        if !servers.iter().any(|(id, _)| *id == self.server.id) {
            servers.push((self.server.id, self.server.name.clone()));
        }
        servers.sort_by(|a, b| a.1.cmp(&b.1));
        let sel_name = self
            .add_server
            .and_then(|id| servers.iter().find(|s| s.0 == id))
            .map(|s| s.1.clone())
            .unwrap_or_else(|| tr("Choose a connection").into());
        let egui_ctx = ui.ctx().clone();
        egui::ComboBox::from_id_salt("er_add_server").selected_text(sel_name).width(240.0).show_ui(ui, |ui| {
            for (id, name) in &servers {
                if ui.selectable_label(self.add_server == Some(*id), name).clicked() && self.add_server != Some(*id) {
                    self.add_server = Some(*id);
                    self.add_db = None;
                    self.add_checked.clear();
                }
            }
        });
        let Some(sid) = self.add_server else { return };
        let Some(h) = self.handle(ctx, sid) else { return };
        self.ensure_db_list(&egui_ctx, &h);
        let names = self.db_lists.get(&sid).and_then(|l| l.names.clone());
        let err = self.db_lists.get(&sid).and_then(|l| l.error.clone());
        match (&names, err) {
            (_, Some(e)) => {
                ui.colored_label(theme::danger(), e);
            }
            (None, None) => {
                ui.spinner();
            }
            (Some(names), None) => {
                let label = if h.session.capabilities().multiple_databases { tr("Database") } else { tr("Schema") };
                ui.label(label);
                egui::ComboBox::from_id_salt("er_add_db")
                    .selected_text(self.add_db.clone().unwrap_or_else(|| tr("Choose…").into()))
                    .width(240.0)
                    .show_ui(ui, |ui| {
                        for n in names {
                            if ui.selectable_label(self.add_db.as_deref() == Some(n), n).clicked() {
                                self.add_db = Some(n.clone());
                                self.add_checked.clear();
                            }
                        }
                    });
            }
        }
        let Some(db) = self.add_db.clone() else { return };
        self.ensure_load(&egui_ctx, &h, &db);
        let Some(data) = self.store.get(&(sid, db.clone())) else {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(tr("Loading tables…"));
            });
            return;
        };
        if let Some(e) = &data.error {
            ui.colored_label(theme::danger(), e);
            return;
        }
        let present: HashSet<&str> =
            self.nodes.iter().filter(|n| n.key.server == sid && n.key.database == db).map(|n| n.key.table.as_str()).collect();
        let all: Vec<String> = data.cols.keys().filter(|t| !present.contains(t.as_str())).cloned().collect();
        ui.add(egui::TextEdit::singleline(&mut self.add_filter).hint_text(tr("Filter tables")).desired_width(240.0));
        let f = self.add_filter.to_lowercase();
        let shown: Vec<&String> = all.iter().filter(|t| f.is_empty() || t.to_lowercase().contains(&f)).collect();
        ui.horizontal(|ui| {
            if ui.small_button(tr("Select all")).clicked() {
                self.add_checked.extend(shown.iter().map(|s| (*s).clone()));
            }
            if ui.small_button(tr("None")).clicked() {
                self.add_checked.clear();
            }
            ui.weak(tr!("{count} not in diagram", count = all.len()));
        });
        egui::ScrollArea::vertical().max_height((ui.available_height() - 90.0).max(80.0)).show(ui, |ui| {
            for t in &shown {
                let mut on = self.add_checked.contains(*t);
                if ui.checkbox(&mut on, t.as_str()).changed() {
                    if on {
                        self.add_checked.insert((*t).clone());
                    } else {
                        self.add_checked.remove(*t);
                    }
                }
            }
        });
        ui.separator();
        let checked: Vec<String> = all.iter().filter(|t| self.add_checked.contains(*t)).cloned().collect();
        let mut add: Option<Vec<String>> = None;
        ui.horizontal(|ui| {
            if ui.add_enabled(!checked.is_empty(), egui::Button::new(tr!("Add selected ({count})", count = checked.len()))).clicked() {
                add = Some(checked.clone());
            }
            if ui.add_enabled(!all.is_empty(), egui::Button::new(tr("Add all"))).clicked() {
                add = Some(all.clone());
            }
        });
        if let Some(tables) = add {
            self.pending.push(PendingAdd { server: sid, db: db.clone(), tables: Some(tables), pos: HashMap::new() });
            self.modified = true;
            self.add_checked.clear();
        }

        if !self.virtuals.is_empty() {
            ui.separator();
            ui.strong(tr("Virtual relations"));
            let mut remove = None;
            for (i, v) in self.virtuals.iter().enumerate() {
                ui.horizontal(|ui| {
                    ui.label(format!("{}.{} ➡ {}.{}", v.from.key.table, v.from.column, v.to.key.table, v.to.column));
                    if ui.small_button("✖").clicked() {
                        remove = Some(i);
                    }
                });
            }
            if let Some(i) = remove {
                self.virtuals.remove(i);
            }
        }
    }

    fn canvas(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        let mut edges = self.refresh();
        let avail = ui.available_size();
        let (rect, bg) = ui.allocate_exact_size(avail, Sense::click_and_drag());
        self.canvas_rect = rect;
        let dark = ctx.dark;
        let (bg_col, body_col, border_col, text_col, muted_col, line_col, grid_col) = if dark {
            (
                Color32::from_rgb(0x16, 0x1a, 0x22),
                Color32::from_rgb(0x1f, 0x24, 0x30),
                Color32::from_rgb(0x3a, 0x42, 0x56),
                Color32::from_rgb(0xd8, 0xdc, 0xe6),
                Color32::from_rgb(0x8a, 0x93, 0xa6),
                Color32::from_rgb(0x8f, 0xa3, 0xc8),
                Color32::from_rgb(0x1d, 0x22, 0x2c),
            )
        } else {
            (
                Color32::from_rgb(0xf7, 0xf8, 0xfa),
                Color32::WHITE,
                Color32::from_rgb(0xc5, 0xca, 0xd6),
                Color32::from_rgb(0x1f, 0x29, 0x37),
                Color32::from_rgb(0x6b, 0x72, 0x80),
                Color32::from_rgb(0x5b, 0x6b, 0x8c),
                Color32::from_rgb(0xec, 0xee, 0xf2),
            )
        };

        // A view that shows everything keeps doing so when a panel opens or
        // the window changes; one the user moved stays where it is.
        self.want_fit |= self.fitted.is_some_and(|s| (s - rect.size()).length() > 1.0);
        let view = (self.zoom, self.pan);
        if self.want_fit {
            self.want_fit = false;
            self.fit(rect, 1.5);
        } else if self.fitted_view != Some(view) {
            self.fitted = None;
        }
        if self.fitted.is_some() {
            self.fitted_view = Some((self.zoom, self.pan));
        }

        // Pan and zoom.
        let hovering = ui.rect_contains_pointer(rect);
        if hovering {
            let zd = ui.input(|i| i.zoom_delta());
            if (zd - 1.0).abs() > 1e-4 {
                if let Some(p) = ui.input(|i| i.pointer.hover_pos()) {
                    let local = p - rect.min;
                    let world = (local - self.pan) / self.zoom;
                    self.zoom = (self.zoom * zd).clamp(0.05, 3.0);
                    self.pan = local - world * self.zoom;
                }
            }
            let scroll = ui.input(|i| i.smooth_scroll_delta);
            if scroll != Vec2::ZERO {
                self.pan += scroll;
            }
            if ui.input(|i| i.pointer.middle_down()) {
                self.pan += ui.input(|i| i.pointer.delta());
            }
        }
        if bg.dragged_by(egui::PointerButton::Primary) && self.drag.is_none() {
            self.pan += bg.drag_delta();
        }
        if bg.clicked() && !ui.input(|i| i.modifiers.shift) {
            self.selected.clear();
            self.link_src = None;
        }
        if self.link_mode && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.link_mode = false;
            self.link_src = None;
        }

        let zoom = self.zoom;
        let origin = rect.min + self.pan;
        let to_screen = move |p: [f32; 2]| Pos2::new(origin.x + p[0] * zoom, origin.y + p[1] * zoom);
        let to_world = move |p: Pos2| [(p.x - origin.x) / zoom, (p.y - origin.y) / zoom];
        let node_screen = |n: &ErNode| Rect::from_min_size(to_screen(n.pos), Vec2::new(n.size[0], n.size[1]) * zoom);

        // Node interaction.
        let ptr = ui.input(|i| i.pointer.hover_pos()).filter(|p| rect.contains(*p));
        let mut hovered: Option<usize> = None;
        if let Some(p) = ptr {
            for (i, n) in self.nodes.iter().enumerate().rev() {
                if node_screen(n).contains(p) {
                    hovered = Some(i);
                    break;
                }
            }
        }
        let mut deferred: Option<Deferred> = None;
        let mut open_table: Option<usize> = None;
        let mut link_click: Option<(usize, usize)> = None;
        let mut zoom_to: Option<usize> = None;
        let mut moved: Option<(usize, Vec2)> = None;
        let mut select_click: Option<(usize, bool)> = None;
        for i in 0..self.nodes.len() {
            let r = node_screen(&self.nodes[i]).intersect(rect);
            if r.width() <= 0.0 || r.height() <= 0.0 {
                continue;
            }
            let resp = ui.interact(r, egui::Id::unique(self.id).with(("er_node", i)), Sense::click_and_drag());
            // The column row under a point of the node.
            let row_at = |n: &ErNode, p: Pos2| {
                let rel = to_world(p)[1] - n.pos[1] - HEADER_H;
                (rel >= 0.0).then(|| n.visible.get((rel / ROW_H) as usize).copied()).flatten()
            };
            // Dragging a column draws a relation; the title moves the table.
            if resp.drag_started_by(egui::PointerButton::Primary) {
                let press = ui.input(|i| i.pointer.press_origin());
                if let Some(c) = press.filter(|_| zoom >= 0.4).and_then(|p| row_at(&self.nodes[i], p)) {
                    self.drag = Some(Drag::Link(i, c));
                }
            }
            if resp.dragged_by(egui::PointerButton::Primary) && self.drag.is_none() {
                if resp.drag_started() && !self.selected.contains(&i) {
                    self.selected.clear();
                    self.selected.insert(i);
                }
                moved = Some((i, resp.drag_delta() / zoom));
            }
            if resp.clicked() {
                if self.link_mode && zoom < 0.4 {
                    zoom_to = Some(i);
                } else if self.link_mode {
                    if let Some(c) = resp.interact_pointer_pos().and_then(|p| row_at(&self.nodes[i], p)) {
                        link_click = Some((i, c));
                    }
                } else {
                    select_click = Some((i, ui.input(|inp| inp.modifiers.shift)));
                }
            }
            if resp.double_clicked() && !self.link_mode {
                open_table = Some(i);
            }
            let resp = if zoom < 0.4 { resp.on_hover_text(self.nodes[i].title()) } else { resp };
            let k = &self.nodes[i].key;
            let handle = self.handle(ctx, k.server);
            resp.context_menu(|ui| {
                if let Some(h) = &handle {
                    if let Some(c) = crate::explorer::table_menu(ui, h, &k.database, &k.table, self.nodes[i].is_view) {
                        deferred = Some(Deferred::Menu(i, c));
                        ui.close();
                    }
                }
                ui.separator();
                if ui.button(tr("Select related")).clicked() {
                    deferred = Some(Deferred::SelectRelated(i));
                    ui.close();
                }
                if ui.button(tr("Remove from diagram")).clicked() {
                    deferred = Some(Deferred::Remove(i));
                    ui.close();
                }
            });

            // Header icons.
            let nr = node_screen(&self.nodes[i]);
            if zoom >= 0.6 {
                for (slot, (_, tip, what)) in header_icons(self.nodes[i].is_view).into_iter().enumerate() {
                    let ir = icon_rect(nr, zoom, slot).intersect(rect);
                    let id = egui::Id::unique(self.id).with(("er_icon", i, slot));
                    if ir.width() > 0.0 && ui.interact(ir, id, Sense::click()).on_hover_text(tip).clicked() {
                        match what {
                            Some(page) => deferred = Some(Deferred::Designer(i, page)),
                            None => {
                                let n = &mut self.nodes[i];
                                n.types = !n.types;
                                n.user_size = None;
                                self.modified = true;
                            }
                        }
                    }
                }
            }
            // Resize corner.
            let corner = Rect::from_min_max(nr.max - Vec2::splat(12.0), nr.max).intersect(rect);
            if corner.width() > 0.0 {
                let id = egui::Id::unique(self.id).with(("er_size", i));
                let resize = ui.interact(corner, id, Sense::drag()).on_hover_cursor(egui::CursorIcon::ResizeNwSe);
                if resize.drag_started() {
                    self.drag = Some(Drag::Resize);
                    self.nodes[i].user_size = Some(self.nodes[i].size);
                }
                if resize.dragged() {
                    let d = resize.drag_delta() / zoom;
                    if let Some(s) = &mut self.nodes[i].user_size {
                        *s = [(s[0] + d.x).max(MIN_W), (s[1] + d.y).max(HEADER_H + ROW_H)];
                    }
                    self.modified = true;
                }
            }
        }
        // End of a column drag.
        let released = ui.input(|i| i.pointer.any_released() || !i.pointer.any_down());
        if released {
            if let (Some(Drag::Link(a, ac)), Some(p), Some(b)) = (self.drag, ptr, hovered) {
                let n = &self.nodes[b];
                let rel = to_world(p)[1] - n.pos[1] - HEADER_H;
                let bc = (rel >= 0.0).then(|| n.visible.get((rel / ROW_H) as usize).copied()).flatten();
                if a != b || bc.is_some_and(|c| c != ac) {
                    self.link(ctx, (a, ac), b, bc, self.link_mode);
                    edges = self.refresh();
                }
            }
            self.drag = None;
        }
        // Tables dropped from the object browser.
        let over = ui.input(|i| i.pointer.hover_pos()).filter(|p| rect.contains(*p));
        if let (true, Some(p)) = (ui.input(|i| i.pointer.any_released()), over) {
            if let Some(t) = egui::DragAndDrop::take_payload::<DraggedTable>(ui.ctx()) {
                self.add_table(t.server, t.database.clone(), t.table.clone(), Some(to_world(p)));
            }
        }
        if let Some((i, shift)) = select_click {
            if shift {
                if !self.selected.remove(&i) {
                    self.selected.insert(i);
                }
            } else {
                self.selected.clear();
                self.selected.insert(i);
            }
        }
        if let Some((i, d)) = moved {
            let targets: Vec<usize> = if self.selected.contains(&i) { self.selected.iter().copied().collect() } else { vec![i] };
            for s in targets {
                self.nodes[s].pos[0] += d.x;
                self.nodes[s].pos[1] += d.y;
            }
            self.modified |= d != Vec2::ZERO;
        }
        if let Some(i) = zoom_to {
            // Close enough to pick a column.
            let r = self.nodes[i].rect();
            self.zoom = 0.8;
            self.pan = rect.size() / 2.0 - Vec2::new(r[0] + r[2] / 2.0, r[1] + r[3] / 2.0) * self.zoom;
        }
        if let Some((n, c)) = link_click {
            match self.link_src.take() {
                None => self.link_src = Some((n, c)),
                Some(from) => {
                    if from != (n, c) {
                        self.link(ctx, from, n, Some(c), true);
                        edges = self.refresh();
                    }
                }
            }
        }
        if let Some(i) = open_table {
            let k = &self.nodes[i].key;
            ctx.push(Action::OpenTable {
                server: k.server,
                database: k.database.clone(),
                table: k.table.clone(),
                is_view: self.nodes[i].is_view,
                new_tab: true,
            });
        }
        if let Some(d) = deferred {
            match d {
                Deferred::Menu(i, cmd) => {
                    let k = &self.nodes[i].key;
                    ctx.push(Action::TableCommand {
                        server: k.server,
                        database: k.database.clone(),
                        table: k.table.clone(),
                        is_view: self.nodes[i].is_view,
                        cmd,
                    });
                }
                Deferred::Designer(i, page) => {
                    let k = self.nodes[i].key.clone();
                    self.open_designer(ctx, k.server, k.database, Some(k.table), page);
                }
                Deferred::SelectRelated(i) => {
                    self.selected.insert(i);
                    for e in &edges {
                        if e.a == i {
                            self.selected.insert(e.b);
                        }
                        if e.b == i {
                            self.selected.insert(e.a);
                        }
                    }
                }
                Deferred::Remove(i) => {
                    let key = self.nodes[i].key.clone();
                    self.nodes.remove(i);
                    self.virtuals.retain(|v| v.from.key != key && v.to.key != key);
                    self.selected.clear();
                    self.link_src = None;
                    self.modified = true;
                    edges = self.refresh();
                }
            }
        }

        // Right click: a relation's menu, else the canvas menu.
        if bg.secondary_clicked() {
            self.menu_edge = bg.interact_pointer_pos().and_then(|p| {
                edges.iter().copied().find(|e| {
                    let pts: Vec<Pos2> = self.route(e).flatten().into_iter().map(to_screen).collect();
                    pts.windows(2).any(|w| model::dist_to_segment([p.x, p.y], [w[0].x, w[0].y], [w[1].x, w[1].y]) < 6.0)
                })
            });
        }
        bg.context_menu(|ui| {
            if let Some(e) = self.menu_edge.filter(|e| edges.contains(e)) {
                self.edge_menu(ui, ctx, e);
                return;
            }
            if ui.button(tr("Add tables…")).clicked() {
                self.add_open = true;
                ui.close();
            }
            let caps = self.server.session.capabilities();
            let rw = !self.server.session.profile().read_only;
            if ui.add_enabled(caps.table_designer && rw, egui::Button::new(tr("Create table…"))).clicked() {
                self.open_designer(ctx, self.server.id, self.database.clone(), None, DesignerPage::Columns);
                ui.close();
            }
            if ui.button(tr("Refresh")).clicked() {
                self.reload();
                ui.close();
            }
            ui.separator();
            if ui.button(tr("Auto layout")).clicked() {
                self.auto_layout();
                self.modified = true;
                ui.close();
            }
            if ui.button(tr("Save picture…")).clicked() {
                ui.close();
                self.save_png(ctx.dark, ui.ctx());
            }
            if ui.button(tr("Print…")).clicked() {
                self.print = Some(print::PageSetup::default());
                ui.close();
            }
        });
        let hovered = hovered.filter(|&h| h < self.nodes.len());

        // Painting.
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 0.0, bg_col);
        // Dotted grid for orientation.
        let step = 40.0 * zoom;
        if step > 12.0 {
            let ox = (origin.x - rect.min.x).rem_euclid(step);
            let oy = (origin.y - rect.min.y).rem_euclid(step);
            let mut x = rect.min.x + ox;
            while x < rect.max.x {
                let mut y = rect.min.y + oy;
                while y < rect.max.y {
                    painter.circle_filled(Pos2::new(x, y), 1.0, grid_col);
                    y += step;
                }
                x += step;
            }
        }

        if self.clusters {
            for (label, r, c) in self.cluster_list() {
                let sr = Rect::from_min_size(to_screen([r[0], r[1]]), Vec2::new(r[2], r[3]) * zoom);
                let col = theme::rgb(c);
                let cr = CornerRadius::same((10.0 * zoom).clamp(2.0, 14.0) as u8);
                painter.rect_filled(sr, cr, col.gamma_multiply(0.08));
                painter.rect_stroke(sr, cr, Stroke::new(1.0, col.gamma_multiply(0.5)), StrokeKind::Inside);
                if zoom > 0.2 {
                    painter.text(
                        sr.min + Vec2::new(12.0, 14.0) * zoom,
                        Align2::LEFT_CENTER,
                        label,
                        FontId::proportional((13.0 * zoom).max(8.0)),
                        col,
                    );
                }
            }
        }

        let active: BTreeSet<usize> = self.selected.iter().copied().chain(hovered).collect();
        let arrow = self.end_style == EndStyle::Arrow;
        for e in &edges {
            let r = self.route(e);
            let hot = active.contains(&e.a) || active.contains(&e.b);
            let dim = !active.is_empty() && !hot;
            let width = (if hot { 2.4 } else { 1.5 } * zoom.clamp(0.7, 1.4)).max(1.0);
            let color = if hot {
                theme::ACCENT
            } else if dim {
                line_col.gamma_multiply(0.35)
            } else {
                line_col
            };
            let stroke = Stroke::new(width, color);
            let pts: Vec<Pos2> = r.flatten().into_iter().map(to_screen).collect();
            if e.virt {
                painter.extend(Shape::dashed_line(&pts, stroke, 7.0, 4.0));
            } else if r.bezier {
                let p = &r.pts;
                painter.add(egui::epaint::CubicBezierShape::from_points_stroke(
                    [to_screen(p[0]), to_screen(p[1]), to_screen(p[2]), to_screen(p[3])],
                    false,
                    Color32::TRANSPARENT,
                    stroke,
                ));
            } else {
                painter.add(Shape::line(pts, stroke));
            }
            if zoom < 0.35 {
                continue; // too small to read
            }
            let (a_one, b_one) = self.ones(e);
            for (p, dir, one) in [(r.start(), r.a_dir, a_one), (r.end(), r.b_dir, b_one)] {
                if self.end_style == EndStyle::Numbers {
                    let at = to_screen([p[0] + dir * 10.0, p[1] - 8.0]);
                    let mark = if one { "1" } else { "∞" };
                    painter.text(at, Align2::CENTER_CENTER, mark, FontId::proportional((13.0 * zoom).max(8.0)), color);
                } else {
                    for m in model::end_marks(p, dir, !one, arrow) {
                        painter.line_segment([to_screen(m[0]), to_screen(m[1])], stroke);
                    }
                }
            }
        }
        if let (Some(Drag::Link(a, ac)), Some(p)) = (self.drag, ptr) {
            let n = &self.nodes[a];
            let from = to_screen([n.pos[0] + n.size[0], model::row_center_y(n.pos[1], n.row_of(ac))]);
            painter.line_segment([from, p], Stroke::new(2.0, theme::ACCENT));
        }

        // Nodes.
        let key_col = if dark { Color32::from_rgb(0xe0, 0xb8, 0x4a) } else { Color32::from_rgb(0xb7, 0x79, 0x1f) };
        let radius = CornerRadius::same((6.0 * zoom).clamp(1.0, 10.0) as u8);
        let top_radius = CornerRadius { nw: radius.nw, ne: radius.ne, sw: 0, se: 0 };
        for (i, n) in self.nodes.iter().enumerate() {
            let r = node_screen(n);
            if !r.intersects(rect) {
                continue;
            }
            painter.rect_filled(r, radius, body_col);
            let hdr = Rect::from_min_size(r.min, Vec2::new(r.width(), HEADER_H * zoom));
            painter.rect_filled(hdr, top_radius, theme::rgb(n.color));
            let sel = self.selected.contains(&i);
            let stroke = if sel {
                Stroke::new(2.0, theme::ACCENT)
            } else if Some(i) == hovered {
                Stroke::new(1.5, theme::ACCENT.gamma_multiply(0.7))
            } else {
                Stroke::new(1.0, border_col)
            };
            painter.rect_stroke(r, radius, stroke, StrokeKind::Inside);
            if zoom < 0.4 {
                // Too small for columns: the name alone, below the title bar or,
                // in a low box, instead of it.
                let below = r.with_min_y(hdr.max.y);
                let low = below.height() < 13.0;
                let (space, color) = if low {
                    painter.rect_filled(r, radius, theme::rgb(n.color));
                    (r, Color32::WHITE)
                } else {
                    (below, text_col)
                };
                let galley = name_in(&painter, &n.title(), space.size() - Vec2::new(6.0, 2.0), color);
                let at = Pos2::new(space.center().x, space.center().y - galley.size().y / 2.0);
                painter.with_clip_rect(r.intersect(rect)).galley(at, galley, color);
                continue;
            }
            let clip = painter.with_clip_rect(r.intersect(rect));
            // Resize corner.
            for d in [4.0, 8.0] {
                clip.line_segment([r.max - Vec2::new(d, 1.0), r.max - Vec2::new(1.0, d)], Stroke::new(1.0, muted_col));
            }
            let icons_w = if zoom >= 0.6 { 66.0 } else { 6.0 };
            elided(
                &clip,
                r.min + Vec2::new(10.0, 14.0) * zoom,
                n.title(),
                FontId::proportional(13.0 * zoom),
                Color32::WHITE,
                r.width() - (10.0 + icons_w) * zoom,
            );
            if zoom >= 0.6 {
                for (slot, (icon, ..)) in header_icons(n.is_view).into_iter().enumerate() {
                    icons::paint(&clip, icon_rect(r, zoom, slot), icon, dark, Some(Color32::WHITE));
                }
            }
            if zoom > 0.45 {
                clip.text(
                    r.min + Vec2::new(10.0, 29.0) * zoom,
                    Align2::LEFT_CENTER,
                    n.subtitle(),
                    FontId::proportional(10.0 * zoom),
                    Color32::from_white_alpha(200),
                );
            }
            if zoom < 0.4 {
                continue;
            }
            for (row, &ci) in n.visible.iter().enumerate() {
                let c = &n.cols[ci];
                let ry = r.min.y + (HEADER_H + row as f32 * ROW_H) * zoom;
                let row_rect = Rect::from_min_size(Pos2::new(r.min.x, ry), Vec2::new(r.width(), ROW_H * zoom));
                if row > 0 {
                    clip.line_segment(
                        [Pos2::new(r.min.x + zoom, ry), Pos2::new(r.max.x - zoom, ry)],
                        Stroke::new(1.0, border_col.gamma_multiply(0.4)),
                    );
                }
                if self.link_src == Some((i, ci)) {
                    clip.rect_filled(row_rect, 0.0, theme::ACCENT.gamma_multiply(0.35));
                } else if self.link_mode && ptr.is_some_and(|p| row_rect.contains(p)) {
                    clip.rect_filled(row_rect, 0.0, theme::ACCENT.gamma_multiply(0.15));
                }
                let cy = ry + ROW_H * zoom / 2.0;
                let badge = if c.pk {
                    Some(("PK", key_col))
                } else if c.fk {
                    Some(("FK", theme::ACCENT))
                } else {
                    None
                };
                if let Some((b, col)) = badge {
                    clip.text(Pos2::new(r.min.x + 8.0 * zoom, cy), Align2::LEFT_CENTER, b, FontId::proportional(9.0 * zoom), col);
                }
                let room = r.width() - 38.0 * zoom;
                let left = Pos2::new(r.min.x + 30.0 * zoom, cy);
                let used = elided(&clip, left, c.name.clone(), FontId::proportional(12.0 * zoom), text_col, room);
                let room = room - used - 10.0 * zoom;
                if n.types && room > 20.0 * zoom {
                    let font = FontId::proportional(11.0 * zoom);
                    let w = clip.layout_no_wrap(c.ty.clone(), font.clone(), muted_col).size().x.min(room);
                    elided(&clip, Pos2::new(r.max.x - 8.0 * zoom - w, cy), c.ty.clone(), font, muted_col, w + 0.5);
                }
            }
        }

        if self.link_mode {
            let msg = if zoom < 0.4 {
                tr("Click a table to zoom in on its columns (Esc cancels)")
            } else if self.link_src.is_some() {
                tr("Now click the target column (Esc cancels)")
            } else {
                tr("Click the source (foreign key) column (Esc cancels)")
            };
            painter.text(rect.min + Vec2::new(12.0, 14.0), Align2::LEFT_CENTER, msg, FontId::proportional(13.0), theme::ACCENT);
        }
        self.zoom_controls(ui, rect);
        if self.nodes.is_empty() {
            let msg = if self.loads.is_empty() && self.pending.is_empty() {
                tr("Drag tables here from the object browser, or use “Add tables…”")
            } else {
                tr("Loading…")
            };
            painter.text(rect.center(), Align2::CENTER_CENTER, msg, FontId::proportional(15.0), muted_col);
        }
        let (tables, relations) = (self.nodes.len(), edges.len());
        let tables = trn!("{n} table", "{n} tables", tables, n = tables);
        let mut status = format!("{tables} · {}", trn!("{n} relation", "{n} relations", relations, n = relations));
        let virt = edges.iter().filter(|e| e.virt).count();
        if virt > 0 {
            status.push_str(&tr!(" ({virt} virtual)", virt = virt));
        }
        // On a plate of its own: tables can lie under it.
        let galley = painter.layout_no_wrap(status, FontId::proportional(11.0), muted_col);
        let plate = Rect::from_min_size(rect.left_bottom() + Vec2::new(8.0, -galley.size().y - 14.0), galley.size() + Vec2::new(12.0, 6.0));
        painter.rect(plate, 3.0, bg_col, Stroke::new(1.0, border_col), StrokeKind::Inside);
        painter.galley(plate.min + Vec2::new(6.0, 3.0), galley, muted_col);
    }
}

impl TabView for ErTab {
    fn title(&self) -> String {
        tr!("ER · {database}", database = self.database)
    }
    fn icon(&self) -> crate::icons::Icon {
        crate::icons::Icon::Diagram
    }
    fn server(&self) -> Option<Uuid> {
        Some(self.server.id)
    }
    fn dirty(&self) -> bool {
        self.modified && !self.nodes.is_empty()
    }
    fn command(&mut self, cmd: &Cmd, ctx: &mut AppCtx, egui: &egui::Context) -> bool {
        match cmd {
            // Double-click in the object browser adds the table.
            Cmd::ShowTable { database, table, .. } => self.add_table(self.server.id, database.clone(), table.clone(), None),
            Cmd::Save => self.save_layout(ctx, egui, false),
            Cmd::RefreshData => self.reload(),
            _ => return false,
        }
        true
    }

    fn ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        let egui_ctx = ui.ctx().clone();
        if let Some(p) = self.open_file.take() {
            let egui = ui.ctx().clone();
            self.open_layout(ctx, &egui, Some(p));
        }
        self.poll();
        self.poll_files(ctx);
        self.process_pending(ctx, &egui_ctx);
        if !self.loads.is_empty() || !self.pending.is_empty() {
            egui_ctx.request_repaint_after(std::time::Duration::from_millis(100));
        }

        self.toolbar(ui, ctx);
        ui.separator();
        if self.add_open {
            egui::Panel::right("er_add_panel").resizable(true).default_size(280.0).show(ui, |ui| {
                self.add_panel(ui, ctx);
            });
        }
        self.canvas(ui, ctx);
        if let Some(mut d) = self.rel.take() {
            match d.show(&egui_ctx, egui::Id::unique(self.id).with("rel")) {
                relate::Outcome::Open => self.rel = Some(d),
                relate::Outcome::Closed => {}
                relate::Outcome::Changed => {
                    ctx.toasts.success(tr("Relationship saved"));
                    self.reload();
                }
            }
        }
        self.sync_dialog(ctx, &egui_ctx);
        self.print_dialog(ctx, &egui_ctx);

        match self.exporting.take() {
            Some(Ok(p)) => ctx.toasts.success(tr!("Saved {path}", path = p.display())),
            Some(Err(e)) => ctx.toasts.error(tr!("Could not save the picture: {e}", e = e)),
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(server: Uuid, db: &str, table: &str, cols: &[(&str, bool, bool)]) -> ErNode {
        ErNode {
            key: NodeKey { server, database: db.into(), table: table.into() },
            server_name: "s".into(),
            color: [1, 2, 3],
            is_view: false,
            cols: cols.iter().map(|(n, pk, fk)| ErCol { name: n.to_string(), ty: "int".into(), pk: *pk, fk: *fk, keyish: false }).collect(),
            visible: vec![],
            pos: [0.0, 0.0],
            size: [100.0, 100.0],
            user_size: None,
            types: true,
        }
    }

    fn fk(table: &str, cols: &[&str], ref_schema: &str, ref_table: &str, ref_cols: &[&str]) -> ForeignKeyInfo {
        ForeignKeyInfo {
            name: "fk".into(),
            table: table.into(),
            columns: cols.iter().map(|s| s.to_string()).collect(),
            ref_schema: ref_schema.into(),
            ref_table: ref_table.into(),
            ref_columns: ref_cols.iter().map(|s| s.to_string()).collect(),
            on_update: String::new(),
            on_delete: String::new(),
        }
    }

    #[test]
    fn fk_edges_within_and_across_databases() {
        let s = Uuid::new_v4();
        let mut nodes = vec![
            node(s, "shop", "orders", &[("id", true, false), ("user_id", false, true), ("note", false, false)]),
            node(s, "shop", "items", &[("id", true, false), ("order_id", false, true)]),
            node(s, "auth", "users", &[("id", true, false)]),
        ];
        let mut store = BTreeMap::new();
        store.insert(
            (s, "shop".to_string()),
            DbData {
                fks: vec![
                    fk("orders", &["user_id"], "auth", "users", &["id"]),
                    fk("items", &["order_id"], "shop", "orders", &["id"]),
                    fk("items", &["x"], "shop", "missing", &["id"]),
                ],
                ..Default::default()
            },
        );
        let edges = build_edges(&mut nodes, &store, &[]);
        assert_eq!(edges.len(), 2);
        assert!(edges.contains(&Edge { a: 0, ac: 1, b: 2, bc: 0, virt: false }));
        assert!(edges.contains(&Edge { a: 1, ac: 1, b: 0, bc: 0, virt: false }));
        assert!(!nodes[0].cols[2].keyish, "plain column is not a key");
        assert!(nodes[2].cols[0].keyish);
    }

    #[test]
    fn edge_requires_both_tables_and_empty_ref_schema_means_same_db() {
        let s = Uuid::new_v4();
        let mut nodes = vec![node(s, "public", "a", &[("id", true, false), ("b_id", false, true)])];
        let mut store = BTreeMap::new();
        store.insert((s, "public".to_string()), DbData { fks: vec![fk("a", &["b_id"], "", "b", &["id"])], ..Default::default() });
        assert!(build_edges(&mut nodes, &store, &[]).is_empty());
        nodes.push(node(s, "public", "b", &[("id", true, false)]));
        assert_eq!(build_edges(&mut nodes, &store, &[]).len(), 1);
    }

    #[test]
    fn virtual_relations_cross_connections() {
        let (s1, s2) = (Uuid::new_v4(), Uuid::new_v4());
        let mut nodes = vec![node(s1, "d1", "a", &[("x", false, false)]), node(s2, "d2", "b", &[("y", false, false)])];
        let v = VirtualRel {
            from: ColRef { key: nodes[0].key.clone(), column: "x".into() },
            to: ColRef { key: nodes[1].key.clone(), column: "y".into() },
        };
        let edges = build_edges(&mut nodes, &BTreeMap::new(), std::slice::from_ref(&v));
        assert_eq!(edges, vec![Edge { a: 0, ac: 0, b: 1, bc: 0, virt: true }]);
        assert!(nodes[0].cols[0].keyish && nodes[1].cols[0].keyish);
        // A relation to a missing column or node is ignored.
        let bad = VirtualRel { from: v.from.clone(), to: ColRef { key: nodes[1].key.clone(), column: "nope".into() } };
        assert!(build_edges(&mut nodes, &BTreeMap::new(), &[bad]).is_empty());
    }

    #[test]
    fn file_round_trip() {
        let s = Uuid::new_v4();
        let key = NodeKey { server: s, database: "shop".into(), table: "orders".into() };
        let f = ErFile {
            version: 2,
            database: "shop".into(),
            nodes: vec![FileNode { key: key.clone(), x: 10.5, y: -4.0, size: None, types: false, create: "CREATE".into(), design: None }],
            virtuals: vec![VirtualRel {
                from: ColRef { key: key.clone(), column: "a".into() },
                to: ColRef { key: key.clone(), column: "b".into() },
            }],
            server_names: BTreeMap::from([(s, "local".to_string())]),
        };
        let json = serde_json::to_string_pretty(&f).unwrap();
        let back: ErFile = serde_json::from_str(&json).unwrap();
        assert_eq!(back.nodes[0].key, key);
        assert_eq!(back.nodes[0].x, 10.5);
        assert_eq!(back.virtuals, f.virtuals);
        assert_eq!(back.server_names[&s], "local");
        // Older files without the optional fields still load.
        let min: ErFile = serde_json::from_str(r#"{"version":1,"nodes":[]}"#).unwrap();
        assert!(min.virtuals.is_empty());
    }

    #[test]
    fn crop_and_png() {
        // 4x3 image, each pixel's red channel = its index.
        let raw: Vec<u8> = (0..12u8).flat_map(|i| [i, 0, 0, 255]).collect();
        let (c, w, h) = crop_rgba(&raw, [4, 3], 1, 1, 3, 3).unwrap();
        assert_eq!((w, h), (2, 2));
        assert_eq!(c.chunks(4).map(|p| p[0]).collect::<Vec<_>>(), vec![5, 6, 9, 10]);
        // Clamped to the image.
        let (_, w, h) = crop_rgba(&raw, [4, 3], 2, 0, 100, 100).unwrap();
        assert_eq!((w, h), (2, 3));
        assert!(crop_rgba(&raw, [4, 3], 3, 0, 2, 3).is_none());
        let png = encode_png(&c, 2, 2).unwrap();
        assert_eq!(&png[..8], &[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]);
    }

    #[test]
    fn colors() {
        assert_eq!(node_color(Some([9, 9, 9]), "x"), [9, 9, 9]);
        assert_eq!(node_color(None, "shop"), node_color(None, "shop"));
    }
}
