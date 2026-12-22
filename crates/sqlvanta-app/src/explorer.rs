//! Object browser of one connection: server ➡ databases ➡ object folders ➡
//! objects ➡ columns and indexes. The selected node drives the menus, the
//! toolbar and the Table Data and Info tabs; every operation on an object is
//! an [`ObjCmd`], so menus, shortcuts and context menus stay in step.

use std::collections::{HashMap, HashSet};

use egui::{pos2, vec2, Key, Rect, RichText, Sense};
use sqlvanta_core::db::admin::{self, TableMaintenance};
use sqlvanta_core::db::meta::{self, ColumnInfo, DatabaseInfo, DbObjects, IndexInfo, ObjectKind};
use sqlvanta_core::engine::Dialect;
use uuid::Uuid;

use crate::icons::{self, menu_item, Icon};
use crate::runtime::{self, Task};
use crate::tabs::{self, Action, ServerHandle};
use crate::theme;

/// Builds the action for a prompt from (input, extra input).
type MakeAction = Box<dyn Fn(&str, &str) -> Result<Action, String>>;
/// A follow-up action computed in the background.
type SqlTask = Task<Result<Pending, String>>;

/// Result of a background lookup (actions themselves are not `Send`).
enum Pending {
    Query { database: String, sql: String },
    Insert(String),
}

/// Columns and indexes of a table.
type TableParts = (Vec<ColumnInfo>, Vec<IndexInfo>);

/// A node of the tree; also the key of the expanded set and the selection.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum Node {
    Server,
    Database(String),
    Folder(String, ObjectKind),
    Object(String, ObjectKind, String),
    /// Columns / indexes folder of a table: (database, table, is_index).
    Parts(String, String, bool),
    Column(String, String, String),
    Index(String, String, String),
    Note(String, String),
}

impl Node {
    pub fn database(&self) -> Option<&str> {
        match self {
            Node::Server => None,
            Node::Database(d)
            | Node::Folder(d, _)
            | Node::Object(d, _, _)
            | Node::Parts(d, _, _)
            | Node::Column(d, _, _)
            | Node::Index(d, _, _)
            | Node::Note(d, _) => Some(d),
        }
    }

    /// (database, table or view, is_view) when the node belongs to one.
    pub fn table(&self) -> Option<(&str, &str, bool)> {
        match self {
            Node::Object(d, ObjectKind::Table, t) | Node::Parts(d, t, _) | Node::Column(d, t, _) | Node::Index(d, t, _) => {
                Some((d, t, false))
            }
            Node::Object(d, ObjectKind::View, t) => Some((d, t, true)),
            _ => None,
        }
    }
}

/// Statement templates for "Paste SQL statement".
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Paste {
    Insert,
    Update,
    Delete,
    Select,
}

/// Operations on the selected object.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ObjCmd {
    Refresh,
    OpenTable,
    OpenTableNewTab,
    Paste(Paste),
    CreateDatabase,
    AlterDatabase,
    RenameDatabase,
    TruncateDatabase,
    DropDatabase,
    Create(ObjectKind),
    Alter,
    ManageIndexes,
    ForeignKeys,
    Rename,
    Duplicate,
    Truncate,
    Drop,
    Maintenance(TableMaintenance),
    ShowCreate,
    Backup,
    Restore,
    Import,
    DataGen,
    Compare,
    ErDiagram,
    QueryBuilder,
    Users,
    Processes,
    Dashboard,
    CopyName,
    Disconnect,
}

#[derive(Default)]
struct Tree {
    dbs: Option<Result<Vec<DatabaseInfo>, String>>,
    dbs_task: Task<Result<Vec<DatabaseInfo>, String>>,
    objects: HashMap<String, Result<DbObjects, String>>,
    obj_tasks: HashMap<String, Task<Result<DbObjects, String>>>,
    parts: HashMap<(String, String), TableParts>,
    part_tasks: HashMap<(String, String), Task<TableParts>>,
}

/// A text prompt (create database, rename table...).
struct Prompt {
    title: String,
    label: String,
    value: String,
    extra_label: Option<String>,
    extra: String,
    make: MakeAction,
    error: Option<String>,
}

struct Row {
    depth: usize,
    node: Node,
    icon: Option<Icon>,
    label: String,
    detail: String,
    expandable: bool,
}

pub struct Explorer {
    pub filter: String,
    pub show_system: bool,
    pub selected: Node,
    expanded: HashSet<Node>,
    tree: Tree,
    prompt: Option<Prompt>,
    edit_tasks: Vec<SqlTask>,
    pub focus_tree: bool,
    pub focus_filter: bool,
    scroll_to_selected: bool,
    /// Preference: double-click types the name into the editor.
    pub paste_names: bool,
    /// Preference: generated statements quote names only where needed.
    pub plain_names: bool,
    /// Colour picked in the server node's menu, for the shell to store.
    pub picked_color: Option<Option<[u8; 3]>>,
}

impl Default for Explorer {
    fn default() -> Self {
        Self {
            filter: String::new(),
            show_system: true,
            selected: Node::Server,
            expanded: [Node::Server].into(),
            tree: Tree::default(),
            prompt: None,
            edit_tasks: Vec::new(),
            focus_tree: false,
            focus_filter: false,
            scroll_to_selected: false,
            paste_names: false,
            plain_names: false,
            picked_color: None,
        }
    }
}

fn matches(filter: &str, name: &str) -> bool {
    filter.is_empty() || name.to_lowercase().contains(&filter.to_lowercase())
}

const FOLDERS: [(ObjectKind, Icon); 6] = [
    (ObjectKind::Table, Icon::Table),
    (ObjectKind::View, Icon::View),
    (ObjectKind::Procedure, Icon::Procedure),
    (ObjectKind::Function, Icon::Function),
    (ObjectKind::Trigger, Icon::Trigger),
    (ObjectKind::Event, Icon::Event),
];

fn names(o: &DbObjects, kind: ObjectKind) -> Vec<String> {
    match kind {
        ObjectKind::Table => o.tables.iter().map(|t| t.name.clone()).collect(),
        ObjectKind::View => o.views.clone(),
        ObjectKind::Procedure => o.procedures.iter().map(|r| r.name.clone()).collect(),
        ObjectKind::Function => o.functions.iter().map(|r| r.name.clone()).collect(),
        ObjectKind::Trigger => o.triggers.iter().map(|t| t.name.clone()).collect(),
        ObjectKind::Event => o.events.iter().map(|e| e.name.clone()).collect(),
    }
}

