//! ER diagram tab: tables of one or more databases (possibly on different
//! connections), foreign-key and virtual relations, auto layout, SVG / PNG
//! export and saved layouts.

pub mod layout;
pub mod model;
pub mod svg;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use egui::{Align2, Color32, CornerRadius, FontId, Pos2, Rect, Sense, Shape, Stroke, StrokeKind, Vec2};
use serde::{Deserialize, Serialize};
use sqlvanta_core::db::meta::{ColumnInfo, ForeignKeyInfo};
use uuid::Uuid;

use self::layout::{Algo, LNode};
use self::model::{EdgeStyle, EndStyle, HEADER_H, ROW_H};
use super::{Action, AppCtx, ServerHandle, TabView};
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
            format!("{} (view)", self.key.table)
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
    error: Option<String>,
}

struct LoadOut {
    cols: Result<BTreeMap<String, Vec<ColumnInfo>>, String>,
    fks: Result<Vec<ForeignKeyInfo>, String>,
    views: HashSet<String>,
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

type Screenshot = Arc<Mutex<Option<Arc<egui::ColorImage>>>>;

enum PngStage {
    /// The view is being fitted and drawn without overlays.
    Prepare,
    Waiting(Screenshot, u32),
}

struct PngJob {
    path: PathBuf,
    stage: PngStage,
}

enum Deferred {
    OpenData(usize),
    OpenDesigner(usize),
    Remove(usize),
    SelectRelated(usize),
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
            let src = NodeKey {
                server: *server,
                database: db.clone(),
                table: fk.table.clone(),
            };
            let Some(&a) = index.get(&src) else { continue };
            let rdb = if fk.ref_schema.is_empty() { db.clone() } else { fk.ref_schema.clone() };
            let dst = NodeKey {
                server: *server,
                database: rdb,
                table: fk.ref_table.clone(),
            };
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