/// SQL template for a table's columns.
pub fn paste_sql(kind: Paste, dialect: Dialect, db: &str, table: &str, cols: &[ColumnInfo]) -> String {
    let t = dialect.qualified(db, table);
    let q: Vec<String> = cols.iter().map(|c| dialect.quote_ident(&c.name)).collect();
    let keys: Vec<&ColumnInfo> = cols.iter().filter(|c| c.key == "PRI").collect();
    let keys = if keys.is_empty() { cols.iter().collect() } else { keys };
    let cond = keys.iter().map(|c| format!("{} = '{}'", dialect.quote_ident(&c.name), c.name)).collect::<Vec<_>>().join("\n  AND ");
    match kind {
        Paste::Insert => format!(
            "INSERT INTO {t}\n  ({})\nVALUES\n  ({});\n",
            q.join(",\n   "),
            cols.iter().map(|c| format!("'{}'", c.name)).collect::<Vec<_>>().join(",\n   ")
        ),
        Paste::Update => format!(
            "UPDATE {t}\nSET\n  {}\nWHERE {cond};\n",
            cols.iter().map(|c| format!("{} = '{}'", dialect.quote_ident(&c.name), c.name)).collect::<Vec<_>>().join(",\n  ")
        ),
        Paste::Delete => format!("DELETE FROM {t}\nWHERE {cond};\n"),
        Paste::Select => {
            let list = if q.is_empty() { "*".to_string() } else { q.join(",\n  ") };
            match dialect {
                Dialect::SqlServer => format!("SELECT TOP 1000\n  {list}\nFROM {t};\n"),
                Dialect::MySql => format!("SELECT\n  {list}\nFROM {t}\nLIMIT 0, 1000;\n"),
                _ => format!("SELECT\n  {list}\nFROM {t}\nLIMIT 1000;\n"),
            }
        }
    }
}

impl Explorer {
    /// Reload databases (database = None) or one database's objects.
    pub fn refresh(&mut self, database: Option<&str>) {
        let t = &mut self.tree;
        match database {
            None => {
                t.objects.clear();
                t.parts.clear();
            }
            Some(d) => {
                t.objects.remove(d);
                t.parts.retain(|(db, _), _| db != d);
            }
        }
        t.dbs = None;
    }

    pub fn collapse_all(&mut self) {
        self.expanded = [Node::Server].into();
    }

    pub fn databases(&self) -> Vec<String> {
        match &self.tree.dbs {
            Some(Ok(v)) => v.iter().map(|d| d.name.clone()).collect(),
            _ => Vec::new(),
        }
    }

    pub fn select_database(&mut self, db: &str) {
        if self.selected.database() != Some(db) {
            self.selected = Node::Database(db.to_string());
            self.scroll_to_selected = true;
        }
    }

    /// Select a node and open the folders above it.
    pub fn reveal(&mut self, n: Node) {
        self.expanded.insert(Node::Server);
        if let Some(d) = n.database() {
            self.expanded.insert(Node::Database(d.to_string()));
            if let Node::Object(d, k, _) | Node::Folder(d, k) = &n {
                self.expanded.insert(Node::Folder(d.clone(), *k));
            }
        }
        self.selected = n;
        self.scroll_to_selected = true;
    }

    fn poll(&mut self, ctx: &egui::Context, s: &ServerHandle) {
        let t = &mut self.tree;
        if let Some(mut r) = t.dbs_task.take() {
            if let Ok(list) = &mut r {
                list.retain(|d| s.session.profile().shows_database(&d.name));
            }
            t.dbs = Some(r);
        }
        if t.dbs.is_none() && !t.dbs_task.is_running() {
            let session = s.session.clone();
            t.dbs_task = runtime::spawn(ctx, async move {
                let mut c = session.conn().await.map_err(|e| e.to_string())?;
                c.list_databases().await.map_err(|e| e.to_string())
            });
        }
        let done: Vec<String> = t.obj_tasks.iter_mut().filter_map(|(k, v)| v.poll().then(|| k.clone())).collect();
        for k in done {
            if let Some(v) = t.obj_tasks.remove(&k).and_then(|mut x| x.take()) {
                t.objects.insert(k, v);
            }
        }
        let done: Vec<(String, String)> = t.part_tasks.iter_mut().filter_map(|(k, v)| v.poll().then(|| k.clone())).collect();
        for k in done {
            if let Some(v) = t.part_tasks.remove(&k).and_then(|mut x| x.take()) {
                t.parts.insert(k, v);
            }
        }
    }

    fn need_objects(&mut self, ctx: &egui::Context, s: &ServerHandle, db: &str) {
        let t = &mut self.tree;
        if t.objects.contains_key(db) || t.obj_tasks.contains_key(db) {
            return;
        }
        let (session, d) = (s.session.clone(), db.to_string());
        t.obj_tasks.insert(
            db.to_string(),
            runtime::spawn(ctx, async move {
                let mut c = session.conn().await.map_err(|e| e.to_string())?;
                c.list_objects(&d).await.map_err(|e| e.to_string())
            }),
        );
    }

    fn need_parts(&mut self, ctx: &egui::Context, s: &ServerHandle, db: &str, table: &str) {
        let key = (db.to_string(), table.to_string());
        let t = &mut self.tree;
        if t.parts.contains_key(&key) || t.part_tasks.contains_key(&key) {
            return;
        }
        let session = s.session.clone();
        let (d, n) = key.clone();
        t.part_tasks.insert(
            key,
            runtime::spawn(ctx, async move {
                match session.conn().await {
                    Ok(mut c) => (c.columns(&d, &n).await.unwrap_or_default(), c.indexes(&d, &n).await.unwrap_or_default()),
                    Err(_) => Default::default(),
                }
            }),
        );
    }

    /// Flatten the expanded part of the tree into rows.
    fn rows(&mut self, ctx: &egui::Context, s: &ServerHandle) -> Vec<Row> {
        let mut out = vec![Row {
            depth: 0,
            node: Node::Server,
            icon: Some(Icon::Server),
            label: s.session.profile().display_target(),
            detail: s.session.info().version.clone(),
            expandable: true,
        }];
        if !self.expanded.contains(&Node::Server) {
            return out;
        }
        let note = |depth, db: &str, text: &str| Row {
            depth,
            node: Node::Note(db.into(), text.into()),
            icon: None,
            label: text.into(),
            detail: String::new(),
            expandable: false,
        };
        let dbs: Vec<String> = match &self.tree.dbs {
            None => {
                out.push(note(1, "", "Loading…"));
                return out;
            }
            Some(Err(e)) => {
                out.push(note(1, "", e));
                return out;
            }
            Some(Ok(d)) => d.iter().map(|d| d.name.clone()).filter(|d| self.show_system || !meta::is_system_schema(d)).collect(),
        };
        let caps = s.session.capabilities();
        // The filter narrows the tables of the current database.
        let filter = self.filter.clone();
        let current = self.selected.database().map(str::to_string);
        for db in dbs {
            let node = Node::Database(db.clone());
            let filtering = !filter.is_empty() && current.as_deref() == Some(db.as_str());
            out.push(Row {
                depth: 1,
                node: node.clone(),
                icon: Some(Icon::Database),
                label: db.clone(),
                detail: String::new(),
                expandable: true,
            });
            if !self.expanded.contains(&node) && !filtering {
                continue;
            }
            self.need_objects(ctx, s, &db);
            let o = match self.tree.objects.get(&db) {
                None => {
                    out.push(note(2, &db, "Loading…"));
                    continue;
                }
                Some(Err(e)) => {
                    out.push(note(2, &db, e));
                    continue;
                }
                Some(Ok(o)) => o.clone(),
            };
            for (kind, icon) in FOLDERS {
                let supported = match kind {
                    ObjectKind::Procedure => caps.procedures,
                    ObjectKind::Function => caps.functions,
                    ObjectKind::Trigger => caps.triggers,
                    ObjectKind::Event => caps.events,
                    _ => true,
                };
                if !supported {
                    continue;
                }
                let all = names(&o, kind);
                let shown: Vec<String> = all.iter().filter(|n| !filtering || matches(&filter, n)).cloned().collect();
                if filtering && shown.is_empty() {
                    continue;
                }
                let folder = Node::Folder(db.clone(), kind);
                out.push(Row {
                    depth: 2,
                    node: folder.clone(),
                    icon: Some(icon),
                    label: kind.plural().into(),
                    detail: shown.len().to_string(),
                    expandable: !shown.is_empty(),
                });
                if !self.expanded.contains(&folder) && !filtering {
                    continue;
                }
                for n in shown {
                    let is_table = matches!(kind, ObjectKind::Table | ObjectKind::View);
                    let node = Node::Object(db.clone(), kind, n.clone());
                    let detail = o
                        .tables
                        .iter()
                        .find(|t| kind == ObjectKind::Table && t.name == n)
                        .map(|t| format!("{} · ~{} rows · {}", t.engine, t.rows, human_bytes(t.data_length + t.index_length)))
                        .unwrap_or_default();
                    out.push(Row { depth: 3, node: node.clone(), icon: Some(icon), label: n.clone(), detail, expandable: is_table });
                    if !is_table || !self.expanded.contains(&node) {
                        continue;
                    }
                    self.need_parts(ctx, s, &db, &n);
                    let Some((cols, idx)) = self.tree.parts.get(&(db.clone(), n.clone())).cloned() else {
                        out.push(note(4, &db, "Loading…"));
                        continue;
                    };
                    let cnode = Node::Parts(db.clone(), n.clone(), false);
                    out.push(Row {
                        depth: 4,
                        node: cnode.clone(),
                        icon: Some(Icon::Folder),
                        label: "Columns".into(),
                        detail: cols.len().to_string(),
                        expandable: !cols.is_empty(),
                    });
                    if self.expanded.contains(&cnode) {
                        for c in &cols {
                            out.push(Row {
                                depth: 5,
                                node: Node::Column(db.clone(), n.clone(), c.name.clone()),
                                icon: Some(if c.key == "PRI" { Icon::Key } else { Icon::Column }),
                                label: format!("{}, {}{}", c.name, c.column_type, if c.nullable { ", Nullable" } else { "" }),
                                detail: c.comment.clone(),
                                expandable: false,
                            });
                        }
                    }
                    if kind == ObjectKind::Table {
                        let inode = Node::Parts(db.clone(), n.clone(), true);
                        out.push(Row {
                            depth: 4,
                            node: inode.clone(),
                            icon: Some(Icon::Folder),
                            label: "Indexes".into(),
                            detail: idx.len().to_string(),
                            expandable: !idx.is_empty(),
                        });
                        if self.expanded.contains(&inode) {
                            for i in &idx {
                                let c: Vec<&str> = i.columns.iter().map(|c| c.name.as_str()).collect();
                                out.push(Row {
                                    depth: 5,
                                    node: Node::Index(db.clone(), n.clone(), i.name.clone()),
                                    icon: Some(if i.is_primary() { Icon::Key } else { Icon::Index }),
                                    label: format!(
                                        "{} ({}){}",
                                        i.name,
                                        c.join(", "),
                                        if i.unique && !i.is_primary() { ", Unique" } else { "" }
                                    ),
                                    detail: i.index_type.clone(),
                                    expandable: false,
                                });
                            }
                        }
                    }
                }
            }
        }
        out
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, s: &ServerHandle, actions: &mut Vec<Action>, toasts: &mut crate::toast::Toasts) {
        let ctx = ui.ctx().clone();
        self.poll(&ctx, s);
        let mut i = 0;
        while i < self.edit_tasks.len() {
            if let Some(r) = self.edit_tasks[i].take() {
                match r {
                    Ok(Pending::Query { database, sql }) => actions.push(Action::OpenQuery { server: s.id, database: Some(database), sql }),
                    Ok(Pending::Insert(sql)) => actions.push(Action::InsertSql { server: s.id, sql }),
                    Err(e) => toasts.error(e),
                }
                self.edit_tasks.remove(i);
            } else {
                i += 1;
            }
        }

        let what =
            self.selected.database().map(|d| format!("Filter tables in {d}")).unwrap_or_else(|| "Select a database to filter".into());
        ui.add(egui::Label::new(RichText::new(what).small()).truncate());
        let f = ui.add_enabled(
            self.selected.database().is_some(),
            egui::TextEdit::singleline(&mut self.filter).hint_text("Filter (Ctrl+Shift+B)").desired_width(f32::INFINITY),
        );
        if std::mem::take(&mut self.focus_filter) {
            f.request_focus();
        }
        ui.add_space(2.0);

        let rows = self.rows(&ctx, s);
        let tree_id = ui.scope_id().with("tree");
        if std::mem::take(&mut self.focus_tree) {
            ctx.memory_mut(|m| m.request_focus(tree_id));
        }
        self.keyboard(ui, tree_id, &rows, s, actions);

        let dark = ui.visuals().dark_mode;
        let font = theme::font(theme::Area::Tree, egui::TextStyle::Body.resolve(ui.style()).size);
        let row_h = ui.fonts_mut(|f| f.row_height(&font)) + 5.0;
        let current_db = self.selected.database().map(str::to_string);
        let mut area = egui::ScrollArea::both().auto_shrink([false, false]).id_salt("tree-scroll");
        if std::mem::take(&mut self.scroll_to_selected) {
            if let Some(i) = rows.iter().position(|r| r.node == self.selected) {
                area = area.vertical_scroll_offset((i as f32 * row_h - ui.available_height() * 0.4).max(0.0));
            }
        }
        ui.spacing_mut().item_spacing.y = 0.0;
        area.show_rows(ui, row_h, rows.len(), |ui, range| {
            for r in &rows[range] {
                self.row_ui(ui, tree_id, r, row_h, dark, current_db.as_deref(), s, actions);
            }
        });
        self.prompt_ui(&ctx, actions);
    }