    png: Option<PngJob>,
}

impl ErTab {
    pub fn new(server: ServerHandle, database: String) -> Self {
        let pending = vec![PendingAdd {
            server: server.id,
            db: database.clone(),
            tables: None,
            pos: HashMap::new(),
        }];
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
            canvas_rect: Rect::NOTHING,
            show_types: true,
            keys_only: false,
            edge_style: EdgeStyle::Orthogonal,
            end_style: EndStyle::CrowsFoot,
            algo: Algo::Layered,
            clusters: true,
            link_mode: false,
            link_src: None,
            add_open: false,
            add_filter: String::new(),
            add_checked: BTreeSet::new(),
            png: None,
        }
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
                    return LoadOut {
                        cols: Err(m.clone()),
                        fks: Err(m),
                        views: HashSet::new(),
                    };
                }
            };
            let cols = conn.all_columns(&dbn).await.map_err(|e| e.to_string());
            let fks = conn.all_foreign_keys(&dbn).await.map_err(|e| e.to_string());
            let views = conn.list_objects(&dbn).await.map(|o| o.views.into_iter().collect()).unwrap_or_default();
            LoadOut { cols, fks, views }
        });
        self.loads.push(LoadJob {
            server: h.id,
            db: db.to_string(),
            task,
        });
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
                ctx.toasts.warn("A server of the diagram is not connected");
                continue;
            };
            let Some(data) = self.store.get(&(p.server, p.db.clone())) else {
                self.ensure_load(egui_ctx, &h, &p.db);
                keep.push(p);
                continue;
            };
            if let Some(e) = &data.error {
                ctx.toasts.error(format!("Could not load {}: {e}", p.db));
                continue;
            }
            let tables: Vec<String> = match &p.tables {
                Some(t) => t.clone(),
                None => data.cols.keys().cloned().collect(),
            };
            let color = node_color(h.color, &p.db);
            for t in tables {
                let key = NodeKey {
                    server: p.server,
                    database: p.db.clone(),
                    table: t.clone(),
                };
                if self.nodes.iter().any(|n| n.key == key) {
                    continue;
                }
                let Some(cols) = data.cols.get(&t) else { continue };
                let fk_cols: HashSet<&str> = data
                    .fks
                    .iter()
                    .filter(|f| f.table == t)
                    .flat_map(|f| f.columns.iter().map(|c| c.as_str()))
                    .collect();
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
                self.nodes.push(ErNode {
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
            n.size = model::node_size(&n.title(), &n.subtitle(), &rows, self.show_types);
        }
        edges
    }

    fn group_ids(&self) -> Vec<usize> {
        let groups: BTreeSet<(Uuid, &str)> = self.nodes.iter().map(|n| (n.key.server, n.key.database.as_str())).collect();
        let groups: Vec<(Uuid, &str)> = groups.into_iter().collect();
        self.nodes
            .iter()
            .map(|n| groups.iter().position(|g| *g == (n.key.server, n.key.database.as_str())).unwrap_or(0))
            .collect()
    }

    fn lnodes(&self) -> Vec<LNode> {
        let groups = self.group_ids();
        self.nodes
            .iter()
            .zip(&groups)
            .map(|(n, &g)| LNode {
                w: n.size[0],
                h: n.size[1],
                group: g,
            })
            .collect()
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
        r.map(|r| {
            if self.clusters {
                r.expand(layout::CLUSTER_PAD + layout::CLUSTER_LABEL)
            } else {
                r.expand(10.0)
            }
        })
    }

    fn fit(&mut self, canvas: Rect, max_zoom: f32) {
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
        layout::cluster_rects(&ln, &pos)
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
                        ty: self.show_types.then(|| n.cols[i].ty.clone()),
                        pk: n.cols[i].pk,
                        fk: n.cols[i].fk,
                    })
                    .collect(),
            })
            .collect();
        let edges = edges
            .iter()
            .map(|e| {
                let (a, b) = (&self.nodes[e.a], &self.nodes[e.b]);
                let ay = model::row_center_y(a.pos[1], a.row_of(e.ac));
                let by = model::row_center_y(b.pos[1], b.row_of(e.bc));
                svg::SceneEdge {
                    route: model::route(a.rect(), ay, b.rect(), by, self.edge_style),
                    dashed: e.virt,
                }
            })
            .collect();
        let clusters = if self.clusters {
            self.cluster_list()
                .into_iter()
                .map(|(label, rect, color)| svg::SceneCluster { label, rect, color })
                .collect()
        } else {
            Vec::new()
        };
        svg::Scene {
            nodes,
            edges,
            clusters,
            end_style: self.end_style,
            dark,
        }
    }

    fn export_svg(&mut self, ctx: &mut AppCtx) {
        let doc = svg::render(&self.scene(ctx.dark));
        if let Some(p) = rfd::FileDialog::new().add_filter("SVG", &["svg"]).set_file_name("diagram.svg").save_file() {
            match std::fs::write(&p, doc) {
                Ok(()) => ctx.toasts.success(format!("Saved {}", p.display())),
                Err(e) => ctx.toasts.error(format!("Could not save SVG: {e}")),
            }
        }
    }

    fn finish_png(&mut self, ctx: &mut AppCtx, ppp: f32, img: &egui::ColorImage, path: PathBuf) {
        let r = self.canvas_rect;
        let size = img.resolution();
        let px = |v: f32| (v * ppp).round().max(0.0) as usize;
        let Some((rgba, w, h)) = crop_rgba(img.as_raw(), size, px(r.min.x), px(r.min.y), px(r.max.x), px(r.max.y)) else {
            ctx.toasts.error("Could not capture the diagram");
            return;
        };
        match encode_png(&rgba, w, h).and_then(|b| std::fs::write(&path, b).map_err(|e| e.to_string())) {
            Ok(()) => ctx.toasts.success(format!("Saved {}", path.display())),
            Err(e) => ctx.toasts.error(format!("Could not save PNG: {e}")),
        }
    }

    // ---- save / load -----------------------------------------------------

    fn to_file(&self) -> ErFile {
        ErFile {
            version: 1,
            nodes: self
                .nodes
                .iter()
                .map(|n| FileNode {
                    key: n.key.clone(),
                    x: n.pos[0],
                    y: n.pos[1],
                })
                .collect(),
            virtuals: self.virtuals.clone(),
            server_names: self.nodes.iter().map(|n| (n.key.server, n.server_name.clone())).collect(),
        }
    }

    fn save_layout(&self, ctx: &mut AppCtx) {
        let Some(p) = rfd::FileDialog::new()
            .add_filter("ER diagram", &["json"])
            .set_file_name("diagram.sqlvanta-er.json")
            .save_file()
        else {
            return;
        };
        let res = serde_json::to_string_pretty(&self.to_file())
            .map_err(|e| e.to_string())
            .and_then(|s| std::fs::write(&p, s).map_err(|e| e.to_string()));
        match res {
            Ok(()) => ctx.toasts.success(format!("Saved {}", p.display())),
            Err(e) => ctx.toasts.error(format!("Could not save layout: {e}")),
        }
    }

    fn load_layout(&mut self, ctx: &mut AppCtx) {
        let Some(p) = rfd::FileDialog::new().add_filter("ER diagram", &["json"]).pick_file() else {
            return;
        };
        let res: Result<ErFile, String> = std::fs::read_to_string(&p)
            .map_err(|e| e.to_string())
            .and_then(|s| serde_json::from_str(&s).map_err(|e| e.to_string()));
        match res {
            Ok(f) => self.apply_file(ctx, f),
            Err(e) => ctx.toasts.error(format!("Could not read layout: {e}")),
        }
    }

    fn apply_file(&mut self, ctx: &mut AppCtx, file: ErFile) {
        // Map saved server ids to connected servers (by id, then by name).
        let mut remap: HashMap<Uuid, Uuid> = HashMap::new();
        let mut ids: BTreeSet<Uuid> = file.nodes.iter().map(|n| n.key.server).collect();
        ids.extend(file.virtuals.iter().flat_map(|v| [v.from.key.server, v.to.key.server]));
        for id in ids {
            if self.handle(ctx, id).is_some() {
                remap.insert(id, id);
            } else if let Some(name) = file.server_names.get(&id) {
                if let Some(s) = ctx.servers.values().find(|s| &s.name == name) {
                    remap.insert(id, s.id);
                }
            }
        }
        let mut skipped = 0;
        let mut batches: BTreeMap<(Uuid, String), PendingAdd> = BTreeMap::new();
        for n in &file.nodes {
            let Some(&sid) = remap.get(&n.key.server) else {
                skipped += 1;
                continue;
            };
            let b = batches.entry((sid, n.key.database.clone())).or_insert_with(|| PendingAdd {
                server: sid,
                db: n.key.database.clone(),
                tables: Some(Vec::new()),
                pos: HashMap::new(),
            });
            if let Some(t) = b.tables.as_mut() {
                t.push(n.key.table.clone());
            }
            b.pos.insert(n.key.table.clone(), [n.x, n.y]);
        }
        let fix = |mut c: ColRef, remap: &HashMap<Uuid, Uuid>| {
            c.key.server = *remap.get(&c.key.server)?;
            Some(c)
        };
        self.nodes.clear();
        self.selected.clear();
        self.link_src = None;
        self.virtuals = file
            .virtuals
            .into_iter()
            .filter_map(|v| {
                Some(VirtualRel {
                    from: fix(v.from, &remap)?,
                    to: fix(v.to, &remap)?,
                })
            })
            .collect();
        self.pending = batches.into_values().collect();
        if skipped > 0 {
            ctx.toasts.warn(format!("{skipped} table(s) skipped: their connection is not open"));
        }
    }

    // ---- UI --------------------------------------------------------------

    fn toolbar(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        ui.horizontal_wrapped(|ui| {
            if ui.selectable_label(self.add_open, "➕ Add tables…").clicked() {
                self.add_open = !self.add_open;
            }
            ui.separator();
            egui::ComboBox::from_id_salt("er_algo").selected_text(self.algo.label()).show_ui(ui, |ui| {
                for a in Algo::ALL {
                    ui.selectable_value(&mut self.algo, a, a.label());
                }
            });
            if ui.button("Auto layout").clicked() {
                self.auto_layout();
            }
            ui.checkbox(&mut self.clusters, "Clusters").on_hover_text("Group tables by connection and database");
            ui.separator();
            ui.checkbox(&mut self.show_types, "Types");
            ui.checkbox(&mut self.keys_only, "Keys only");
            egui::ComboBox::from_id_salt("er_edges")
                .selected_text(match self.edge_style {
                    EdgeStyle::Orthogonal => "Orthogonal",
                    EdgeStyle::Bezier => "Curved",
                })
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.edge_style, EdgeStyle::Orthogonal, "Orthogonal");
                    ui.selectable_value(&mut self.edge_style, EdgeStyle::Bezier, "Curved");
                });
            egui::ComboBox::from_id_salt("er_ends")
                .selected_text(match self.end_style {
                    EndStyle::CrowsFoot => "Crow's foot",
                    EndStyle::Arrow => "Arrows",
                })
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.end_style, EndStyle::CrowsFoot, "Crow's foot");
                    ui.selectable_value(&mut self.end_style, EndStyle::Arrow, "Arrows");
                });
            ui.separator();
            if ui
                .selectable_label(self.link_mode, "⤳ Virtual relation")
                .on_hover_text("Click a source column, then a target column")
                .clicked()
            {
                self.link_mode = !self.link_mode;
                self.link_src = None;
            }
            ui.separator();
            if ui.small_button("−").clicked() {
                self.zoom_about_center(1.0 / 1.2);
            }
            ui.label(format!("{:.0}%", self.zoom * 100.0));
            if ui.small_button("+").clicked() {
                self.zoom_about_center(1.2);
            }
            if ui.small_button("100%").clicked() {
                self.zoom_about_center(1.0 / self.zoom);
            }
            if ui.small_button("Fit").clicked() {
                self.want_fit = true;
            }
            ui.separator();
            ui.menu_button("Export ▾", |ui| {
                if ui.button("SVG file…").clicked() {
                    ui.close();
                    self.export_svg(ctx);
                }
                if ui.button("PNG image…").clicked() {
                    ui.close();
                    if let Some(p) = rfd::FileDialog::new().add_filter("PNG", &["png"]).set_file_name("diagram.png").save_file() {
                        self.png = Some(PngJob {
                            path: p,
                            stage: PngStage::Prepare,
                        });
                        self.want_fit = true;
                        ui.ctx().request_repaint();
                    }
                }
                if ui.button("Copy as SVG").clicked() {
                    ui.close();
                    let doc = svg::render(&self.scene(ctx.dark));
                    ui.ctx().copy_text(doc);
                    ctx.toasts.info("SVG copied to the clipboard");
                }
            });
            if ui.button("💾 Save layout").clicked() {
                self.save_layout(ctx);
            }
            if ui.button("📂 Load layout").clicked() {
                self.load_layout(ctx);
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
        ui.heading("Add tables");
        let mut servers: Vec<(Uuid, String)> = ctx.servers.values().map(|s| (s.id, s.name.clone())).collect();
        if !servers.iter().any(|(id, _)| *id == self.server.id) {
            servers.push((self.server.id, self.server.name.clone()));
        }
        servers.sort_by(|a, b| a.1.cmp(&b.1));
        let sel_name = self
            .add_server
            .and_then(|id| servers.iter().find(|s| s.0 == id))
            .map(|s| s.1.clone())
            .unwrap_or_else(|| "Choose a connection".into());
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
                ui.colored_label(theme::DANGER, e);
            }
            (None, None) => {
                ui.spinner();
            }
            (Some(names), None) => {
                let label = if h.session.capabilities().multiple_databases { "Database" } else { "Schema" };
                ui.label(label);
                egui::ComboBox::from_id_salt("er_add_db")
                    .selected_text(self.add_db.clone().unwrap_or_else(|| "Choose…".into()))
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
                ui.label("Loading tables…");
            });
            return;
        };
        if let Some(e) = &data.error {
            ui.colored_label(theme::DANGER, e);
            return;
        }
        let present: HashSet<&str> = self
            .nodes
            .iter()
            .filter(|n| n.key.server == sid && n.key.database == db)
            .map(|n| n.key.table.as_str())
            .collect();
        let all: Vec<String> = data.cols.keys().filter(|t| !present.contains(t.as_str())).cloned().collect();
        ui.add(egui::TextEdit::singleline(&mut self.add_filter).hint_text("Filter tables").desired_width(240.0));
        let f = self.add_filter.to_lowercase();
        let shown: Vec<&String> = all.iter().filter(|t| f.is_empty() || t.to_lowercase().contains(&f)).collect();
        ui.horizontal(|ui| {
            if ui.small_button("Select all").clicked() {
                self.add_checked.extend(shown.iter().map(|s| (*s).clone()));
            }
            if ui.small_button("None").clicked() {
                self.add_checked.clear();
            }
            ui.weak(format!("{} not in diagram", all.len()));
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
            if ui
                .add_enabled(!checked.is_empty(), egui::Button::new(format!("Add selected ({})", checked.len())))
                .clicked()
            {
                add = Some(checked.clone());
            }
            if ui.add_enabled(!all.is_empty(), egui::Button::new("Add all")).clicked() {
                add = Some(all.clone());
            }
        });
        if let Some(tables) = add {
            self.pending.push(PendingAdd {
                server: sid,
                db: db.clone(),
                tables: Some(tables),
                pos: HashMap::new(),
            });
            self.add_checked.clear();
        }

        if !self.virtuals.is_empty() {
            ui.separator();
            ui.strong("Virtual relations");
            let mut remove = None;
            for (i, v) in self.virtuals.iter().enumerate() {
                ui.horizontal(|ui| {
                    ui.label(format!("{}.{} → {}.{}", v.from.key.table, v.from.column, v.to.key.table, v.to.column));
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
        let exporting = self.png.is_some();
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

        if self.want_fit {
            self.want_fit = false;
            self.fit(rect, if exporting { 2.0 } else { 1.5 });
        }

        // Pan and zoom.
        let hovering = ui.rect_contains_pointer(rect);
        if hovering && !exporting {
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
        if bg.dragged_by(egui::PointerButton::Primary) {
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
        let ptr = ui.input(|i| i.pointer.hover_pos()).filter(|p| rect.contains(*p) && !exporting);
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
        let mut moved: Option<(usize, Vec2)> = None;
        let mut select_click: Option<(usize, bool)> = None;
        if !exporting {
            for i in 0..self.nodes.len() {
                let r = node_screen(&self.nodes[i]).intersect(rect);
                if r.width() <= 0.0 || r.height() <= 0.0 {
                    continue;
                }
                let resp = ui.interact(r, egui::Id::unique(self.id).with(("er_node", i)), Sense::click_and_drag());
                if resp.dragged_by(egui::PointerButton::Primary) && !self.link_mode {
                    if resp.drag_started() && !self.selected.contains(&i) {
                        self.selected.clear();
                        self.selected.insert(i);
                    }
                    moved = Some((i, resp.drag_delta() / zoom));
                }
                if resp.clicked() {
                    if self.link_mode {
                        if let Some(p) = resp.interact_pointer_pos() {
                            let w = to_world(p);
                            let n = &self.nodes[i];
                            let rel = w[1] - n.pos[1] - HEADER_H;
                            if rel >= 0.0 {
                                if let Some(&c) = n.visible.get((rel / ROW_H) as usize) {
                                    link_click = Some((i, c));
                                }
                            }
                        }
                    } else {
                        select_click = Some((i, ui.input(|inp| inp.modifiers.shift)));
                    }
                }
                if resp.double_clicked() && !self.link_mode {
                    open_table = Some(i);
                }
                resp.context_menu(|ui| {
                    if ui.button("Open data").clicked() {
                        deferred = Some(Deferred::OpenData(i));
                        ui.close();
                    }
                    if ui.button("Open designer").clicked() {
                        deferred = Some(Deferred::OpenDesigner(i));
                        ui.close();
                    }
                    if ui.button("Select related").clicked() {
                        deferred = Some(Deferred::SelectRelated(i));
                        ui.close();
                    }
                    ui.separator();
                    if ui.button("Remove from diagram").clicked() {
                        deferred = Some(Deferred::Remove(i));
                        ui.close();
                    }
                });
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
        }
        if let Some((n, c)) = link_click {
            match self.link_src.take() {
                None => self.link_src = Some((n, c)),
                Some((sn, sc)) => {
                    if (sn, sc) != (n, c) {
                        let rel = VirtualRel {
                            from: ColRef {
                                key: self.nodes[sn].key.clone(),
                                column: self.nodes[sn].cols[sc].name.clone(),
                            },
                            to: ColRef {
                                key: self.nodes[n].key.clone(),
                                column: self.nodes[n].cols[c].name.clone(),
                            },
                        };
                        if !self.virtuals.contains(&rel) {
                            self.virtuals.push(rel);
                            edges = self.refresh();
                        }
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
            });
        }
        if let Some(d) = deferred {
            match d {
                Deferred::OpenData(i) => {
                    let k = &self.nodes[i].key;
                    ctx.push(Action::OpenTable {
                        server: k.server,
                        database: k.database.clone(),
                        table: k.table.clone(),
                        is_view: self.nodes[i].is_view,
                    });
                }
                Deferred::OpenDesigner(i) => {
                    let k = self.nodes[i].key.clone();
                    if let Some(h) = self.handle(ctx, k.server) {
                        ctx.push(Action::OpenTab(Box::new(super::designer::DesignerTab::open(h, k.database, Some(k.table)))));
                    }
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
                    edges = self.refresh();
                }
            }
        }
        let hovered = if exporting { None } else { hovered.filter(|&h| h < self.nodes.len()) };

        // Painting.
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 0.0, bg_col);
        if !exporting {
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
        }

        if self.clusters {
            for (label, r, c) in self.cluster_list() {
                let sr = Rect::from_min_size(to_screen([r[0], r[1]]), Vec2::new(r[2], r[3]) * zoom);
                let col = theme::rgb(c);
                let cr = CornerRadius::same((10.0 * zoom).clamp(2.0, 14.0) as u8);
                painter.rect_filled(sr, cr, col.gamma_multiply(0.08));
                painter.rect_stroke(sr, cr, Stroke::new(1.0, col.gamma_multiply(0.5)), StrokeKind::Inside);
                if zoom > 0.2 {
                    painter.text(sr.min + Vec2::new(12.0, 14.0) * zoom, Align2::LEFT_CENTER, label, FontId::proportional((13.0 * zoom).max(8.0)), col);
                }
            }
        }

        let active: BTreeSet<usize> = if exporting {
            BTreeSet::new()
        } else {
            self.selected.iter().copied().chain(hovered).collect()
        };
        let arrow = self.end_style == EndStyle::Arrow;
        for e in &edges {
            let (a, b) = (&self.nodes[e.a], &self.nodes[e.b]);
            let ay = model::row_center_y(a.pos[1], a.row_of(e.ac));
            let by = model::row_center_y(b.pos[1], b.row_of(e.bc));
            let r = model::route(a.rect(), ay, b.rect(), by, self.edge_style);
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
            for m in model::end_marks(r.start(), r.a_dir, true, arrow)
                .into_iter()
                .chain(model::end_marks(r.end(), r.b_dir, false, arrow))
            {
                painter.line_segment([to_screen(m[0]), to_screen(m[1])], stroke);
            }
        }

        // Nodes.
        let key_col = if dark { Color32::from_rgb(0xe0, 0xb8, 0x4a) } else { Color32::from_rgb(0xb7, 0x79, 0x1f) };
        let radius = CornerRadius::same((6.0 * zoom).clamp(1.0, 10.0) as u8);
        let top_radius = CornerRadius {
            nw: radius.nw,
            ne: radius.ne,
            sw: 0,
            se: 0,
        };
        for (i, n) in self.nodes.iter().enumerate() {
            let r = node_screen(n);
            if !r.intersects(rect) {
                continue;
            }
            painter.rect_filled(r, radius, body_col);
            let hdr = Rect::from_min_size(r.min, Vec2::new(r.width(), HEADER_H * zoom));
            painter.rect_filled(hdr, top_radius, theme::rgb(n.color));
            let sel = !exporting && self.selected.contains(&i);
            let stroke = if sel {
                Stroke::new(2.0, theme::ACCENT)
            } else if Some(i) == hovered {
                Stroke::new(1.5, theme::ACCENT.gamma_multiply(0.7))
            } else {
                Stroke::new(1.0, border_col)
            };
            painter.rect_stroke(r, radius, stroke, StrokeKind::Inside);
            if zoom < 0.25 {
                continue;
            }
            let clip = painter.with_clip_rect(r.intersect(rect));
            clip.text(r.min + Vec2::new(10.0, 14.0) * zoom, Align2::LEFT_CENTER, n.title(), FontId::proportional(13.0 * zoom), Color32::WHITE);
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
                clip.text(Pos2::new(r.min.x + 30.0 * zoom, cy), Align2::LEFT_CENTER, &c.name, FontId::proportional(12.0 * zoom), text_col);
                if self.show_types {
                    clip.text(Pos2::new(r.max.x - 8.0 * zoom, cy), Align2::RIGHT_CENTER, &c.ty, FontId::proportional(11.0 * zoom), muted_col);
                }
            }
        }

        if !exporting {
            if self.link_mode {
                let msg = if self.link_src.is_some() {
                    "Now click the target column (Esc cancels)"
                } else {
                    "Click the source (foreign key) column"
                };
                painter.text(rect.min + Vec2::new(12.0, 14.0), Align2::LEFT_CENTER, msg, FontId::proportional(13.0), theme::ACCENT);
            }
            if self.nodes.is_empty() {
                let msg = if self.loads.is_empty() && self.pending.is_empty() {
                    "No tables yet — use “Add tables…”"
                } else {
                    "Loading…"
                };
                painter.text(rect.center(), Align2::CENTER_CENTER, msg, FontId::proportional(15.0), muted_col);
            }
            let status = format!(
                "{} tables · {} relations ({} virtual)",
                self.nodes.len(),
                edges.len(),
                edges.iter().filter(|e| e.virt).count()
            );
            painter.text(rect.left_bottom() + Vec2::new(10.0, -10.0), Align2::LEFT_BOTTOM, status, FontId::proportional(11.0), muted_col);
        }
    }
}

impl TabView for ErTab {
    fn title(&self) -> String {
        format!("ER · {}", self.database)
    }
    fn icon(&self) -> &'static str {
        "🔗"
    }
    fn server(&self) -> Option<Uuid> {
        Some(self.server.id)
    }

    fn ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        let egui_ctx = ui.ctx().clone();
        self.poll();
        self.process_pending(ctx, &egui_ctx);
        if !self.loads.is_empty() || !self.pending.is_empty() {
            egui_ctx.request_repaint_after(std::time::Duration::from_millis(100));
        }

        if self.png.is_none() {
            self.toolbar(ui, ctx);
            ui.separator();
            if self.add_open {
                egui::Panel::right("er_add_panel").resizable(true).default_size(280.0).show(ui, |ui| {
                    self.add_panel(ui, ctx);
                });
            }
        }
        self.canvas(ui, ctx);

        // PNG capture state machine.
        if let Some(mut job) = self.png.take() {
            egui_ctx.request_repaint();
            match job.stage {
                PngStage::Prepare => {
                    let slot: Screenshot = Arc::new(Mutex::new(None));
                    let s2 = slot.clone();
                    egui_ctx.request_screenshot(move |img| {
                        if let Ok(mut g) = s2.lock() {
                            *g = Some(img);
                        }
                    });
                    job.stage = PngStage::Waiting(slot, 0);
                    self.png = Some(job);
                }
                PngStage::Waiting(slot, frames) => {
                    let img = slot.lock().ok().and_then(|mut g| g.take());
                    match img {
                        Some(img) => {
                            let ppp = egui_ctx.pixels_per_point();
                            self.finish_png(ctx, ppp, &img, job.path);
                        }
                        None if frames > 300 => ctx.toasts.error("Timed out while capturing the diagram"),
                        None => {
                            job.stage = PngStage::Waiting(slot, frames + 1);
                            self.png = Some(job);
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(server: Uuid, db: &str, table: &str, cols: &[(&str, bool, bool)]) -> ErNode {
        ErNode {
            key: NodeKey {
                server,
                database: db.into(),
                table: table.into(),
            },
            server_name: "s".into(),
            color: [1, 2, 3],
            is_view: false,
            cols: cols
                .iter()
                .map(|(n, pk, fk)| ErCol {
                    name: n.to_string(),
                    ty: "int".into(),
                    pk: *pk,
                    fk: *fk,
                    keyish: false,
                })
                .collect(),
            visible: vec![],
            pos: [0.0, 0.0],
            size: [100.0, 100.0],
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
        store.insert(
            (s, "public".to_string()),
            DbData {
                fks: vec![fk("a", &["b_id"], "", "b", &["id"])],
                ..Default::default()
            },
        );
        assert!(build_edges(&mut nodes, &store, &[]).is_empty());
        nodes.push(node(s, "public", "b", &[("id", true, false)]));
        assert_eq!(build_edges(&mut nodes, &store, &[]).len(), 1);
    }

    #[test]
    fn virtual_relations_cross_connections() {
        let (s1, s2) = (Uuid::new_v4(), Uuid::new_v4());
        let mut nodes = vec![node(s1, "d1", "a", &[("x", false, false)]), node(s2, "d2", "b", &[("y", false, false)])];
        let v = VirtualRel {
            from: ColRef {
                key: nodes[0].key.clone(),
                column: "x".into(),
            },
            to: ColRef {
                key: nodes[1].key.clone(),
                column: "y".into(),
            },
        };
        let edges = build_edges(&mut nodes, &BTreeMap::new(), std::slice::from_ref(&v));
        assert_eq!(edges, vec![Edge { a: 0, ac: 0, b: 1, bc: 0, virt: true }]);
        assert!(nodes[0].cols[0].keyish && nodes[1].cols[0].keyish);
        // A relation to a missing column or node is ignored.
        let bad = VirtualRel {
            from: v.from.clone(),
            to: ColRef {
                key: nodes[1].key.clone(),
                column: "nope".into(),
            },
        };
        assert!(build_edges(&mut nodes, &BTreeMap::new(), &[bad]).is_empty());
    }

    #[test]
    fn file_round_trip() {
        let s = Uuid::new_v4();
        let key = NodeKey {
            server: s,
            database: "shop".into(),
            table: "orders".into(),
        };
        let f = ErFile {
            version: 1,
            nodes: vec![FileNode { key: key.clone(), x: 10.5, y: -4.0 }],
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