    fn keyboard(&mut self, ui: &mut egui::Ui, id: egui::Id, rows: &[Row], s: &ServerHandle, actions: &mut Vec<Action>) {
        // Register the tree as a focusable widget that keeps the arrow keys.
        ui.interact(Rect::NOTHING, id, Sense::focusable_noninteractive());
        if !ui.memory(|m| m.has_focus(id)) {
            return;
        }
        ui.memory_mut(|m| {
            m.set_focus_lock_filter(id, egui::EventFilter { vertical_arrows: true, horizontal_arrows: true, ..Default::default() })
        });
        let (up, down, left, right, enter) = ui.input(|i| {
            (
                i.key_pressed(Key::ArrowUp),
                i.key_pressed(Key::ArrowDown),
                i.key_pressed(Key::ArrowLeft),
                i.key_pressed(Key::ArrowRight),
                i.key_pressed(Key::Enter),
            )
        });
        let at = rows.iter().position(|r| r.node == self.selected).unwrap_or(0);
        if up || down {
            let n = if up { at.saturating_sub(1) } else { (at + 1).min(rows.len() - 1) };
            self.selected = rows[n].node.clone();
            self.scroll_to_selected = true;
        }
        if right && rows[at].expandable {
            self.expanded.insert(rows[at].node.clone());
        }
        if left && !self.expanded.remove(&rows[at].node) {
            if let Some(p) = rows[..at].iter().rev().find(|r| r.depth < rows[at].depth) {
                self.selected = p.node.clone();
            }
        }
        if enter && self.selected.table().is_some() {
            self.exec(ObjCmd::OpenTable, ui.ctx(), s, actions);
        }
        let (rename, drop, empty, collapse) = ui.input_mut(|i| {
            (
                i.consume_key(egui::Modifiers::NONE, Key::F2),
                i.consume_key(egui::Modifiers::NONE, Key::Delete),
                i.consume_key(egui::Modifiers::SHIFT, Key::Delete),
                i.consume_key(egui::Modifiers::SHIFT, Key::Minus),
            )
        });
        let is_db = matches!(self.selected, Node::Database(_));
        for (on, db, other) in [
            (rename, ObjCmd::RenameDatabase, ObjCmd::Rename),
            (drop, ObjCmd::DropDatabase, ObjCmd::Drop),
            (empty, ObjCmd::TruncateDatabase, ObjCmd::Truncate),
        ] {
            if on {
                self.exec(if is_db { db } else { other }, ui.ctx(), s, actions);
            }
        }
        if collapse {
            self.collapse_all();
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn row_ui(
        &mut self,
        ui: &mut egui::Ui,
        tree_id: egui::Id,
        r: &Row,
        row_h: f32,
        dark: bool,
        current_db: Option<&str>,
        s: &ServerHandle,
        actions: &mut Vec<Action>,
    ) {
        let indent = r.depth as f32 * 16.0;
        let bold = matches!(&r.node, Node::Database(d) if Some(d.as_str()) == current_db);
        let font = theme::font(theme::Area::Tree, egui::TextStyle::Body.resolve(ui.style()).size);
        let color = if matches!(r.node, Node::Note(..)) { theme::muted(ui) } else { ui.visuals().text_color() };
        let mut label = r.label.clone();
        if matches!(r.node, Node::Folder(..)) && !r.detail.is_empty() {
            label = format!("{label} ({})", r.detail);
        }
        let galley = ui.painter().layout_no_wrap(label, font, if bold { ui.visuals().strong_text_color() } else { color });
        let want = indent + 40.0 + galley.size().x + 8.0;
        let (rect, resp) = ui.allocate_exact_size(vec2(want.max(ui.available_width()), row_h), Sense::click());
        let selected = self.selected == r.node;
        if selected {
            ui.painter().rect_filled(rect, 0.0, ui.visuals().selection.bg_fill);
        } else if bold || resp.hovered() {
            ui.painter().rect_filled(rect, 0.0, theme::ACCENT.gamma_multiply(0.10));
        }
        let mid = rect.center().y;
        // Expander box.
        let toggle = Rect::from_center_size(pos2(rect.left() + indent + 8.0, mid), vec2(10.0, 10.0));
        let open = self.expanded.contains(&r.node);
        if r.expandable {
            let st = egui::Stroke::new(1.0, theme::muted(ui));
            ui.painter().rect_stroke(toggle, 1.0, st, egui::StrokeKind::Middle);
            ui.painter().hline(toggle.shrink(2.5).x_range(), mid, st);
            if !open {
                ui.painter().vline(toggle.center().x, toggle.shrink(2.5).y_range(), st);
            }
        }
        let mut x = rect.left() + indent + 18.0;
        if let Some(icon) = r.icon {
            icons::paint(ui.painter(), Rect::from_center_size(pos2(x + 8.0, mid), vec2(14.0, 14.0)), icon, dark, None);
            x += 20.0;
        }
        let pos = pos2(x, mid - galley.size().y / 2.0);
        if bold {
            // No bold face is bundled: overprint half a pixel to the right.
            ui.painter().galley(pos + vec2(0.5, 0.0), galley.clone(), color);
        }
        ui.painter().galley(pos, galley, color);
        resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::TreeItem, true, selected, &r.label));

        let on_toggle = resp.interact_pointer_pos().is_some_and(|p| toggle.expand(4.0).contains(p));
        if resp.clicked() || resp.secondary_clicked() {
            ui.memory_mut(|m| m.request_focus(tree_id));
            if !matches!(r.node, Node::Note(..)) {
                self.selected = r.node.clone();
            }
        }
        if r.expandable
            && ((resp.clicked() && on_toggle) || (resp.double_clicked() && !on_toggle && self.selected.table().is_none()))
            && !self.expanded.remove(&r.node)
        {
            self.expanded.insert(r.node.clone());
        }
        let typed = self.paste_names.then(|| self.typed_name(s)).flatten();
        if let Some(sql) = typed.filter(|_| resp.double_clicked() && !on_toggle) {
            actions.push(Action::InsertSql { server: s.id, sql });
        } else if resp.double_clicked() && !on_toggle {
            match &r.node {
                Node::Object(_, ObjectKind::Table | ObjectKind::View, _) => self.exec(ObjCmd::OpenTable, ui.ctx(), s, actions),
                Node::Object(..) => self.exec(ObjCmd::Alter, ui.ctx(), s, actions),
                Node::Parts(..) if !self.expanded.remove(&r.node) => {
                    self.expanded.insert(r.node.clone());
                }
                Node::Index(..) => self.exec(ObjCmd::ManageIndexes, ui.ctx(), s, actions),
                _ => {}
            }
        }
        let resp = if r.detail.is_empty() || matches!(r.node, Node::Folder(..)) { resp } else { resp.on_hover_text(&r.detail) };
        resp.context_menu(|ui| {
            if let Some(cmd) = self.node_menu(ui, s) {
                self.exec(cmd, &ui.ctx().clone(), s, actions);
            }
        });
    }

    /// The selected object's name as written into the editor on double-click.
    fn typed_name(&self, s: &ServerHandle) -> Option<String> {
        let name = match &self.selected {
            Node::Object(_, _, n) | Node::Column(_, _, n) | Node::Index(_, _, n) => n,
            _ => return None,
        };
        let quoted = s.session.dialect().quote_ident(name);
        Some(if self.plain_names { sqlvanta_core::sql::ident::unquote_plain(&quoted) } else { quoted })
    }

    /// Context menu of the selected node.
    fn node_menu(&mut self, ui: &mut egui::Ui, s: &ServerHandle) -> Option<ObjCmd> {
        let mut cmd = None;
        match &self.selected {
            Node::Server => {
                item(ui, self, s, &mut cmd, ObjCmd::CreateDatabase);
                ui.separator();
                for c in [ObjCmd::Users, ObjCmd::Processes, ObjCmd::Dashboard] {
                    item(ui, self, s, &mut cmd, c);
                }
                ui.separator();
                for c in [ObjCmd::Backup, ObjCmd::Restore, ObjCmd::Compare] {
                    item(ui, self, s, &mut cmd, c);
                }
                ui.separator();
                item(ui, self, s, &mut cmd, ObjCmd::Refresh);
                item(ui, self, s, &mut cmd, ObjCmd::Disconnect);
                ui.separator();
                ui.menu_button("      Change object browser colour", |ui| {
                    if let Some(c) = theme::color_swatches(ui, s.color) {
                        self.picked_color = Some(c);
                        ui.close();
                    }
                });
            }
            Node::Database(_) | Node::Folder(_, ObjectKind::Table) => {
                item(ui, self, s, &mut cmd, ObjCmd::Create(ObjectKind::Table));
                ui.menu_button("      Create other object", |ui| {
                    for k in [ObjectKind::View, ObjectKind::Procedure, ObjectKind::Function, ObjectKind::Trigger, ObjectKind::Event] {
                        item(ui, self, s, &mut cmd, ObjCmd::Create(k));
                    }
                });
                ui.separator();
                for c in [ObjCmd::CreateDatabase, ObjCmd::AlterDatabase] {
                    item(ui, self, s, &mut cmd, c);
                }
                ui.menu_button("      More database operations", |ui| {
                    for c in [ObjCmd::RenameDatabase, ObjCmd::TruncateDatabase, ObjCmd::DropDatabase, ObjCmd::CopyName] {
                        item(ui, self, s, &mut cmd, c);
                    }
                });
                ui.separator();
                for c in [ObjCmd::Backup, ObjCmd::Restore, ObjCmd::Compare] {
                    item(ui, self, s, &mut cmd, c);
                }
                ui.separator();
                for c in [ObjCmd::QueryBuilder, ObjCmd::ErDiagram] {
                    item(ui, self, s, &mut cmd, c);
                }
                ui.separator();
                item(ui, self, s, &mut cmd, ObjCmd::Refresh);
            }
            Node::Folder(_, k) => {
                item(ui, self, s, &mut cmd, ObjCmd::Create(*k));
                item(ui, self, s, &mut cmd, ObjCmd::Refresh);
            }
            Node::Object(_, ObjectKind::Table, _) | Node::Parts(..) | Node::Column(..) | Node::Index(..) => {
                ui.menu_button("      Paste SQL statement", |ui| {
                    for p in [Paste::Insert, Paste::Update, Paste::Delete, Paste::Select] {
                        item(ui, self, s, &mut cmd, ObjCmd::Paste(p));
                    }
                });
                ui.separator();
                for c in [
                    ObjCmd::OpenTable,
                    ObjCmd::OpenTableNewTab,
                    ObjCmd::Create(ObjectKind::Table),
                    ObjCmd::Alter,
                    ObjCmd::ManageIndexes,
                    ObjCmd::ForeignKeys,
                ] {
                    item(ui, self, s, &mut cmd, c);
                }
                ui.menu_button("      More table operations", |ui| {
                    for c in [
                        ObjCmd::Rename,
                        ObjCmd::Duplicate,
                        ObjCmd::Truncate,
                        ObjCmd::Drop,
                        ObjCmd::ShowCreate,
                        ObjCmd::DataGen,
                        ObjCmd::CopyName,
                    ] {
                        item(ui, self, s, &mut cmd, c);
                    }
                    ui.separator();
                    for m in [TableMaintenance::Analyze, TableMaintenance::Check, TableMaintenance::Optimize, TableMaintenance::Repair] {
                        item(ui, self, s, &mut cmd, ObjCmd::Maintenance(m));
                    }
                });
                ui.separator();
                item(ui, self, s, &mut cmd, ObjCmd::Backup);
                item(ui, self, s, &mut cmd, ObjCmd::Import);
                ui.separator();
                item(ui, self, s, &mut cmd, ObjCmd::Create(ObjectKind::Trigger));
                item(ui, self, s, &mut cmd, ObjCmd::Refresh);
            }
            Node::Object(_, k, _) => {
                if *k == ObjectKind::View {
                    item(ui, self, s, &mut cmd, ObjCmd::OpenTable);
                    item(ui, self, s, &mut cmd, ObjCmd::OpenTableNewTab);
                    item(ui, self, s, &mut cmd, ObjCmd::Paste(Paste::Select));
                    ui.separator();
                }
                for c in [ObjCmd::Create(*k), ObjCmd::Alter, ObjCmd::Rename, ObjCmd::Drop, ObjCmd::CopyName, ObjCmd::Refresh] {
                    item(ui, self, s, &mut cmd, c);
                }
            }
            Node::Note(..) => {
                item(ui, self, s, &mut cmd, ObjCmd::Refresh);
            }
        }
        cmd
    }

    /// Can `cmd` run on the current selection of this engine?
    pub fn enabled(&self, cmd: ObjCmd, s: &ServerHandle) -> bool {
        let caps = s.session.capabilities();
        let mysql = matches!(s.session.dialect(), Dialect::MySql);
        let ro = s.session.profile().read_only;
        let db = self.selected.database().is_some_and(|d| !d.is_empty());
        let table = self.selected.table().is_some_and(|t| !t.2);
        let object = matches!(self.selected, Node::Object(..));
        match cmd {
            ObjCmd::Refresh | ObjCmd::Disconnect | ObjCmd::Dashboard => true,
            ObjCmd::OpenTable | ObjCmd::OpenTableNewTab => self.selected.table().is_some(),
            ObjCmd::Paste(Paste::Select) => self.selected.table().is_some(),
            ObjCmd::Paste(_) => table,
            ObjCmd::CreateDatabase => caps.create_database && !ro,
            ObjCmd::DropDatabase => caps.create_database && db && !ro,
            ObjCmd::AlterDatabase | ObjCmd::RenameDatabase | ObjCmd::TruncateDatabase => mysql && db && !ro,
            ObjCmd::Create(ObjectKind::Table) => caps.table_designer && db && !ro,
            ObjCmd::Create(_) => mysql && db && !ro,
            ObjCmd::Alter => (table && caps.table_designer || object) && !ro,
            ObjCmd::ManageIndexes | ObjCmd::ForeignKeys => table && caps.table_designer && !ro,
            ObjCmd::Rename => {
                !ro && matches!(self.selected, Node::Object(..))
                    && (table || (mysql && matches!(self.selected, Node::Object(_, ObjectKind::View, _))))
            }
            ObjCmd::Duplicate | ObjCmd::Maintenance(_) => mysql && table && !ro,
            ObjCmd::Truncate | ObjCmd::Import | ObjCmd::DataGen => table && !ro,
            ObjCmd::Drop => (object || table) && !ro,
            ObjCmd::ShowCreate => object || table,
            ObjCmd::Backup | ObjCmd::Restore => caps.backup,
            ObjCmd::Compare => caps.schema_compare,
            ObjCmd::ErDiagram | ObjCmd::QueryBuilder => db,
            ObjCmd::Users => caps.users,
            ObjCmd::Processes => caps.processlist,
            ObjCmd::CopyName => self.selected != Node::Server,
        }
    }

    /// The object `cmd` applies to: (database, kind, name).
    fn target(&self) -> Option<(String, ObjectKind, String)> {
        match &self.selected {
            Node::Object(d, k, n) => Some((d.clone(), *k, n.clone())),
            n => n.table().map(|(d, t, _)| (d.to_string(), ObjectKind::Table, t.to_string())),
        }
    }

    /// Run a command on the selection. Disabled commands do nothing.
    pub fn exec(&mut self, cmd: ObjCmd, ctx: &egui::Context, s: &ServerHandle, actions: &mut Vec<Action>) {
        if !self.enabled(cmd, s) {
            return;
        }
        let sid = s.id;
        let dialect = s.session.dialect();
        let db = self.selected.database().unwrap_or_default().to_string();
        let target = self.target();
        let tab = |t: Box<dyn tabs::TabView>| Action::OpenTab(t);
        match cmd {
            ObjCmd::Refresh => actions.push(Action::Refresh { server: sid, database: (!db.is_empty()).then_some(db) }),
            ObjCmd::OpenTable | ObjCmd::OpenTableNewTab => {
                if let Some((d, t, v)) = self.selected.table() {
                    let (database, table) = (d.to_string(), t.to_string());
                    actions.push(Action::OpenTable { server: sid, database, table, is_view: v, new_tab: cmd == ObjCmd::OpenTableNewTab });
                }
            }
            ObjCmd::Paste(kind) => {
                if let Some((d, t, _)) = self.selected.table() {
                    let (session, d, t) = (s.session.clone(), d.to_string(), t.to_string());
                    let plain = self.plain_names;
                    self.edit_tasks.push(runtime::spawn(ctx, async move {
                        let mut c = session.conn().await.map_err(|e| e.to_string())?;
                        let cols = c.columns(&d, &t).await.map_err(|e| e.to_string())?;
                        let sql = paste_sql(kind, dialect, &d, &t, &cols);
                        Ok(Pending::Insert(if plain { sqlvanta_core::sql::ident::unquote_plain(&sql) } else { sql }))
                    }));
                }
            }
            ObjCmd::CreateDatabase => self.prompt_create_database(s),
            ObjCmd::AlterDatabase => {
                self.prompt = Some(Prompt {
                    title: format!("Alter database {db}"),
                    label: "Collation (the character set follows from it)".into(),
                    value: match &self.tree.dbs {
                        Some(Ok(v)) => v.iter().find(|x| x.name == db).map(|x| x.collation.clone()).unwrap_or_default(),
                        _ => String::new(),
                    },
                    extra_label: None,
                    extra: String::new(),
                    make: Box::new(move |coll, _| {
                        let sql = admin::alter_database_sql(&db, "", coll).map_err(|e| e.to_string())?;
                        Ok(run(sid, None, vec![sql], "Database altered".into()))
                    }),
                    error: None,
                });
            }
            ObjCmd::RenameDatabase => {
                let session = s.session.clone();
                self.prompt = Some(Prompt {
                    title: format!("Rename database {db}"),
                    label: "New name".into(),
                    value: db.clone(),
                    extra_label: None,
                    extra: String::new(),
                    make: Box::new(move |to, _| {
                        let (d, to2, session) = (db.clone(), to.to_string(), session.clone());
                        // Planning needs the server: done synchronously on the runtime.
                        let plan = runtime::handle().block_on(async move {
                            let mut c = session.conn().await.map_err(|e| e.to_string())?;
                            let m = c.as_mysql().map_err(|e| e.to_string())?;
                            admin::rename_database_plan(m, &d, &to2).await.map_err(|e| e.to_string())
                        })?;
                        Ok(Action::Confirm {
                            title: "Rename database".into(),
                            message: format!("This will run:\n\n{}", plan.join(";\n")),
                            confirm_label: "Rename".into(),
                            danger: true,
                            then: Box::new(run(sid, None, plan, "Database renamed".into())),
                        })
                    }),
                    error: None,
                });
            }
            ObjCmd::TruncateDatabase => {
                let Some(Ok(o)) = self.tree.objects.get(&db) else {
                    self.need_objects(ctx, s, &db);
                    self.expanded.insert(Node::Database(db));
                    return;
                };
                // FK checks are per session, and all statements share one.
                let mut st = vec!["SET FOREIGN_KEY_CHECKS = 0".to_string()];
                for (kind, _) in FOLDERS.iter().rev() {
                    st.extend(names(o, *kind).iter().map(|n| admin::drop_object_sql(*kind, &db, n)));
                }
                let count = st.len() - 1;
                st.push("SET FOREIGN_KEY_CHECKS = 1".into());
                actions.push(Action::Confirm {
                    title: "Empty database".into(),
                    message: format!("Drop all {count} objects in “{db}”, including every table and its data? The empty database is kept.\n\nThis cannot be undone. Consider taking a backup first."),
                    confirm_label: "Drop all objects".into(),
                    danger: true,
                    then: Box::new(run(sid, Some(db.clone()), st, format!("Emptied {db}"))),
                });
            }
            ObjCmd::DropDatabase => {
                let sql = match dialect {
                    Dialect::MySql => admin::drop_database_sql(&db),
                    Dialect::Postgres => format!("DROP SCHEMA {} CASCADE", dialect.quote_ident(&db)),
                    _ => format!("DROP DATABASE {}", dialect.quote_ident(&db)),
                };
                actions.push(Action::Confirm {
                    title: "Drop database".into(),
                    message: format!("Permanently delete database “{db}” and ALL of its tables and data?\n\nThis cannot be undone. Consider taking a backup first."),
                    confirm_label: "Drop database".into(),
                    danger: true,
                    then: Box::new(run(sid, None, vec![sql], format!("Dropped {db}"))),
                });
            }
            ObjCmd::Create(ObjectKind::Table) => actions.push(tab(Box::new(tabs::designer::DesignerTab::open(s.clone(), db, None)))),
            ObjCmd::Create(k) => {
                let sql = admin::create_template(k, &db);
                actions.push(Action::OpenQuery { server: sid, database: Some(db), sql });
            }
            ObjCmd::Alter => match target {
                Some((d, ObjectKind::Table, t)) => actions.push(tab(Box::new(tabs::designer::DesignerTab::open(s.clone(), d, Some(t))))),
                Some((d, k, n)) => self.open_definition(ctx, s, &d, &n, k),
                None => {}
            },
            ObjCmd::ManageIndexes => {
                if let Some((d, _, t)) = target {
                    actions.push(tab(Box::new(tabs::designer::DesignerTab::open(s.clone(), d, Some(t)).on_indexes())));
                }
            }
            ObjCmd::ForeignKeys => {
                if let Some((d, _, t)) = target {
                    actions.push(tab(Box::new(tabs::designer::DesignerTab::open(s.clone(), d, Some(t)).on_foreign_keys())));
                }
            }
            ObjCmd::Rename => {
                if let Some((d, _, t)) = target {
                    self.prompt_rename(sid, dialect, d, t);
                }
            }
            ObjCmd::Duplicate => {
                if let Some((d, _, t)) = target {
                    self.prompt = Some(Prompt {
                        title: format!("Duplicate {t}"),
                        label: "New table name".into(),
                        value: format!("{t}_copy"),
                        extra_label: Some("Copy data? (yes/no)".into()),
                        extra: "yes".into(),
                        make: Box::new(move |to, data| {
                            let st = admin::duplicate_table_sql(&d, &t, to, data.eq_ignore_ascii_case("yes")).map_err(|e| e.to_string())?;
                            Ok(run(sid, Some(d.clone()), st, "Table duplicated".into()))
                        }),
                        error: None,
                    });
                }
            }
            ObjCmd::Truncate => {
                if let Some((d, _, t)) = target {
                    let sql = match dialect {
                        Dialect::MySql => admin::truncate_table_sql(&d, &t),
                        Dialect::Sqlite => format!("DELETE FROM {}", dialect.qualified(&d, &t)),
                        _ => format!("TRUNCATE TABLE {}", dialect.qualified(&d, &t)),
                    };
                    actions.push(Action::Confirm {
                        title: "Empty table".into(),
                        message: format!("Delete ALL rows of “{d}.{t}”?\n\nThis cannot be undone."),
                        confirm_label: "Empty table".into(),
                        danger: true,
                        then: Box::new(run(sid, Some(d), vec![sql], format!("{t} emptied"))),
                    });
                }
            }
            ObjCmd::Drop => {
                if let Some((d, k, n)) = target {
                    let word = k.keyword().to_lowercase();
                    let sql = match dialect {
                        Dialect::MySql => admin::drop_object_sql(k, &d, &n),
                        _ => format!("DROP {} IF EXISTS {}", k.keyword(), dialect.qualified(&d, &n)),
                    };
                    actions.push(Action::Confirm {
                        title: format!("Drop {word}"),
                        message: format!("Permanently drop {word} “{d}.{n}”?\n\nThis cannot be undone."),
                        confirm_label: "Drop".into(),
                        danger: true,
                        then: Box::new(run(sid, Some(d), vec![sql], format!("Dropped {n}"))),
                    });
                }
            }
            ObjCmd::Maintenance(m) => {
                if let Some((d, _, t)) = target {
                    let sql = format!("{};\n", m.sql(&d, &t));
                    actions.push(Action::OpenQuery { server: sid, database: Some(d), sql });
                }
            }
            ObjCmd::ShowCreate => {
                if let Some((d, k, n)) = target {
                    self.open_definition(ctx, s, &d, &n, k);
                }
            }
            ObjCmd::Backup | ObjCmd::Restore => {
                let mut b = tabs::backup::BackupTab::new(s.clone(), (!db.is_empty()).then_some(db));
                if let (ObjCmd::Backup, Some((_, ObjectKind::Table, t))) = (cmd, target) {
                    b.select_tables(vec![t]);
                }
                actions.push(tab(Box::new(b)));
            }
            ObjCmd::Import => {
                if let Some((d, _, t)) = target {
                    actions.push(tab(Box::new(tabs::import::ImportTab::new(s.clone(), d, t))));
                }
            }
            ObjCmd::DataGen => {
                if let Some((d, _, t)) = target {
                    actions.push(tab(Box::new(tabs::datagen::DataGenTab::new(s.clone(), d, t))));
                }
            }
            ObjCmd::Compare => actions.push(tab(Box::new(tabs::compare::CompareTab::new(s.clone(), (!db.is_empty()).then_some(db))))),
            ObjCmd::ErDiagram => actions.push(tab(Box::new(tabs::er::ErTab::new(s.clone(), db)))),
            ObjCmd::QueryBuilder => actions.push(tab(Box::new(tabs::builder::QueryBuilderTab::new(s.clone(), db)))),
            ObjCmd::Users => actions.push(tab(Box::new(tabs::users::UsersTab::new(s.clone())))),
            ObjCmd::Processes => actions.push(tab(Box::new(tabs::processes::ProcessTab::new(s.clone())))),
            ObjCmd::Dashboard => actions.push(tab(Box::new(tabs::dashboard::DashboardTab::new(s.clone())))),
            ObjCmd::CopyName => {
                let n = match &self.selected {
                    Node::Column(_, _, c) | Node::Index(_, _, c) => c.clone(),
                    _ => target.map(|t| t.2).unwrap_or(db),
                };
                ctx.copy_text(n);
            }
            ObjCmd::Disconnect => actions.push(Action::Disconnect(sid)),
        }
    }

    fn prompt_create_database(&mut self, s: &ServerHandle) {
        let dialect = s.session.dialect();
        let mysql = matches!(dialect, Dialect::MySql);
        let sid = s.id;
        self.prompt = Some(Prompt {
            title: "Create database".into(),
            label: "Name".into(),
            value: String::new(),
            extra_label: mysql.then(|| "Collation (optional)".to_string()),
            extra: String::new(),
            make: Box::new(move |name, coll| {
                let sql = if mysql {
                    admin::create_database_sql(name, "", coll).map_err(|e| e.to_string())?
                } else {
                    sqlvanta_core::sql::ident::validate_ident(name)?;
                    let word = if matches!(dialect, Dialect::Postgres) { "SCHEMA" } else { "DATABASE" };
                    format!("CREATE {word} {}", dialect.quote_ident(name))
                };
                Ok(run(sid, None, vec![sql], format!("Created {name}")))
            }),
            error: None,
        });
    }

    fn prompt_rename(&mut self, sid: Uuid, dialect: Dialect, d: String, t: String) {
        self.prompt = Some(Prompt {
            title: format!("Rename {t}"),
            label: "New name".into(),
            value: t.clone(),
            extra_label: None,
            extra: String::new(),
            make: Box::new(move |to, _| {
                sqlvanta_core::sql::ident::validate_ident(to)?;
                let sql = match dialect {
                    Dialect::MySql => admin::rename_table_sql(&d, &t, to).map_err(|e| e.to_string())?,
                    Dialect::SqlServer => {
                        format!(
                            "EXEC {}.sys.sp_rename {}, {}",
                            dialect.quote_ident(&d),
                            dialect.quote_literal(&t),
                            dialect.quote_literal(to)
                        )
                    }
                    _ => format!("ALTER TABLE {} RENAME TO {}", dialect.qualified(&d, &t), dialect.quote_ident(to)),
                };
                Ok(run(sid, Some(d.clone()), vec![sql], format!("Renamed to {to}")))
            }),
            error: None,
        });
    }

    /// Load an object's definition and open it in a query tab for editing.
    fn open_definition(&mut self, ctx: &egui::Context, s: &ServerHandle, db: &str, name: &str, kind: ObjectKind) {
        let session = s.session.clone();
        let (d, n) = (db.to_string(), name.to_string());
        let mysql = matches!(s.session.dialect(), Dialect::MySql);
        self.edit_tasks.push(runtime::spawn(ctx, async move {
            let mut c = session.conn().await.map_err(|e| e.to_string())?;
            let ddl = c.show_create(kind, &d, &n).await.map_err(|e| e.to_string())?;
            let sql = if mysql { admin::edit_script(kind, &d, &n, &ddl) } else { ddl };
            Ok(Pending::Query { database: d, sql })
        }));
    }

    fn prompt_ui(&mut self, ctx: &egui::Context, actions: &mut Vec<Action>) {
        let Some(p) = &mut self.prompt else { return };
        let mut close = false;
        egui::Modal::new(egui::Id::unique("explorer_prompt")).show(ctx, |ui| {
            ui.set_min_width(360.0);
            ui.heading(&p.title);
            ui.label(&p.label);
            let r = ui.text_edit_singleline(&mut p.value);
            r.request_focus();
            if let Some(l) = &p.extra_label {
                ui.label(l);
                ui.text_edit_singleline(&mut p.extra);
            }
            if let Some(e) = &p.error {
                ui.colored_label(theme::DANGER, e);
            }
            ui.horizontal(|ui| {
                let ok = ui.button("OK").clicked() || ui.input(|i| i.key_pressed(egui::Key::Enter));
                if ok {
                    match (p.make)(p.value.trim(), p.extra.trim()) {
                        Ok(a) => {
                            actions.push(a);
                            close = true;
                        }
                        Err(e) => p.error = Some(e),
                    }
                }
                if ui.button("Cancel").clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                    close = true;
                }
            });
        });
        if close {
            self.prompt = None;
        }
    }
}

fn run(server: Uuid, database: Option<String>, statements: Vec<String>, success: String) -> Action {
    Action::RunSql { server, database, statements, success, refresh: true }
}

/// Label, icon and shortcut of a command.
pub fn describe(cmd: ObjCmd) -> (String, Option<Icon>, &'static str) {
    let (l, i, k) = match cmd {
        ObjCmd::Refresh => ("Refresh object browser", Some(Icon::Refresh), "F5"),
        ObjCmd::OpenTable => ("Open table", Some(Icon::Table), "F11"),
        ObjCmd::OpenTableNewTab => ("Open table in new tab", None, "Ctrl+F11"),
        ObjCmd::Paste(Paste::Insert) => ("INSERT INTO <table>…", None, "Alt+Shift+I"),
        ObjCmd::Paste(Paste::Update) => ("UPDATE <table> SET…", None, "Alt+Shift+U"),
        ObjCmd::Paste(Paste::Delete) => ("DELETE FROM <table>…", None, "Alt+Shift+D"),
        ObjCmd::Paste(Paste::Select) => ("SELECT <columns>…", None, "Alt+Shift+S"),
        ObjCmd::CreateDatabase => ("Create database…", Some(Icon::Database), "Ctrl+D"),
        ObjCmd::AlterDatabase => ("Alter database…", None, "F6"),
        ObjCmd::RenameDatabase => ("Rename database…", None, ""),
        ObjCmd::TruncateDatabase => ("Empty database…", None, "Shift+Del"),
        ObjCmd::DropDatabase => ("Drop database…", Some(Icon::Trash), "Del"),
        ObjCmd::Create(ObjectKind::Table) => ("Create table", Some(Icon::TableAdd), "F4"),
        ObjCmd::Create(ObjectKind::View) => ("Create view…", Some(Icon::View), ""),
        ObjCmd::Create(ObjectKind::Procedure) => ("Create stored procedure…", Some(Icon::Procedure), ""),
        ObjCmd::Create(ObjectKind::Function) => ("Create function…", Some(Icon::Function), ""),
        ObjCmd::Create(ObjectKind::Trigger) => ("Create trigger…", Some(Icon::Trigger), ""),
        ObjCmd::Create(ObjectKind::Event) => ("Create event…", Some(Icon::Event), ""),
        ObjCmd::Alter => ("Alter selected object", Some(Icon::TableEdit), "F6"),
        ObjCmd::ManageIndexes => ("Manage indexes", Some(Icon::Index), "F7"),
        ObjCmd::ForeignKeys => ("Relationships / foreign keys", Some(Icon::TableKey), "F10"),
        ObjCmd::Rename => ("Rename…", None, "F2"),
        ObjCmd::Duplicate => ("Duplicate table…", Some(Icon::Copy), ""),
        ObjCmd::Truncate => ("Empty table (truncate)…", None, "Shift+Del"),
        ObjCmd::Drop => ("Drop from database…", Some(Icon::Trash), "Del"),
        ObjCmd::Maintenance(TableMaintenance::Analyze) => ("Analyze table", None, ""),
        ObjCmd::Maintenance(TableMaintenance::Check) => ("Check table", None, ""),
        ObjCmd::Maintenance(TableMaintenance::Optimize) => ("Optimize table", None, ""),
        ObjCmd::Maintenance(TableMaintenance::Repair) => ("Repair table", None, ""),
        ObjCmd::ShowCreate => ("Show CREATE statement", None, ""),
        ObjCmd::Backup => ("Backup as SQL dump…", Some(Icon::DbExport), "Ctrl+Alt+E"),
        ObjCmd::Restore => ("Restore from SQL dump…", Some(Icon::DbImport), "Ctrl+Shift+Q"),
        ObjCmd::Import => ("Import CSV / JSON data…", Some(Icon::DbImport), "Ctrl+Shift+M"),
        ObjCmd::DataGen => ("Generate test data…", None, ""),
        ObjCmd::Compare => ("Compare and synchronize…", Some(Icon::DbSync), "Ctrl+Q"),
        ObjCmd::ErDiagram => ("Schema designer (ER diagram)", Some(Icon::Diagram), "Ctrl+Alt+D"),
        ObjCmd::QueryBuilder => ("Query builder", Some(Icon::Builder), "Ctrl+K"),
        ObjCmd::Users => ("User manager", Some(Icon::User), "Ctrl+U"),
        ObjCmd::Processes => ("Process list", None, ""),
        ObjCmd::Dashboard => ("Server dashboard", Some(Icon::Chart), ""),
        ObjCmd::CopyName => ("Copy name", None, ""),
        ObjCmd::Disconnect => ("Disconnect", Some(Icon::Plug), "Ctrl+W"),
    };
    (l.to_string(), i, k)
}

/// A menu entry for `cmd`; sets `out` when chosen.
pub fn item(ui: &mut egui::Ui, ex: &Explorer, s: &ServerHandle, out: &mut Option<ObjCmd>, cmd: ObjCmd) {
    let (label, icon, key) = describe(cmd);
    let key = if cmd == ObjCmd::Refresh && theme::execute_f5() { "F9" } else { key };
    if menu_item(ui, ex.enabled(cmd, s), icon, &label, key) {
        *out = Some(cmd);
    }
}

pub fn human_bytes(b: u64) -> String {
    const U: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{b} B")
    } else {
        format!("{v:.1} {}", U[i])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn col(name: &str, key: &str) -> ColumnInfo {
        ColumnInfo { name: name.into(), key: key.into(), ..Default::default() }
    }

    #[test]
    fn paste_templates_key_on_the_primary_key() {
        let cols = [col("id", "PRI"), col("na`me", "")];
        let u = paste_sql(Paste::Update, Dialect::MySql, "d", "t", &cols);
        assert!(u.contains("WHERE `id` = 'id';"), "{u}");
        assert!(u.contains("`na``me` = 'na`me'"), "{u}");
        assert!(paste_sql(Paste::Select, Dialect::MySql, "d", "t", &cols).ends_with("LIMIT 0, 1000;\n"));
        assert!(paste_sql(Paste::Select, Dialect::SqlServer, "d", "t", &cols).starts_with("SELECT TOP 1000"));
    }

    #[test]
    fn node_scope() {
        let n = Node::Column("d".into(), "t".into(), "c".into());
        assert_eq!(n.database(), Some("d"));
        assert_eq!(n.table(), Some(("d", "t", false)));
        assert_eq!(Node::Server.database(), None);
    }
}
