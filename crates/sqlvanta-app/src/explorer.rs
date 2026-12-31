//! Object browser of one connection: server ➡ databases ➡ object folders ➡
//! objects ➡ columns and indexes. The selected node drives the menus, the
//! toolbar and the Table Data and Info tabs; every operation on an object is
//! an [`ObjCmd`], so menus, shortcuts and context menus stay in step.

use crate::i18n::tr;
use std::collections::{HashMap, HashSet};

use egui::{pos2, vec2, Key, Rect, RichText, Sense};
use regex::{Regex, RegexBuilder};
use sqlvanta_core::db::admin;
use sqlvanta_core::db::data::BrowseRequest;
use sqlvanta_core::db::ddl::{IndexKind, TableDesign};
use sqlvanta_core::db::maintenance::Maintenance;
use sqlvanta_core::db::meta::{self, ColumnInfo, DatabaseInfo, DbObjects, ForeignKeyInfo, IndexInfo, ObjectKind};
use sqlvanta_core::db::ops::{self, Diagnostic};
use sqlvanta_core::db::rename;
use sqlvanta_core::db::scripts;
use sqlvanta_core::engine::Dialect;
use uuid::Uuid;

use crate::icons::{self, menu_item, Icon};
use crate::objects::{self, Dialog, Job};
use crate::runtime::{self, Task};
use crate::tabs::{self, Action, ServerHandle};
use crate::theme;

/// What a prompt leads to: an action now, or one computed in the background.
enum Done {
    Now(Action),
    Later(SqlTask),
    Job(Job),
}

/// Builds the result of a prompt from its input.
type MakeAction = Box<dyn Fn(&str, &egui::Context) -> Result<Done, String>>;
/// A follow-up action computed in the background.
type SqlTask = Task<Result<Pending, String>>;

/// Result of a background lookup (actions themselves are not `Send`).
enum Pending {
    Query { database: String, sql: String },
    Insert(String),
    Confirm { database: String, title: String, message: String, confirm: String, statements: Vec<String>, success: String },
}

/// Columns, indexes and foreign keys of a table.
#[derive(Clone, Default)]
struct TableParts {
    columns: Vec<ColumnInfo>,
    indexes: Vec<IndexInfo>,
    keys: Vec<ForeignKeyInfo>,
}

/// The folders under a table.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Part {
    Columns,
    Indexes,
    ForeignKeys,
    Triggers,
}

/// A node of the tree; also the key of the expanded set and the selection.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum Node {
    Server,
    Database(String),
    Folder(String, ObjectKind),
    Object(String, ObjectKind, String),
    /// A folder under a table: (database, table, which).
    Parts(String, String, Part),
    Column(String, String, String),
    Index(String, String, String),
    ForeignKey(String, String, String),
    /// A trigger listed under its table.
    TableTrigger(String, String, String),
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
            | Node::ForeignKey(d, _, _)
            | Node::TableTrigger(d, _, _)
            | Node::Note(d, _) => Some(d),
        }
    }

    /// (database, table or view, is_view) when the node belongs to one.
    pub fn table(&self) -> Option<(&str, &str, bool)> {
        match self {
            Node::Object(d, ObjectKind::Table, t)
            | Node::Parts(d, t, _)
            | Node::Column(d, t, _)
            | Node::Index(d, t, _)
            | Node::ForeignKey(d, t, _)
            | Node::TableTrigger(d, t, _) => Some((d, t, false)),
            Node::Object(d, ObjectKind::View | ObjectKind::MaterializedView, t) => Some((d, t, true)),
            _ => None,
        }
    }

    /// Name of the thing the node stands for.
    /// Can it be picked together with others (Ctrl/Shift+click)?
    fn pickable(&self) -> bool {
        matches!(self, Node::Object(..) | Node::TableTrigger(..))
    }

    /// (database, kind, name) of a pickable node.
    fn object(&self) -> Option<(String, ObjectKind, String)> {
        match self {
            Node::Object(d, k, n) => Some((d.clone(), *k, n.clone())),
            Node::TableTrigger(d, _, n) => Some((d.clone(), ObjectKind::Trigger, n.clone())),
            _ => None,
        }
    }

    fn name(&self) -> Option<&str> {
        match self {
            Node::Database(n)
            | Node::Object(_, _, n)
            | Node::Column(_, _, n)
            | Node::Index(_, _, n)
            | Node::ForeignKey(_, _, n)
            | Node::TableTrigger(_, _, n) => Some(n),
            _ => None,
        }
    }
}

/// An object name being dragged from the tree into the SQL editor.
pub struct DragName(pub String);

/// What a filter narrows: the databases, or one kind of object in a database.
type Scope = (String, Option<ObjectKind>);

fn scope_of(n: &Node) -> Scope {
    let kind = match n {
        Node::Server => None,
        Node::Folder(_, k) | Node::Object(_, k, _) => Some(*k),
        _ => Some(ObjectKind::Table),
    };
    (n.database().unwrap_or_default().to_string(), kind)
}

/// A remembered filter.
#[derive(Clone, Default, PartialEq)]
struct Filter {
    text: String,
    regex: bool,
}

enum Matcher {
    All,
    Plain(String),
    Regex(Regex),
}

impl Matcher {
    fn new(f: Option<&Filter>) -> Self {
        match f {
            Some(f) if !f.text.is_empty() && f.regex => {
                RegexBuilder::new(&f.text).case_insensitive(true).build().map_or(Matcher::All, Matcher::Regex)
            }
            Some(f) if !f.text.is_empty() => Matcher::Plain(f.text.to_lowercase()),
            _ => Matcher::All,
        }
    }

    fn matches(&self, name: &str) -> bool {
        match self {
            Matcher::All => true,
            Matcher::Plain(p) => name.to_lowercase().contains(p),
            Matcher::Regex(r) => r.is_match(name),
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
    ExplainTable,
    Paste(Paste),
    CreateDatabase,
    AlterDatabase,
    RenameDatabase,
    TruncateDatabase,
    EmptyDatabase,
    DropDatabase,
    Create(ObjectKind),
    /// Add a column, index or foreign key.
    Add,
    Alter,
    ManageColumns,
    ManageIndexes,
    ForeignKeys,
    Rename,
    Duplicate,
    ReorderColumns,
    ChangeType,
    ViewProperties,
    Optimizer,
    Truncate,
    Drop,
    Diagnostics(Diagnostic),
    /// The diagnostics of the engines other than MySQL.
    Maintenance(Maintenance),
    Flush,
    ShowCreate,
    Backup,
    Restore,
    ExportData,
    ScheduledBackup,
    SchemaDoc,
    CopyDatabase,
    CopyTable,
    BackupTable,
    Import,
    DataGen,
    Compare,
    DataSync,
    VisualCompare,
    ImportExternal,
    ErDiagram,
    QueryBuilder,
    Users,
    AddUser,
    EditUser,
    Privileges,
    DataSearch,
    Processes,
    Dashboard,
    CopyName,
    ChangeColour,
    CollapseAll,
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

impl Row {
    fn new(depth: usize, node: Node, icon: Option<Icon>, label: String, expandable: bool) -> Self {
        Self { depth, node, icon, label, detail: String::new(), expandable }
    }
}

pub struct Explorer {
    pub show_system: bool,
    pub selected: Node,
    /// Objects picked with Ctrl or Shift for a bulk operation.
    marked: Vec<Node>,
    filters: HashMap<Scope, Filter>,
    expanded: HashSet<Node>,
    tree: Tree,
    prompt: Option<Prompt>,
    dialogs: Vec<Box<dyn Dialog>>,
    jobs: Vec<Job>,
    edit_tasks: Vec<SqlTask>,
    /// A command waiting for its database's object list.
    pending: Option<ObjCmd>,
    pub focus_tree: bool,
    pub focus_filter: bool,
    scroll_to_selected: bool,
    /// Preference: double-click types the name into the editor.
    pub paste_names: bool,
    /// Preference: generated statements quote names only where needed.
    pub plain_names: bool,
}

impl Default for Explorer {
    fn default() -> Self {
        Self {
            show_system: true,
            selected: Node::Server,
            marked: Vec::new(),
            filters: HashMap::new(),
            expanded: [Node::Server].into(),
            tree: Tree::default(),
            prompt: None,
            dialogs: Vec::new(),
            jobs: Vec::new(),
            edit_tasks: Vec::new(),
            pending: None,
            focus_tree: false,
            focus_filter: false,
            scroll_to_selected: false,
            paste_names: false,
            plain_names: false,
        }
    }
}

const FOLDERS: [(ObjectKind, Icon); 10] = [
    (ObjectKind::Table, Icon::Table),
    (ObjectKind::View, Icon::View),
    (ObjectKind::MaterializedView, Icon::View),
    (ObjectKind::Procedure, Icon::Procedure),
    (ObjectKind::Function, Icon::Function),
    (ObjectKind::Trigger, Icon::Trigger),
    (ObjectKind::Event, Icon::Event),
    (ObjectKind::Package, Icon::Function),
    (ObjectKind::Sequence, Icon::Key),
    (ObjectKind::Synonym, Icon::Copy),
];

fn names(o: &DbObjects, kind: ObjectKind) -> Vec<String> {
    match kind {
        ObjectKind::Table => o.tables.iter().map(|t| t.name.clone()).collect(),
        ObjectKind::View => o.views.clone(),
        ObjectKind::Procedure => o.procedures.iter().map(|r| r.name.clone()).collect(),
        ObjectKind::Function => o.functions.iter().map(|r| r.name.clone()).collect(),
        ObjectKind::Trigger => o.triggers.iter().map(|t| t.name.clone()).collect(),
        ObjectKind::Event => o.events.iter().map(|e| e.name.clone()).collect(),
        ObjectKind::MaterializedView => o.materialized_views.clone(),
        ObjectKind::Package => o.packages.clone(),
        ObjectKind::Sequence => o.sequences.clone(),
        ObjectKind::Synonym => o.synonyms.clone(),
    }
}

/// SQL template for a table's columns.
pub fn paste_sql(kind: Paste, dialect: Dialect, db: &str, table: &str, cols: &[ColumnInfo]) -> String {
    let t = dialect.qualified(db, table);
    // Generated columns cannot be written.
    let writes = matches!(kind, Paste::Insert | Paste::Update);
    let writable: Vec<ColumnInfo> = cols.iter().filter(|c| !(writes && c.is_generated())).cloned().collect();
    let cols = &writable[..];
    let q: Vec<String> = cols.iter().map(|c| dialect.quote_ident(&c.name)).collect();
    let keys: Vec<&ColumnInfo> = cols.iter().filter(|c| c.key == "PRI").collect();
    let keys = if keys.is_empty() { cols.iter().collect() } else { keys };
    // The column name stands in for the value. Quoted, as a name can hold a quote.
    let value = |c: &ColumnInfo| dialect.quote_literal(&c.name);
    let cond = keys.iter().map(|c| format!("{} = {}", dialect.quote_ident(&c.name), value(c))).collect::<Vec<_>>().join("\n  AND ");
    match kind {
        Paste::Insert => format!(
            "INSERT INTO {t}\n  ({})\nVALUES\n  ({});\n",
            q.join(",\n   "),
            cols.iter().map(value).collect::<Vec<_>>().join(",\n   ")
        ),
        Paste::Update => format!(
            "UPDATE {t}\nSET\n  {}\nWHERE {cond};\n",
            cols.iter().map(|c| format!("{} = {}", dialect.quote_ident(&c.name), value(c))).collect::<Vec<_>>().join(",\n  ")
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

    pub fn has_dialog(&self) -> bool {
        self.prompt.is_some() || !self.dialogs.is_empty()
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
        // Under a table: open the table and the folder the node sits in.
        let part = match &n {
            Node::Column(..) => Some(Part::Columns),
            Node::Index(..) => Some(Part::Indexes),
            Node::ForeignKey(..) => Some(Part::ForeignKeys),
            Node::TableTrigger(..) => Some(Part::Triggers),
            _ => None,
        };
        if let (Some(part), Some((d, t, _))) = (part, n.table()) {
            self.expanded.insert(Node::Folder(d.into(), ObjectKind::Table));
            self.expanded.insert(Node::Object(d.into(), ObjectKind::Table, t.into()));
            self.expanded.insert(Node::Parts(d.into(), t.into(), part));
        }
        self.selected = n;
        self.marked.clear();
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
                let Ok(mut c) = session.conn().await else { return TableParts::default() };
                TableParts {
                    columns: c.columns(&d, &n).await.unwrap_or_default(),
                    indexes: c.indexes(&d, &n).await.unwrap_or_default(),
                    keys: c.foreign_keys(&d, &n).await.unwrap_or_default(),
                }
            }),
        );
    }

    /// Flatten the expanded part of the tree into rows.
    fn rows(&mut self, ctx: &egui::Context, s: &ServerHandle) -> Vec<Row> {
        // A SQLite path is long: the file name is enough here.
        let p = s.session.profile();
        let name = match p.engine {
            sqlvanta_core::profile::EngineKind::Sqlite => p.host.rsplit(['/', '\\']).next().unwrap_or(&p.host).to_string(),
            _ => p.display_target(),
        };
        let mut server = Row::new(0, Node::Server, Some(Icon::Server), name, true);
        server.detail = s.session.info().version.clone();
        let mut out = vec![server];
        if !self.expanded.contains(&Node::Server) {
            return out;
        }
        let note = |depth, db: &str, text: &str| Row::new(depth, Node::Note(db.into(), text.into()), None, text.into(), false);
        let dbs: Vec<String> = match &self.tree.dbs {
            None => {
                out.push(note(1, "", tr("Loading…")));
                return out;
            }
            Some(Err(e)) => {
                out.push(note(1, "", e));
                return out;
            }
            Some(Ok(d)) => d
                .iter()
                .filter(|d| {
                    self.show_system || !(meta::is_system_schema(&d.name) || d.collation == sqlvanta_core::engine::oracle::MAINTAINED)
                })
                .map(|d| d.name.clone())
                .collect(),
        };
        let caps = s.session.capabilities();
        let current = scope_of(&self.selected);
        let by_name = Matcher::new(self.filters.get(&(String::new(), None)));
        for db in dbs.into_iter().filter(|d| by_name.matches(d)) {
            let node = Node::Database(db.clone());
            // A filter on something inside opens the way to it.
            let filtered = |k: ObjectKind| self.filters.get(&(db.clone(), Some(k))).is_some_and(|f| !f.text.is_empty());
            let forced = current.0 == db && current.1.is_some_and(filtered);
            out.push(Row::new(1, node.clone(), Some(Icon::Database), db.clone(), true));
            if !self.expanded.contains(&node) && !forced {
                continue;
            }
            self.need_objects(ctx, s, &db);
            let o = match self.tree.objects.get(&db) {
                None => {
                    out.push(note(2, &db, tr("Loading…")));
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
                    ObjectKind::MaterializedView | ObjectKind::Package | ObjectKind::Sequence | ObjectKind::Synonym => {
                        s.session.dialect() == Dialect::Oracle
                    }
                    _ => true,
                };
                if !supported {
                    continue;
                }
                let filter = self.filters.get(&(db.clone(), Some(kind))).filter(|f| !f.text.is_empty());
                let matcher = Matcher::new(filter);
                let filtering = filter.is_some();
                let all = names(&o, kind);
                let total = all.len();
                let shown: Vec<String> = all.into_iter().filter(|n| matcher.matches(n)).collect();
                let folder = Node::Folder(db.clone(), kind);
                let mut row = Row::new(2, folder.clone(), Some(icon), crate::i18n::tr_or(kind.plural()).into(), !shown.is_empty());
                row.detail = if filtering { tr!("{count} of {total}", count = shown.len(), total = total) } else { total.to_string() };
                out.push(row);
                if !self.expanded.contains(&folder) && !(forced && current.1 == Some(kind)) {
                    continue;
                }
                // PostgreSQL allows one trigger name on several tables: list
                // each with its table, so that the clicked one is known.
                if kind == ObjectKind::Trigger && s.session.dialect() == Dialect::Postgres {
                    for g in o.triggers.iter().filter(|g| matcher.matches(&g.name)) {
                        let node = Node::TableTrigger(db.clone(), g.table.clone(), g.name.clone());
                        out.push(Row::new(3, node, Some(icon), format!("{} ({})", g.name, g.table), false));
                    }
                    continue;
                }
                for n in shown {
                    let is_table = matches!(kind, ObjectKind::Table | ObjectKind::View | ObjectKind::MaterializedView);
                    let node = Node::Object(db.clone(), kind, n.clone());
                    let mut row = Row::new(3, node.clone(), Some(icon), n.clone(), is_table);
                    row.detail = o
                        .tables
                        .iter()
                        .find(|t| kind == ObjectKind::Table && t.name == n)
                        .map(|t| {
                            tr!(
                                "{engine} · ~{rows} rows · {human_bytes}",
                                engine = t.engine,
                                rows = t.rows,
                                human_bytes = human_bytes(t.data_length + t.index_length)
                            )
                        })
                        .unwrap_or_default();
                    out.push(row);
                    if is_table && self.expanded.contains(&node) {
                        self.table_rows(ctx, s, &db, &n, kind, &o, &mut out);
                    }
                }
            }
        }
        out
    }

    /// The folders under an opened table or view.
    #[allow(clippy::too_many_arguments)]
    fn table_rows(
        &mut self,
        ctx: &egui::Context,
        s: &ServerHandle,
        db: &str,
        table: &str,
        kind: ObjectKind,
        o: &DbObjects,
        out: &mut Vec<Row>,
    ) {
        self.need_parts(ctx, s, db, table);
        let Some(p) = self.tree.parts.get(&(db.to_string(), table.to_string())).cloned() else {
            out.push(Row::new(4, Node::Note(db.into(), tr("Loading…").into()), None, tr("Loading…").into(), false));
            return;
        };
        let (d, t) = (db.to_string(), table.to_string());
        let columns = p
            .columns
            .iter()
            .map(|c| {
                let label = format!("{}, {}{}", c.name, c.column_type, if c.nullable { tr(", Nullable") } else { "" });
                let icon = if c.key == "PRI" { Icon::Key } else { Icon::Column };
                let mut row = Row::new(5, Node::Column(d.clone(), t.clone(), c.name.clone()), Some(icon), label, false);
                row.detail = c.comment.clone();
                row
            })
            .collect();
        let mut folders = vec![(Part::Columns, tr("Columns"), columns)];
        if kind == ObjectKind::Table {
            let indexes = p
                .indexes
                .iter()
                .map(|i| {
                    let cols: Vec<&str> = i.columns.iter().map(|c| c.name.as_str()).collect();
                    let unique = if i.unique && !i.is_primary() { tr(", Unique") } else { "" };
                    let label = format!("{} ({}){unique}", i.name, cols.join(", "));
                    let icon = if i.is_primary() { Icon::Key } else { Icon::Index };
                    let mut row = Row::new(5, Node::Index(d.clone(), t.clone(), i.name.clone()), Some(icon), label, false);
                    row.detail = i.index_type.clone();
                    row
                })
                .collect();
            folders.push((Part::Indexes, tr("Indexes"), indexes));
            let keys = p
                .keys
                .iter()
                .map(|f| {
                    let label = format!("{} ({}) ➡ {}({})", f.name, f.columns.join(", "), f.ref_table, f.ref_columns.join(", "));
                    let mut row = Row::new(5, Node::ForeignKey(d.clone(), t.clone(), f.name.clone()), Some(Icon::TableKey), label, false);
                    row.detail = format!("ON DELETE {} · ON UPDATE {}", f.on_delete, f.on_update);
                    row
                })
                .collect();
            folders.push((Part::ForeignKeys, tr("Foreign Keys"), keys));
        }
        if s.session.capabilities().triggers {
            let triggers = o
                .triggers
                .iter()
                .filter(|g| g.table == table)
                .map(|g| {
                    let label = format!("{} ({} {})", g.name, g.timing, g.event);
                    Row::new(5, Node::TableTrigger(d.clone(), t.clone(), g.name.clone()), Some(Icon::Trigger), label, false)
                })
                .collect();
            folders.push((Part::Triggers, tr("Triggers"), triggers));
        }
        for (part, label, rows) in folders {
            let rows: Vec<Row> = rows;
            let node = Node::Parts(d.clone(), t.clone(), part);
            let mut folder = Row::new(4, node.clone(), Some(Icon::Folder), label.into(), !rows.is_empty());
            folder.detail = rows.len().to_string();
            out.push(folder);
            if self.expanded.contains(&node) {
                out.extend(rows);
            }
        }
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, s: &ServerHandle, actions: &mut Vec<Action>) {
        let ctx = ui.ctx().clone();
        self.poll(&ctx, s);
        self.filter_box(ui);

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
        crate::widgets::scroll_straight(ui);
        area.show_rows(ui, row_h, rows.len(), |ui, range| {
            for r in &rows[range] {
                self.row_ui(ui, tree_id, r, row_h, dark, current_db.as_deref(), s, &rows, actions);
            }
        });
    }

    /// Open dialogs and finished background jobs. Drawn even when the tree is hidden.
    pub fn dialogs_ui(&mut self, ctx: &egui::Context, s: &ServerHandle, actions: &mut Vec<Action>, toasts: &mut crate::toast::Toasts) {
        // Loads and lookups finish even while the tree is hidden.
        self.poll(ctx, s);
        let mut i = 0;
        while i < self.edit_tasks.len() {
            if let Some(r) = self.edit_tasks[i].take() {
                match r {
                    Ok(Pending::Query { database, sql }) => actions.push(Action::OpenQuery { server: s.id, database: Some(database), sql }),
                    Ok(Pending::Insert(sql)) => actions.push(Action::InsertSql { server: s.id, sql }),
                    Ok(Pending::Confirm { database, title, message, confirm, statements, success }) => actions.push(Action::Confirm {
                        title,
                        message,
                        confirm_label: confirm,
                        danger: true,
                        then: Box::new(run(s.id, Some(database), statements, success)),
                    }),
                    Err(e) => toasts.error(e),
                }
                self.edit_tasks.remove(i);
            } else {
                i += 1;
            }
        }
        // Run the command that waited for an object list.
        if let Some(db) = self.selected.database().filter(|_| self.pending.is_some()) {
            match self.tree.objects.get(db) {
                Some(Ok(_)) => {
                    let cmd = self.pending.take().expect("checked");
                    self.exec(cmd, ctx, s, actions);
                }
                Some(Err(e)) => {
                    toasts.error(e.clone());
                    self.pending = None;
                }
                None => {}
            }
        }
        self.prompt_ui(ctx, actions);
        let mut i = 0;
        while i < self.jobs.len() {
            if let Some(r) = self.jobs[i].task.take() {
                let job = self.jobs.remove(i);
                match r {
                    Ok(m) => toasts.success(m),
                    Err(e) => toasts.error(e),
                }
                if job.reload.is_some() {
                    actions.push(Action::Refresh { server: s.id, database: job.reload });
                }
            } else {
                i += 1;
            }
        }
        let jobs = &mut self.jobs;
        self.dialogs.retain_mut(|d| d.ui(ctx, &mut objects::Out { actions, jobs }));
    }

    /// The filter of whatever is selected: databases, tables, views…
    fn filter_box(&mut self, ui: &mut egui::Ui) {
        let scope = scope_of(&self.selected);
        let what = match &scope {
            (_, None) => tr("Filter databases").to_string(),
            (db, Some(k)) => tr!("Filter {plural} in {db}", plural = crate::i18n::lower(crate::i18n::tr_or(k.plural())), db = db),
        };
        ui.add(egui::Label::new(RichText::new(what).small()).truncate());
        let mut f = self.filters.get(&scope).cloned().unwrap_or_default();
        let before = f.clone();
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.toggle_value(&mut f.regex, ".*").on_hover_text(tr("Regular expression"));
                let r = ui.add(
                    egui::TextEdit::singleline(&mut f.text)
                        .hint_text(crate::icons::keys(tr("Filter (Ctrl+Shift+B)")))
                        .desired_width(f32::INFINITY),
                );
                if std::mem::take(&mut self.focus_filter) {
                    r.request_focus();
                }
            });
        });
        if f.regex && RegexBuilder::new(&f.text).build().is_err() {
            ui.add(egui::Label::new(RichText::new(tr("Not a regular expression yet")).small().color(theme::danger())).truncate());
        }
        if f != before {
            self.filters.insert(scope, f);
        }
        ui.add_space(2.0);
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
        let (rename, empty, drop, collapse, create) = ui.input_mut(|i| {
            // Shift+Del before Del, which would match it too.
            (
                i.consume_key(egui::Modifiers::NONE, Key::F2),
                i.consume_key(egui::Modifiers::SHIFT, Key::Delete),
                i.consume_key(egui::Modifiers::NONE, Key::Delete),
                i.consume_key(egui::Modifiers::SHIFT, Key::Minus),
                i.consume_key(egui::Modifiers::NONE, Key::Insert),
            )
        });
        let is_db = matches!(self.selected, Node::Database(_));
        // Shift+Del empties only what is itself selected, never a column's table.
        let empty = empty && matches!(self.selected, Node::Database(_) | Node::Object(..));
        for (on, db, other) in [
            (rename, ObjCmd::RenameDatabase, ObjCmd::Rename),
            (drop, ObjCmd::DropDatabase, ObjCmd::Drop),
            (empty, ObjCmd::TruncateDatabase, ObjCmd::Truncate),
            (create, ObjCmd::Create(ObjectKind::Table), ObjCmd::Create(ObjectKind::Table)),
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
        rows: &[Row],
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
        let (rect, resp) = ui.allocate_exact_size(vec2(want.max(ui.available_width()), row_h), Sense::click_and_drag());
        let selected = self.selected == r.node || self.marked.contains(&r.node);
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
        let cut = pos.x + galley.size().x > ui.clip_rect().right();
        ui.painter().galley(pos, galley, color);
        resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::TreeItem, true, selected, &r.label));

        // Drag a table onto the designer, the builder or the SQL editor; other
        // names into the SQL editor.
        if let Some(name) = r.node.name() {
            if resp.drag_started() {
                match &r.node {
                    Node::Object(d, k @ (ObjectKind::Table | ObjectKind::View | ObjectKind::MaterializedView), t) => {
                        let (database, table) = (d.clone(), t.clone());
                        resp.dnd_set_drag_payload(tabs::DraggedTable { server: s.id, database, table, is_view: *k != ObjectKind::Table });
                    }
                    _ => resp.dnd_set_drag_payload(DragName(s.session.dialect().quote_ident(name))),
                }
            }
            if resp.dragged() {
                if let Some(p) = ui.ctx().pointer_interact_pos() {
                    let layer = egui::LayerId::new(egui::Order::Tooltip, egui::Id::unique("drag-name"));
                    let font = egui::TextStyle::Body.resolve(ui.style());
                    let painter = ui.ctx().layer_painter(layer);
                    painter.text(p + vec2(12.0, 12.0), egui::Align2::LEFT_TOP, name, font, ui.visuals().strong_text_color());
                }
            }
        }
        let on_toggle = resp.interact_pointer_pos().is_some_and(|p| toggle.expand(4.0).contains(p));
        if resp.clicked() || resp.secondary_clicked() {
            ui.memory_mut(|m| m.request_focus(tree_id));
            if !matches!(r.node, Node::Note(..)) {
                let m = ui.input(|i| i.modifiers);
                // A right-click inside the picked objects keeps them.
                let keep = resp.secondary_clicked() && self.marked.contains(&r.node);
                if resp.clicked() && m.command && r.node.pickable() {
                    self.mark(r.node.clone());
                } else if resp.clicked() && m.shift && r.node.pickable() {
                    self.mark_to(&r.node, rows);
                } else {
                    if !keep {
                        self.marked.clear();
                    }
                    self.selected = r.node.clone();
                }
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
                Node::Object(_, ObjectKind::Table | ObjectKind::View | ObjectKind::MaterializedView, _) => {
                    self.exec(ObjCmd::OpenTable, ui.ctx(), s, actions)
                }
                Node::Object(..) => self.exec(ObjCmd::Alter, ui.ctx(), s, actions),
                Node::Column(..) | Node::Index(..) | Node::ForeignKey(..) | Node::TableTrigger(..) => {
                    self.exec(ObjCmd::Alter, ui.ctx(), s, actions)
                }
                _ => {}
            }
        }
        // The name too when the panel is too narrow for it.
        let detail = if matches!(r.node, Node::Folder(..)) { "" } else { r.detail.as_str() };
        let tip = match (cut, detail) {
            (true, "") => r.label.clone(),
            (true, d) => format!("{}\n{d}", r.label),
            (false, d) => d.to_string(),
        };
        let resp = if tip.is_empty() { resp } else { resp.on_hover_text(tip) };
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

    /// Ctrl+click: add an object to the picked ones, or take it out.
    fn mark(&mut self, node: Node) {
        if self.marked.is_empty() && self.selected.pickable() {
            self.marked.push(self.selected.clone());
        }
        match self.marked.iter().position(|n| *n == node) {
            Some(i) => {
                self.marked.remove(i);
                if let Some(last) = self.marked.last() {
                    self.selected = last.clone();
                }
            }
            None => {
                self.marked.push(node.clone());
                self.selected = node;
            }
        }
    }

    /// Shift+click: pick the objects from the selected one to `node`.
    fn mark_to(&mut self, node: &Node, rows: &[Row]) {
        let at = |n: &Node| rows.iter().position(|r| r.node == *n);
        let (Some(a), Some(b)) = (at(&self.selected), at(node)) else { return };
        self.marked = rows[a.min(b)..=a.max(b)].iter().filter(|r| r.node.pickable()).map(|r| r.node.clone()).collect();
    }

    /// The objects a bulk command works on: the picked ones, else the selection.
    fn targets(&self) -> Vec<(String, ObjectKind, String)> {
        if self.marked.len() > 1 {
            self.marked.iter().filter_map(Node::object).collect()
        } else {
            self.target().into_iter().collect()
        }
    }

    /// Tables among the targets that are in the selected database.
    fn target_tables(&self) -> Vec<String> {
        let db = self.selected.database().unwrap_or_default();
        self.targets().into_iter().filter(|t| t.0 == db && t.1 == ObjectKind::Table).map(|t| t.2).collect()
    }

    /// Context menu of the selected node, in the order SQLyog users know.
    fn node_menu(&self, ui: &mut egui::Ui, s: &ServerHandle) -> Option<ObjCmd> {
        use ObjCmd as C;
        let mut cmd = None;
        macro_rules! items {
            ($ui:expr, $($c:expr),+) => { $( item($ui, self, s, &mut cmd, $c); )+ };
        }
        macro_rules! named {
            ($c:expr, $label:expr) => {
                item_as(ui, self, s, &mut cmd, $c, $label)
            };
        }
        if self.marked.len() > 1 {
            ui.label(RichText::new(tr!("{count} objects picked", count = self.marked.len())).color(theme::muted(ui)));
            named!(C::Drop, tr("Drop selected objects…"));
            named!(C::Truncate, tr("Truncate selected tables…"));
            ui.separator();
            items!(ui, C::CopyTable, C::BackupTable, C::ExportData, C::Diagnostics(Diagnostic::Analyze), C::ChangeType, C::SchemaDoc);
            ui.separator();
            named!(C::CopyName, tr("Copy names"));
            return cmd;
        }
        match &self.selected {
            Node::Server => {
                items!(ui, C::CreateDatabase, C::Restore);
                ui.separator();
                items!(ui, C::Users, C::DataSearch, C::Processes, C::Dashboard, C::Flush);
                ui.separator();
                items!(ui, C::Backup, C::ScheduledBackup, C::Compare, C::DataSync);
                ui.separator();
                items!(ui, C::Refresh, C::CollapseAll, C::ChangeColour, C::Disconnect);
            }
            Node::Database(_) => {
                items!(ui, C::CreateDatabase, C::AlterDatabase);
                ui.menu_button(crate::icons::indented(tr("Create")), |ui| {
                    for k in [ObjectKind::Table, ObjectKind::View, ObjectKind::Procedure, ObjectKind::Function] {
                        item(ui, self, s, &mut cmd, C::Create(k));
                    }
                    items!(ui, C::Create(ObjectKind::Trigger), C::Create(ObjectKind::Event));
                });
                ui.menu_button(crate::icons::indented(tr("More database operations")), |ui| {
                    items!(ui, C::DropDatabase, C::TruncateDatabase, C::EmptyDatabase, C::RenameDatabase, C::CopyName);
                });
                ui.separator();
                items!(ui, C::CopyDatabase);
                ui.menu_button(crate::icons::indented(tr("Backup / Export")), |ui| {
                    items!(ui, C::Backup, C::ExportData, C::ScheduledBackup);
                });
                ui.menu_button(crate::icons::indented(tr("Import")), |ui| {
                    items!(ui, C::Import, C::ImportExternal, C::Restore);
                });
                items!(ui, C::DataSync, C::VisualCompare);
                ui.separator();
                items!(ui, C::Diagnostics(Diagnostic::Analyze), C::Compare, C::DataSearch, C::QueryBuilder, C::ErDiagram);
                ui.separator();
                items!(ui, C::SchemaDoc, C::Refresh, C::CollapseAll, C::ChangeColour);
            }
            Node::Folder(_, ObjectKind::Table) => {
                items!(ui, C::Create(ObjectKind::Table), C::Diagnostics(Diagnostic::Analyze));
                ui.separator();
                items!(ui, C::Backup, C::ExportData, C::SchemaDoc, C::Refresh);
            }
            Node::Folder(_, ObjectKind::MaterializedView | ObjectKind::Package | ObjectKind::Sequence | ObjectKind::Synonym) => {
                items!(ui, C::Refresh);
            }
            Node::Folder(_, k) => {
                items!(ui, C::Create(*k), C::Refresh);
            }
            Node::Object(_, ObjectKind::Table, _) => {
                ui.menu_button(crate::icons::indented(tr("Paste SQL statement")), |ui| {
                    for p in [Paste::Insert, Paste::Update, Paste::Delete, Paste::Select] {
                        item(ui, self, s, &mut cmd, C::Paste(p));
                    }
                });
                ui.separator();
                items!(ui, C::OpenTable, C::OpenTableNewTab, C::Create(ObjectKind::Table), C::Alter);
                items!(ui, C::ManageIndexes, C::ForeignKeys, C::ExplainTable);
                ui.menu_button(crate::icons::indented(tr("More table operations")), |ui| {
                    items!(ui, C::Rename, C::Truncate, C::Drop, C::ReorderColumns, C::Duplicate);
                    items!(ui, C::ViewProperties, C::ChangeType, C::Optimizer, C::DataGen, C::ShowCreate, C::CopyName);
                });
                ui.menu_button(crate::icons::indented(tr("Table diagnostics")), |ui| {
                    for c in crate::maintenance::commands(Some(s)) {
                        item(ui, self, s, &mut cmd, c);
                    }
                });
                ui.separator();
                items!(ui, C::CopyTable);
                ui.menu_button(crate::icons::indented(tr("Backup / Export")), |ui| {
                    items!(ui, C::BackupTable, C::ExportData, C::ScheduledBackup, C::SchemaDoc);
                });
                ui.menu_button(crate::icons::indented(tr("Import")), |ui| {
                    items!(ui, C::Import, C::ImportExternal, C::Restore);
                });
                items!(ui, C::VisualCompare, C::DataSearch);
                ui.separator();
                items!(ui, C::Create(ObjectKind::Trigger), C::Refresh);
            }
            Node::Object(_, ObjectKind::View, _) => {
                named!(C::OpenTable, tr("View data"));
                named!(C::OpenTableNewTab, tr("View data in new tab"));
                items!(ui, C::Paste(Paste::Select), C::ExplainTable);
                ui.separator();
                items!(ui, C::Create(ObjectKind::View));
                named!(C::Alter, tr("Alter view"));
                named!(C::Drop, tr("Drop view…"));
                named!(C::Rename, tr("Rename view…"));
                ui.separator();
                items!(ui, C::ExportData, C::ShowCreate, C::CopyName, C::Refresh);
            }
            Node::Object(_, ObjectKind::MaterializedView, _) => {
                named!(C::OpenTable, tr("View data"));
                named!(C::OpenTableNewTab, tr("View data in new tab"));
                items!(ui, C::Paste(Paste::Select), C::ExplainTable);
                ui.separator();
                named!(C::Drop, tr("Drop materialized view…"));
                items!(ui, C::ExportData, C::ShowCreate, C::CopyName, C::Refresh);
            }
            Node::Object(_, k @ (ObjectKind::Package | ObjectKind::Sequence | ObjectKind::Synonym), _) => {
                let word = k.keyword().to_lowercase();
                let word = crate::i18n::tr_or(&word).to_string();
                named!(C::Alter, tr("Open definition"));
                named!(C::Drop, &tr!("Drop {word}…", word = word));
                ui.separator();
                items!(ui, C::ShowCreate, C::CopyName, C::Refresh);
            }
            Node::Object(_, k, _) => {
                let word = k.keyword().to_lowercase();
                let word = crate::i18n::tr_or(&word).to_string();
                items!(ui, C::Create(*k));
                named!(C::Alter, &tr!("Alter {word}", word = word));
                if matches!(k, ObjectKind::Trigger | ObjectKind::Event) {
                    named!(C::Rename, &tr!("Rename {word}…", word = word));
                }
                named!(C::Drop, &tr!("Drop {word}…", word = word));
                ui.separator();
                items!(ui, C::ShowCreate, C::CopyName, C::Refresh);
            }
            Node::TableTrigger(..) => {
                items!(ui, C::Create(ObjectKind::Trigger));
                named!(C::Alter, tr("Alter trigger"));
                named!(C::Rename, tr("Rename trigger…"));
                named!(C::Drop, tr("Drop trigger…"));
                ui.separator();
                items!(ui, C::ShowCreate, C::CopyName, C::Refresh);
            }
            Node::Parts(_, _, Part::Triggers) => {
                items!(ui, C::Create(ObjectKind::Trigger), C::Refresh);
            }
            Node::Parts(_, _, part) => {
                let (add, manage, m) = match part {
                    Part::Columns => (tr("Add column…"), tr("Manage columns"), C::ManageColumns),
                    Part::Indexes => (tr("Add index…"), tr("Manage indexes"), C::ManageIndexes),
                    _ => (tr("Add foreign key…"), tr("Manage foreign keys"), C::ForeignKeys),
                };
                named!(C::Add, add);
                named!(m, manage);
                items!(ui, C::Refresh);
            }
            Node::Column(..) => {
                named!(C::Add, tr("Add column…"));
                named!(C::Alter, tr("Alter column…"));
                named!(C::ManageColumns, tr("Manage columns"));
                named!(C::Drop, tr("Drop column…"));
                ui.separator();
                items!(ui, C::ReorderColumns, C::CopyName, C::Refresh);
            }
            Node::Index(..) => {
                named!(C::Add, tr("Add index…"));
                named!(C::Alter, tr("Alter index…"));
                items!(ui, C::ManageIndexes);
                named!(C::Drop, tr("Drop index…"));
                ui.separator();
                items!(ui, C::CopyName, C::Refresh);
            }
            Node::ForeignKey(..) => {
                named!(C::Add, tr("Add foreign key…"));
                named!(C::Alter, tr("Alter foreign key…"));
                named!(C::ForeignKeys, tr("Manage foreign keys"));
                named!(C::Drop, tr("Drop foreign key…"));
                ui.separator();
                items!(ui, C::CopyName, C::Refresh);
            }
            Node::Note(..) => {
                items!(ui, C::Refresh);
            }
        }
        cmd
    }

    /// Can `cmd` run on the current selection of this engine?
    pub fn enabled(&self, cmd: ObjCmd, s: &ServerHandle) -> bool {
        let caps = s.session.capabilities();
        let mysql = matches!(s.session.dialect(), Dialect::MySql);
        // Every SQL engine: the tab says why when it cannot copy one.
        let sql = !matches!(s.session.kind(), sqlvanta_core::profile::EngineKind::MongoDb | sqlvanta_core::profile::EngineKind::Redis);
        let ro = s.session.profile().read_only;
        let db = self.selected.database().is_some_and(|d| !d.is_empty());
        let table = self.selected.table().is_some_and(|t| !t.2);
        let object = matches!(self.selected, Node::Object(..));
        // Rename, truncate and empty: MySQL, PostgreSQL schemas and SQL Server.
        let dialect = s.session.dialect();
        let manageable = matches!(dialect, Dialect::MySql | Dialect::Postgres | Dialect::SqlServer)
            && !scripts::is_system_database(dialect, self.selected.database().unwrap_or_default());
        let part = matches!(self.selected, Node::Column(..) | Node::Index(..) | Node::ForeignKey(..));
        let trigger = matches!(self.selected, Node::TableTrigger(..));
        let tables = !self.target_tables().is_empty();
        match cmd {
            ObjCmd::Refresh | ObjCmd::Disconnect | ObjCmd::Dashboard | ObjCmd::DataSearch => true,
            ObjCmd::CollapseAll | ObjCmd::ChangeColour | ObjCmd::ScheduledBackup => true,
            ObjCmd::OpenTable | ObjCmd::OpenTableNewTab | ObjCmd::ViewProperties => self.selected.table().is_some(),
            ObjCmd::Paste(Paste::Select) => self.selected.table().is_some(),
            ObjCmd::Paste(_) => table,
            ObjCmd::CreateDatabase => caps.create_database && !ro,
            ObjCmd::DropDatabase => caps.create_database && db && !ro,
            ObjCmd::AlterDatabase => mysql && db && !ro,
            ObjCmd::RenameDatabase | ObjCmd::TruncateDatabase | ObjCmd::EmptyDatabase => manageable && db && !ro,
            ObjCmd::Create(kind) => {
                let has = match kind {
                    ObjectKind::Table => caps.table_designer,
                    ObjectKind::View => true,
                    ObjectKind::Procedure => caps.procedures,
                    ObjectKind::Function => caps.functions,
                    ObjectKind::Trigger => caps.triggers,
                    ObjectKind::Event => caps.events,
                    _ => false,
                };
                has && db && !ro
            }
            ObjCmd::Add => !ro && caps.table_designer && table && (part || matches!(self.selected, Node::Parts(..))),
            ObjCmd::Alter => (table && caps.table_designer || object || trigger) && !ro,
            ObjCmd::ManageColumns | ObjCmd::ManageIndexes | ObjCmd::ForeignKeys => table && caps.table_designer && !ro,
            ObjCmd::Rename => match &self.selected {
                Node::Object(_, ObjectKind::Table, _) => !ro,
                Node::Object(_, ObjectKind::View | ObjectKind::Trigger, _) | Node::TableTrigger(..) => !ro,
                Node::Object(_, ObjectKind::Event, _) => mysql && !ro,
                _ => false,
            },
            ObjCmd::Duplicate => table && !ro,
            ObjCmd::ReorderColumns | ObjCmd::Optimizer => mysql && table && !ro,
            ObjCmd::ChangeType => mysql && tables && !ro,
            ObjCmd::Diagnostics(_) if mysql => db && !ro,
            ObjCmd::Diagnostics(_) => {
                db && Maintenance::for_dialect(s.session.dialect()).iter().any(|o| crate::maintenance::allowed(*o, s))
            }
            ObjCmd::Maintenance(op) => db && crate::maintenance::allowed(op, s),
            ObjCmd::Flush => mysql && !ro,
            ObjCmd::Truncate => tables && !ro,
            ObjCmd::DataGen => table && !ro,
            ObjCmd::Import | ObjCmd::ImportExternal => db && !ro,
            ObjCmd::DataSync | ObjCmd::VisualCompare => true,
            ObjCmd::Drop => (object || trigger || part && table) && !ro,
            ObjCmd::ShowCreate => object || table,
            ObjCmd::Backup | ObjCmd::Restore => caps.backup,
            ObjCmd::ExportData | ObjCmd::SchemaDoc => db,
            ObjCmd::CopyDatabase => sql && db,
            ObjCmd::CopyTable => sql && self.selected.table().is_some(),
            ObjCmd::BackupTable => caps.backup && self.selected.table().is_some(),
            ObjCmd::Compare => caps.schema_compare,
            ObjCmd::ErDiagram | ObjCmd::QueryBuilder => db,
            ObjCmd::Users | ObjCmd::AddUser | ObjCmd::EditUser | ObjCmd::Privileges => caps.users,
            ObjCmd::Processes => caps.processlist,
            ObjCmd::CopyName => self.selected.name().is_some(),
            ObjCmd::ExplainTable => sql && self.selected.table().is_some(),
        }
    }

    /// The object `cmd` applies to: (database, kind, name).
    fn target(&self) -> Option<(String, ObjectKind, String)> {
        match &self.selected {
            Node::Object(d, k, n) => Some((d.clone(), *k, n.clone())),
            Node::TableTrigger(d, _, n) => Some((d.clone(), ObjectKind::Trigger, n.clone())),
            n => n.table().map(|(d, t, _)| (d.to_string(), ObjectKind::Table, t.to_string())),
        }
    }

    /// The object list of the selected database. When it is not loaded yet,
    /// `cmd` runs again as soon as it is.
    fn objects_for(&mut self, cmd: ObjCmd, ctx: &egui::Context, s: &ServerHandle) -> Option<DbObjects> {
        let db = self.selected.database()?.to_string();
        match self.tree.objects.get(&db) {
            Some(Ok(o)) => Some(o.clone()),
            _ => {
                self.tree.objects.remove(&db);
                self.need_objects(ctx, s, &db);
                self.pending = Some(cmd);
                None
            }
        }
    }

    fn designer(s: &ServerHandle, db: String, table: String) -> tabs::designer::DesignerTab {
        tabs::designer::DesignerTab::open(s.clone(), db, Some(table))
    }

    /// Drop a column, index or foreign key, after saying what else changes.
    fn drop_part(&mut self, ctx: &egui::Context, s: &ServerHandle) {
        let (node, session) = (self.selected.clone(), s.session.clone());
        let Some((db, table, _)) = node.table().map(|(d, t, v)| (d.to_string(), t.to_string(), v)) else { return };
        self.edit_tasks.push(runtime::spawn(ctx, async move {
            let mut c = session.conn().await.map_err(|e| e.to_string())?;
            let old = c.table_design(&db, &table).await.map_err(|e| e.to_string())?;
            let (new, word, name, warning) = without_part(&old, &node)?;
            let statements = c.design_sql(&db, Some(&old), &new).map_err(|e| e.to_string())?;
            let message = tr!(
                "Drop {word} “{name}” of “{db}.{table}”?{warning}\n\nThis runs:\n{statements}",
                word = word,
                name = name,
                db = db,
                table = table,
                warning = warning,
                statements = statements.join(";\n")
            );
            Ok(Pending::Confirm {
                database: db,
                title: tr!("Drop {word}", word = word),
                message,
                confirm: tr("Drop").into(),
                statements,
                success: tr!("Dropped {name}", name = name),
            })
        }));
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
            ObjCmd::ViewProperties => actions.push(Action::ShowInfo { server: sid }),
            ObjCmd::ExplainTable => {
                if let Some((d, t, _)) = self.selected.table() {
                    actions.push(Action::ExplainTable { server: sid, database: d.to_string(), table: t.to_string() });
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
            ObjCmd::CreateDatabase => self.dialogs.push(Box::new(objects::DatabaseDialog::new(ctx, s.clone(), None))),
            ObjCmd::AlterDatabase => {
                let current = match &self.tree.dbs {
                    Some(Ok(v)) => v.iter().find(|x| x.name == db).map(|x| (db.clone(), x.charset.clone(), x.collation.clone())),
                    _ => None,
                };
                if current.is_some() {
                    self.dialogs.push(Box::new(objects::DatabaseDialog::new(ctx, s.clone(), current)));
                }
            }
            ObjCmd::RenameDatabase if dialect == Dialect::MySql => self.prompt_rename_database(s, db),
            ObjCmd::RenameDatabase => self.prompt_rename_other_database(sid, dialect, db),
            ObjCmd::TruncateDatabase => {
                let Some(o) = self.objects_for(cmd, ctx, s) else { return };
                let tables = names(&o, ObjectKind::Table);
                actions.push(Action::Confirm {
                    title: tr("Truncate database").into(),
                    message: tr!(
                        "Delete ALL rows of all {count} tables in “{db}”?\n\nThis cannot be undone.",
                        count = tables.len(),
                        db = db
                    ),
                    confirm_label: tr("Truncate all tables").into(),
                    danger: true,
                    then: Box::new(run(
                        sid,
                        Some(db.clone()),
                        scripts::truncate_database_sql(dialect, &db, &tables),
                        tr!("Truncated {db}", db = db),
                    )),
                });
            }
            ObjCmd::EmptyDatabase => {
                let Some(o) = self.objects_for(cmd, ctx, s) else { return };
                let lists = FOLDERS.iter().map(|(k, _)| (*k, names(&o, *k))).collect();
                self.dialogs.push(Box::new(objects::EmptyDialog::new(s.clone(), db, lists)));
            }
            ObjCmd::DropDatabase => {
                let sql = match dialect {
                    Dialect::MySql => admin::drop_database_sql(&db),
                    Dialect::Postgres => format!("DROP SCHEMA {} CASCADE", dialect.quote_ident(&db)),
                    _ => format!("DROP DATABASE {}", dialect.quote_ident(&db)),
                };
                actions.push(Action::Confirm {
                    title: tr("Drop database").into(),
                    message: tr!("Permanently delete database “{db}” and ALL of its tables and data?\n\nThis cannot be undone. Consider taking a backup first.", db = db),
                    confirm_label: tr("Drop database").into(),
                    danger: true,
                    then: Box::new(run(sid, None, vec![sql], tr!("Dropped {db}", db = db))),
                });
            }
            ObjCmd::Create(ObjectKind::Table) => actions.push(tab(Box::new(tabs::designer::DesignerTab::open(s.clone(), db, None)))),
            ObjCmd::Create(k) => {
                let Some(o) = self.objects_for(cmd, ctx, s) else { return };
                let table = self.selected.table().filter(|t| !t.2).map(|t| t.1.to_string());
                let tables = names(&o, ObjectKind::Table);
                self.dialogs.push(Box::new(objects::NewObjectDialog::new(s.clone(), db, k, tables, table)));
            }
            ObjCmd::Add => {
                if let Some((d, t, _)) = self.selected.table() {
                    let tab_ = Self::designer(s, d.to_string(), t.to_string());
                    let tab_ = match self.selected {
                        Node::Index(..) | Node::Parts(_, _, Part::Indexes) => tab_.on_indexes(),
                        Node::ForeignKey(..) | Node::Parts(_, _, Part::ForeignKeys) => tab_.on_foreign_keys(),
                        _ => tab_,
                    };
                    actions.push(tab(Box::new(tab_.adding())));
                }
            }
            ObjCmd::Alter => match (&self.selected, target) {
                (Node::Index(..), Some((d, _, _))) | (Node::ForeignKey(..), Some((d, _, _))) => {
                    let t = self.selected.table().map(|t| t.1.to_string()).unwrap_or_default();
                    let tab_ = Self::designer(s, d, t);
                    let tab_ = if matches!(self.selected, Node::Index(..)) { tab_.on_indexes() } else { tab_.on_foreign_keys() };
                    actions.push(tab(Box::new(tab_)));
                }
                (_, Some((d, ObjectKind::Table, t))) => actions.push(tab(Box::new(Self::designer(s, d, t)))),
                (_, Some((d, k, n))) => self.open_definition(ctx, s, &d, &n, k, true),
                _ => {}
            },
            ObjCmd::ManageColumns | ObjCmd::ManageIndexes | ObjCmd::ForeignKeys => {
                if let Some((d, t, _)) = self.selected.table() {
                    let tab_ = Self::designer(s, d.to_string(), t.to_string());
                    let tab_ = match cmd {
                        ObjCmd::ManageIndexes => tab_.on_indexes(),
                        ObjCmd::ForeignKeys => tab_.on_foreign_keys(),
                        _ => tab_,
                    };
                    actions.push(tab(Box::new(tab_)));
                }
            }
            ObjCmd::Rename => match target {
                Some((d, k @ (ObjectKind::View | ObjectKind::Trigger), n)) if dialect != Dialect::MySql => {
                    self.prompt_rename_object(s, k, d, n)
                }
                Some((d, ObjectKind::Trigger, n)) => self.prompt_rename_trigger(s, d, n),
                Some((d, ObjectKind::Event, n)) => self.prompt_rename_event(sid, d, n),
                Some((d, _, t)) => self.prompt_rename(sid, dialect, d, t),
                None => {}
            },
            ObjCmd::Duplicate => {
                if let Some((d, _, t)) = target {
                    self.dialogs.push(Box::new(objects::DuplicateDialog::new(ctx, s.clone(), d, t)));
                }
            }
            ObjCmd::ReorderColumns => {
                if let Some((d, _, _)) = target {
                    let t = self.selected.table().map(|t| t.1.to_string()).unwrap_or_default();
                    self.dialogs.push(Box::new(objects::ReorderDialog::new(ctx, s.clone(), d, t)));
                }
            }
            ObjCmd::ChangeType => {
                let tables = self.target_tables();
                self.dialogs.push(Box::new(objects::EngineDialog::new(ctx, s.clone(), db, tables)));
            }
            ObjCmd::Optimizer => {
                if let Some((d, t, _)) = self.selected.table() {
                    self.dialogs.push(Box::new(objects::OptimizerDialog::new(ctx, s.clone(), d.to_string(), t.to_string())));
                }
            }
            ObjCmd::Truncate => {
                let tables = self.target_tables();
                let statements: Vec<String> = tables
                    .iter()
                    .map(|t| match dialect {
                        Dialect::MySql => admin::truncate_table_sql(&db, t),
                        Dialect::Sqlite => format!("DELETE FROM {}", dialect.qualified(&db, t)),
                        _ => format!("TRUNCATE TABLE {}", dialect.qualified(&db, t)),
                    })
                    .collect();
                let what = tables.join(", ");
                actions.push(Action::Confirm {
                    title: tr("Truncate table").into(),
                    message: tr!("Delete ALL rows of “{what}” in “{db}”?\n\nThis cannot be undone.", what = what, db = db),
                    confirm_label: tr("Truncate").into(),
                    danger: true,
                    then: Box::new(run(sid, Some(db.clone()), statements, tr!("{what} emptied", what = what))),
                });
            }
            ObjCmd::Drop if matches!(self.selected, Node::Column(..) | Node::Index(..) | Node::ForeignKey(..)) => self.drop_part(ctx, s),
            ObjCmd::Drop => self.confirm_drop(sid, dialect, actions),
            ObjCmd::Diagnostics(op) if dialect == Dialect::MySql => {
                let dbs = self.databases();
                let tables = self.target_tables();
                self.dialogs.push(Box::new(objects::DiagnosticsDialog::new(ctx, s.clone(), dbs, db, tables, op)));
            }
            ObjCmd::Diagnostics(_) => self.open_maintenance(ctx, s, db, None),
            ObjCmd::Maintenance(op) => self.open_maintenance(ctx, s, db, Some(op)),
            ObjCmd::Flush => self.dialogs.push(Box::new(objects::FlushDialog::new(s.clone()))),
            ObjCmd::ShowCreate => {
                if let Some((d, k, n)) = target {
                    self.open_definition(ctx, s, &d, &n, k, false);
                }
            }
            ObjCmd::Backup | ObjCmd::BackupTable | ObjCmd::Restore => {
                let mut b = tabs::backup::BackupTab::new(s.clone(), (!db.is_empty()).then_some(db));
                let tables = self.target_tables();
                if cmd == ObjCmd::Restore {
                    b.show_script();
                } else if !tables.is_empty() {
                    b.select_tables(tables);
                }
                actions.push(tab(Box::new(b)));
            }
            ObjCmd::CopyDatabase | ObjCmd::CopyTable => {
                let mut c = tabs::copy::CopyTab::new(s.clone(), db);
                if cmd == ObjCmd::CopyTable {
                    c.select_tables(self.target_tables());
                }
                actions.push(tab(Box::new(c)));
            }
            ObjCmd::ExportData => self.export_data(cmd, ctx, s, actions),
            ObjCmd::ScheduledBackup => actions.push(tab(Box::new(tabs::schedules::SchedulesTab::backup(s.name.clone(), db)))),
            ObjCmd::SchemaDoc => {
                let Some(o) = self.objects_for(cmd, ctx, s) else { return };
                let chosen = self.target_tables();
                let tables = names(&o, ObjectKind::Table);
                self.dialogs.push(Box::new(objects::SchemaDocDialog::new(s.clone(), db, tables, &chosen)));
            }
            ObjCmd::Import => {
                let table = target.filter(|t| t.1 == ObjectKind::Table).map(|t| t.2).unwrap_or_default();
                actions.push(tab(Box::new(tabs::import::ImportTab::new(s.clone(), db, table))));
            }
            ObjCmd::ImportExternal => actions.push(tab(Box::new(tabs::import::ImportTab::external(s.clone(), db)))),
            ObjCmd::DataSync | ObjCmd::VisualCompare => {
                use tabs::compare::{CompareTab, Mode};
                let mode = if cmd == ObjCmd::DataSync { Mode::Data } else { Mode::Visual };
                let mut t = CompareTab::with_mode(s.clone(), (!db.is_empty()).then_some(db), mode);
                if let Some((_, ObjectKind::Table, table)) = target {
                    t.show_table(&table);
                }
                actions.push(tab(Box::new(t)));
            }
            ObjCmd::DataGen => {
                if let Some((d, t, _)) = self.selected.table() {
                    actions.push(tab(Box::new(tabs::datagen::DataGenTab::new(s.clone(), d.to_string(), t.to_string()))));
                }
            }
            ObjCmd::Compare => actions.push(tab(Box::new(tabs::compare::CompareTab::new(s.clone(), (!db.is_empty()).then_some(db))))),
            ObjCmd::ErDiagram => actions.push(tab(Box::new(tabs::er::ErTab::new(s.clone(), db)))),
            ObjCmd::QueryBuilder => actions.push(tab(Box::new(tabs::builder::QueryBuilderTab::new(s.clone(), db)))),
            ObjCmd::Users => actions.push(tab(Box::new(tabs::users::UsersTab::new(s.clone())))),
            ObjCmd::AddUser | ObjCmd::EditUser | ObjCmd::Privileges => {
                tabs::users::request(ctx, cmd);
                actions.push(tab(Box::new(tabs::users::UsersTab::new(s.clone()))));
            }
            ObjCmd::DataSearch => actions.push(tab(Box::new(tabs::search::SearchTab::new(s.clone())))),
            ObjCmd::Processes => actions.push(tab(Box::new(tabs::processes::ProcessTab::new(s.clone())))),
            ObjCmd::Dashboard => actions.push(tab(Box::new(tabs::dashboard::DashboardTab::new(s.clone())))),
            ObjCmd::CopyName => {
                let names: Vec<String> = if self.marked.len() > 1 {
                    self.targets().into_iter().map(|t| t.2).collect()
                } else {
                    self.selected.name().map(str::to_string).into_iter().collect()
                };
                ctx.copy_text(names.join("\n"));
            }
            ObjCmd::ChangeColour => self.dialogs.push(Box::new(objects::ColourDialog { server: s.clone() })),
            ObjCmd::CollapseAll => self.collapse_all(),
            ObjCmd::Disconnect => actions.push(Action::Disconnect(sid)),
        }
    }

    fn confirm_drop(&self, sid: Uuid, dialect: Dialect, actions: &mut Vec<Action>) {
        let nodes = if self.marked.len() > 1 { self.marked.as_slice() } else { std::slice::from_ref(&self.selected) };
        let objects: Vec<_> = nodes.iter().filter_map(|n| drop_statement(dialect, n)).collect();
        let Some((db, kind, name, first)) = objects.first().cloned() else { return };
        let (title, message, statements, success) = if objects.len() == 1 {
            let word = kind.keyword().to_lowercase();
            let word = crate::i18n::tr_or(&word).to_string();
            (
                tr!("Drop {word}", word = word),
                match &nodes[0] {
                    Node::TableTrigger(_, table, _) => {
                        tr!("Permanently drop {word} “{name}” of table “{db}.{table}”?", word = word, name = name, db = db, table = table)
                    }
                    _ => tr!("Permanently drop {word} “{db}.{name}”?", word = word, db = db, name = name),
                },
                vec![first],
                tr!("Dropped {name}", name = name),
            )
        } else {
            let list: Vec<String> = objects.iter().map(|(d, _, n, _)| format!("{d}.{n}")).collect();
            let mut st: Vec<String> = objects.iter().map(|o| o.3.clone()).collect();
            if dialect == Dialect::MySql {
                // The tables may reference each other.
                st.insert(0, "SET FOREIGN_KEY_CHECKS = 0".into());
                st.push("SET FOREIGN_KEY_CHECKS = 1".into());
            }
            (
                tr("Drop objects").into(),
                tr!("Permanently drop these {count} objects?\n\n{list}", count = list.len(), list = list.join("\n")),
                st,
                tr!("Dropped {count} objects", count = list.len()),
            )
        };
        actions.push(Action::Confirm {
            title,
            message: tr!("{message}\n\nThis cannot be undone.", message = message),
            confirm_label: tr("Drop").into(),
            danger: true,
            then: Box::new(run(sid, Some(db), statements, success)),
        });
    }

    /// One table opens the export dialog; several go to a folder, a file each.
    fn export_data(&mut self, cmd: ObjCmd, ctx: &egui::Context, s: &ServerHandle, actions: &mut Vec<Action>) {
        let db = self.selected.database().unwrap_or_default().to_string();
        let one = self.selected.table().map(|t| t.1.to_string()).filter(|_| self.marked.len() < 2);
        if let Some(table) = one {
            let req = BrowseRequest { db, table: table.clone(), ..Default::default() };
            let source = crate::export::ExportSource::Table { session: s.session.clone(), req };
            let job = crate::export::ExportJob::new(source, None, &table, s.session.dialect());
            actions.push(Action::Export(Box::new(job)));
            return;
        }
        let tables = if self.marked.len() > 1 {
            self.target_tables()
        } else {
            let Some(o) = self.objects_for(cmd, ctx, s) else { return };
            names(&o, ObjectKind::Table)
        };
        self.dialogs.push(Box::new(objects::ExportTablesDialog::new(s.clone(), db, tables)));
    }

    fn prompt(&mut self, title: String, value: String, make: MakeAction) {
        self.prompt = Some(Prompt { title, label: tr("New name").into(), value, make, error: None });
    }

    fn prompt_rename_database(&mut self, s: &ServerHandle, db: String) {
        let session = s.session.clone();
        let title = tr!("Rename database {db}", db = db);
        let value = db.clone();
        self.prompt(
            title,
            value,
            Box::new(move |to, ctx| {
                let (d, to, session) = (db.clone(), to.to_string(), session.clone());
                Ok(Done::Later(runtime::spawn(ctx, async move {
                    let mut c = session.conn().await.map_err(|e| e.to_string())?;
                    let m = c.as_mysql().map_err(|e| e.to_string())?;
                    let plan = admin::rename_database_plan(m, &d, &to).await.map_err(|e| e.to_string())?;
                    Ok(Pending::Confirm {
                        message: tr!("This will run:\n\n{plan}", plan = plan.join(";\n")),
                        database: d,
                        title: tr("Rename database").into(),
                        confirm: tr("Rename").into(),
                        statements: plan,
                        success: tr("Database renamed").into(),
                    })
                })))
            }),
        );
    }

    fn prompt_rename_trigger(&mut self, s: &ServerHandle, db: String, name: String) {
        let server = s.clone();
        self.prompt(
            tr!("Rename trigger {name}", name = name),
            name.clone(),
            Box::new(move |to, ctx| {
                sqlvanta_core::sql::ident::validate_ident(to)?;
                let (d, from, to) = (db.clone(), name.clone(), to.to_string());
                let task = objects::with_conn(ctx, &server, |c| {
                    Box::pin(async move {
                        let m = c.as_mysql().map_err(|e| e.to_string())?;
                        ops::rename_trigger(m, &d, &from, &to).await.map_err(|e| e.to_string())?;
                        Ok(tr!("Renamed to {to}", to = to))
                    })
                });
                Ok(Done::Job(Job { task, reload: Some(db.clone()) }))
            }),
        );
    }

    fn open_maintenance(&mut self, ctx: &egui::Context, s: &ServerHandle, db: String, op: Option<Maintenance>) {
        let dbs = self.databases();
        let tables = self.target_tables();
        self.dialogs.push(Box::new(crate::maintenance::MaintenanceDialog::new(ctx, s.clone(), dbs, db, tables, op)));
    }

    /// Rename a view or trigger of an engine other than MySQL.
    fn prompt_rename_object(&mut self, s: &ServerHandle, kind: ObjectKind, db: String, name: String) {
        let server = s.clone();
        let dialect = s.session.dialect();
        let table = self.selected.table().map(|t| t.1.to_string());
        // SQL Server names carry their schema; only the object is renamed.
        let bare = match name.split_once('.') {
            Some((_, n)) if dialect == Dialect::SqlServer => n.to_string(),
            _ => name.clone(),
        };
        let word = kind.keyword().to_lowercase();
        let word = crate::i18n::tr_or(&word).to_string();
        self.prompt(
            tr!("Rename {word} {name}", word = word, name = name),
            bare,
            Box::new(move |to, ctx| {
                sqlvanta_core::sql::ident::validate_ident(to)?;
                let (d, table, from, to) = (db.clone(), table.clone(), name.clone(), to.to_string());
                let task = objects::with_conn(ctx, &server, move |c| {
                    Box::pin(async move {
                        rename::rename(c, kind, &d, table.as_deref(), &from, &to).await.map_err(|e| e.to_string())?;
                        Ok(tr!("Renamed to {to}", to = to))
                    })
                });
                Ok(Done::Job(Job { task, reload: Some(db.clone()) }))
            }),
        );
        if let Some(p) = self.prompt.as_mut().filter(|_| kind == ObjectKind::View && dialect != Dialect::Postgres) {
            p.label = tr("New name (other views and code that use the old name are not updated)").into();
        }
    }

    fn prompt_rename_event(&mut self, sid: Uuid, db: String, name: String) {
        self.prompt(
            tr!("Rename event {name}", name = name),
            name.clone(),
            Box::new(move |to, _| {
                let sql = ops::rename_event_sql(&db, &name, to).map_err(|e| e.to_string())?;
                Ok(Done::Now(run(sid, Some(db.clone()), vec![sql], tr!("Renamed to {to}", to = to))))
            }),
        );
    }

    fn prompt_rename(&mut self, sid: Uuid, dialect: Dialect, d: String, t: String) {
        self.prompt(
            tr!("Rename {t}", t = t),
            t.clone(),
            Box::new(move |to, _| {
                sqlvanta_core::sql::ident::validate_ident(to)?;
                let sql = match dialect {
                    Dialect::MySql => admin::rename_table_sql(&d, &t, to).map_err(|e| e.to_string())?,
                    Dialect::SqlServer => {
                        format!("EXEC {}.sys.sp_rename {}, {}", dialect.quote_ident(&d), dialect.text_literal(&t), dialect.text_literal(to))
                    }
                    _ => format!("ALTER TABLE {} RENAME TO {}", dialect.qualified(&d, &t), dialect.quote_ident(&dialect.new_name(to))),
                };
                Ok(Done::Now(run(sid, Some(d.clone()), vec![sql], tr!("Renamed to {to}", to = to))))
            }),
        );
    }

    /// PostgreSQL schemas and SQL Server databases are renamed by one statement.
    fn prompt_rename_other_database(&mut self, sid: Uuid, dialect: Dialect, db: String) {
        let (word, note) = match dialect {
            Dialect::Postgres => ("schema", tr("Code in functions that names the old schema has to be changed by hand.")),
            _ => (
                "database",
                tr("It fails while anything else is connected to the database. Saved connections and jobs that name it have to be changed."),
            ),
        };
        self.prompt(
            tr!("Rename {word} {db}", word = word, db = db),
            db.clone(),
            Box::new(move |to, _| {
                let sql = scripts::rename_database_sql(dialect, &db, to).map_err(|e| e.to_string())?;
                Ok(Done::Now(Action::Confirm {
                    title: tr!("Rename {word}", word = word),
                    message: tr!("Rename “{db}” to “{to}”?\n\n{note}\n\nThis runs:\n{sql}", db = db, to = to, note = note, sql = sql),
                    confirm_label: tr("Rename").into(),
                    danger: true,
                    then: Box::new(run(sid, None, vec![sql], tr!("Renamed to {to}", to = to))),
                }))
            }),
        );
    }

    /// Load an object's definition and open it in a query tab: as the server
    /// gives it, or with `alter` as a script that changes the object.
    fn open_definition(&mut self, ctx: &egui::Context, s: &ServerHandle, db: &str, name: &str, kind: ObjectKind, alter: bool) {
        let session = s.session.clone();
        let (d, n) = (db.to_string(), name.to_string());
        let mysql = matches!(s.session.dialect(), Dialect::MySql);
        self.edit_tasks.push(runtime::spawn(ctx, async move {
            let mut c = session.conn().await.map_err(|e| e.to_string())?;
            // MySQL has always shown the editable script for both.
            let sql = if alter || mysql {
                scripts::edit_definition(&mut c, session.info(), kind, &d, &n).await
            } else {
                c.show_create(kind, &d, &n).await
            }
            .map_err(|e| e.to_string())?;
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
            if let Some(e) = &p.error {
                ui.colored_label(theme::danger(), e);
            }
            ui.horizontal(|ui| {
                let ok = ui.button("OK").clicked() || ui.input(|i| i.key_pressed(egui::Key::Enter));
                if ok {
                    match (p.make)(p.value.trim(), ui.ctx()) {
                        Ok(done) => {
                            match done {
                                Done::Now(a) => actions.push(a),
                                Done::Later(t) => self.edit_tasks.push(t),
                                Done::Job(j) => self.jobs.push(j),
                            }
                            close = true;
                        }
                        Err(e) => p.error = Some(e),
                    }
                }
                if ui.button(tr("Cancel")).clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                    close = true;
                }
            });
        });
        if close {
            self.prompt = None;
        }
    }
}

/// (database, kind, name, `DROP` statement) of a node that can be dropped whole.
fn drop_statement(dialect: Dialect, node: &Node) -> Option<(String, ObjectKind, String, String)> {
    let (db, kind, name) = node.object()?;
    let sql = match node {
        Node::TableTrigger(_, table, _) => scripts::drop_trigger_sql(dialect, &db, table, &name),
        _ => scripts::drop_sql(dialect, kind, &db, &name),
    };
    Some((db, kind, name, sql))
}

fn run(server: Uuid, database: Option<String>, statements: Vec<String>, success: String) -> Action {
    Action::RunSql { server, database, statements, success, refresh: true }
}

/// Label, icon and shortcut of a command.
pub fn describe(cmd: ObjCmd) -> (String, Option<Icon>, &'static str) {
    let (l, i, k) = match cmd {
        ObjCmd::Refresh => (tr("Refresh object browser"), Some(Icon::Refresh), "F5"),
        ObjCmd::OpenTable => (tr("Open table"), Some(Icon::Table), "F11"),
        ObjCmd::OpenTableNewTab => (tr("Open table in new tab"), None, "Ctrl+F11"),
        ObjCmd::Paste(Paste::Insert) => ("INSERT INTO <table>…", None, "Alt+Shift+I"),
        ObjCmd::Paste(Paste::Update) => ("UPDATE <table> SET…", None, "Alt+Shift+U"),
        ObjCmd::Paste(Paste::Delete) => ("DELETE FROM <table>…", None, "Alt+Shift+D"),
        ObjCmd::Paste(Paste::Select) => ("SELECT <columns>…", None, "Alt+Shift+S"),
        ObjCmd::CreateDatabase => (tr("Create database…"), Some(Icon::Database), "Ctrl+D"),
        ObjCmd::AlterDatabase => (tr("Alter database…"), None, "F6"),
        ObjCmd::RenameDatabase => (tr("Rename database…"), None, "F2"),
        ObjCmd::TruncateDatabase => (tr("Truncate database…"), None, "Shift+Del"),
        ObjCmd::EmptyDatabase => (tr("Empty database…"), None, ""),
        ObjCmd::DropDatabase => (tr("Drop database…"), Some(Icon::Trash), "Del"),
        ObjCmd::Create(ObjectKind::Table) => (tr("Create table"), Some(Icon::TableAdd), "F4"),
        ObjCmd::Create(ObjectKind::View) => (tr("Create view…"), Some(Icon::View), ""),
        ObjCmd::Create(ObjectKind::Procedure) => (tr("Create stored procedure…"), Some(Icon::Procedure), ""),
        ObjCmd::Create(ObjectKind::Function) => (tr("Create function…"), Some(Icon::Function), ""),
        ObjCmd::Create(ObjectKind::Trigger) => (tr("Create trigger…"), Some(Icon::Trigger), ""),
        ObjCmd::Create(ObjectKind::Event) => (tr("Create event…"), Some(Icon::Event), ""),
        ObjCmd::Create(ObjectKind::MaterializedView) => (tr("Create materialized view…"), Some(Icon::View), ""),
        ObjCmd::Create(ObjectKind::Package) => (tr("Create package…"), Some(Icon::Function), ""),
        ObjCmd::Create(ObjectKind::Sequence) => (tr("Create sequence…"), Some(Icon::Key), ""),
        ObjCmd::Create(ObjectKind::Synonym) => (tr("Create synonym…"), Some(Icon::Copy), ""),
        ObjCmd::Add => (tr("Add…"), None, ""),
        ObjCmd::Alter => (tr("Alter selected object"), Some(Icon::TableEdit), "F6"),
        ObjCmd::ManageColumns => (tr("Manage columns"), Some(Icon::Column), ""),
        ObjCmd::ManageIndexes => (tr("Manage indexes"), Some(Icon::Index), "F7"),
        ObjCmd::ForeignKeys => (tr("Relationships / foreign keys"), Some(Icon::TableKey), "F10"),
        ObjCmd::Rename => (tr("Rename…"), None, "F2"),
        ObjCmd::Duplicate => (tr("Duplicate table structure / data…"), Some(Icon::Copy), ""),
        ObjCmd::ReorderColumns => (tr("Reorder columns…"), None, "Ctrl+Alt+R"),
        ObjCmd::ChangeType => (tr("Change table type…"), None, ""),
        ObjCmd::ViewProperties => (tr("View advanced properties"), Some(Icon::Info), ""),
        ObjCmd::Optimizer => (tr("Calculate optimal data types…"), None, ""),
        ObjCmd::Truncate => (tr("Truncate table…"), None, "Shift+Del"),
        ObjCmd::Drop => (tr("Drop from database…"), Some(Icon::Trash), "Del"),
        ObjCmd::Diagnostics(Diagnostic::Analyze) => (tr("Table diagnostics…"), None, "Ctrl+Alt+T"),
        ObjCmd::Diagnostics(Diagnostic::Check) => (tr("Check table…"), None, ""),
        ObjCmd::Diagnostics(Diagnostic::Optimize) => (tr("Optimize table…"), None, ""),
        ObjCmd::Diagnostics(Diagnostic::Repair) => (tr("Repair table…"), None, ""),
        ObjCmd::Maintenance(op) => (crate::i18n::tr_or(op.label()), None, ""),
        ObjCmd::Flush => (tr("Flush…"), None, "Ctrl+Alt+F"),
        ObjCmd::ShowCreate => (tr("Show CREATE statement"), None, ""),
        ObjCmd::Backup => (tr("Backup as SQL dump…"), Some(Icon::DbExport), "Ctrl+Alt+E"),
        ObjCmd::Restore => (tr("Execute SQL script…"), Some(Icon::DbImport), "Ctrl+Shift+Q"),
        ObjCmd::ExportData => (tr("Export table data as…"), Some(Icon::Export), "Ctrl+Alt+C"),
        ObjCmd::ScheduledBackup => (tr("Scheduled backups…"), Some(Icon::Clock), "Ctrl+Alt+S"),
        ObjCmd::SchemaDoc => (tr("Create schema for database in HTML…"), None, "Ctrl+Alt+Shift+S"),
        ObjCmd::CopyDatabase => (tr("Copy database to different host/database…"), Some(Icon::Copy), ""),
        ObjCmd::CopyTable => (tr("Copy table(s) to different host/database…"), Some(Icon::Copy), ""),
        ObjCmd::BackupTable => (tr("Backup table(s) as SQL dump…"), Some(Icon::DbExport), ""),
        ObjCmd::Import => (tr("Import data from a file…"), Some(Icon::DbImport), "Ctrl+Shift+M"),
        ObjCmd::ImportExternal => (tr("Import external data (ODBC, other connection)…"), Some(Icon::DbImport), "Ctrl+Alt+O"),
        ObjCmd::DataSync => (tr("Data synchronization…"), Some(Icon::DbSync), "Ctrl+Alt+W"),
        ObjCmd::VisualCompare => (tr("Visual data compare…"), Some(Icon::DbSync), ""),
        ObjCmd::DataGen => (tr("Generate test data…"), None, ""),
        ObjCmd::Compare => (tr("Schema synchronization…"), Some(Icon::DbSync), "Ctrl+Q"),
        ObjCmd::ErDiagram => (tr("Schema designer (ER diagram)"), Some(Icon::Diagram), "Ctrl+Alt+D"),
        ObjCmd::QueryBuilder => (tr("Query builder"), Some(Icon::Builder), "Ctrl+K"),
        ObjCmd::Users => (tr("User manager"), Some(Icon::User), ""),
        ObjCmd::AddUser => (tr("Add new user…"), None, "Ctrl+U"),
        ObjCmd::EditUser => (tr("Edit user…"), None, "Ctrl+Alt+U"),
        ObjCmd::Privileges => (tr("Manage privileges"), None, "Ctrl+Shift+W"),
        ObjCmd::DataSearch => (tr("Data search"), Some(Icon::Search), "Ctrl+Shift+D"),
        ObjCmd::Processes => (tr("Process list"), None, ""),
        ObjCmd::Dashboard => (tr("Server dashboard"), Some(Icon::Chart), ""),
        ObjCmd::CopyName => (tr("Copy name"), None, ""),
        ObjCmd::ExplainTable => (tr("Explain table with AI…"), Some(Icon::Message), ""),
        ObjCmd::ChangeColour => (tr("Change object browser colour…"), None, ""),
        ObjCmd::CollapseAll => (tr("Collapse all"), None, "Shift+-"),
        ObjCmd::Disconnect => (tr("Disconnect"), Some(Icon::Plug), "Ctrl+W"),
    };
    (l.to_string(), i, k)
}

/// A menu entry for `cmd`; sets `out` when chosen.
/// The object browser's context menu of one table or view, for other screens.
pub fn table_menu(ui: &mut egui::Ui, s: &ServerHandle, database: &str, table: &str, is_view: bool) -> Option<ObjCmd> {
    let kind = if is_view { ObjectKind::View } else { ObjectKind::Table };
    let ex = Explorer { selected: Node::Object(database.into(), kind, table.into()), ..Explorer::default() };
    ex.node_menu(ui, s)
}

pub fn item(ui: &mut egui::Ui, ex: &Explorer, s: &ServerHandle, out: &mut Option<ObjCmd>, cmd: ObjCmd) {
    item_as(ui, ex, s, out, cmd, &describe(cmd).0);
}

/// [`item`] with its own label.
fn item_as(ui: &mut egui::Ui, ex: &Explorer, s: &ServerHandle, out: &mut Option<ObjCmd>, cmd: ObjCmd, label: &str) {
    let (_, icon, key) = describe(cmd);
    let key = if cmd == ObjCmd::Refresh && theme::execute_f5() { "F9" } else { key };
    let why = why_not(s.session.dialect(), cmd);
    if menu_item(ui, ex.enabled(cmd, s), icon, &format!("{label}{why}"), key) {
        *out = Some(cmd);
    }
}

/// Why this engine never offers `cmd`, for the menu entry.
fn why_not(dialect: Dialect, cmd: ObjCmd) -> &'static str {
    use ObjCmd as C;
    use ObjectKind as K;
    match (cmd, dialect) {
        (_, Dialect::MySql) => "",
        (C::RenameDatabase | C::TruncateDatabase | C::EmptyDatabase, Dialect::Sqlite) => tr(" (not for SQLite files)"),
        (C::RenameDatabase | C::TruncateDatabase | C::EmptyDatabase, Dialect::Oracle) => tr(" (not on Oracle)"),
        (C::Create(K::Procedure | K::Function), Dialect::Sqlite) => tr(" (not on SQLite)"),
        (C::AlterDatabase | C::ReorderColumns | C::ChangeType | C::Optimizer | C::Flush | C::Create(K::Event), _) => tr(" (MySQL only)"),
        _ => "",
    }
}

/// `old` without the column, index or foreign key of `node`, with the word
/// for it, its name and a warning about what else uses it.
fn without_part(old: &TableDesign, node: &Node) -> Result<(TableDesign, &'static str, String, String), String> {
    let mut new = old.clone();
    let mut warning = String::new();
    let name = node.name().unwrap_or_default().to_string();
    let word = match node {
        Node::Column(..) => {
            let users = tabs::designer::column_users(old, std::slice::from_ref(&name));
            if !users.is_empty() {
                warning = tr!("\n\nIt is used by {users}, which will change or be removed.", users = users.join(", "));
            }
            new.columns.retain(|c| c.name != name);
            tabs::designer::remove_column_refs(&mut new, &name);
            "column"
        }
        Node::Index(..) => {
            new.indexes.retain(|i| i.name != name && !(name == "PRIMARY" && i.kind == IndexKind::Primary));
            "index"
        }
        _ => {
            new.foreign_keys.retain(|f| f.name != name);
            tr("foreign key")
        }
    };
    if new == *old {
        return Err(tr!("The {word} {name} was not found. Refresh the object browser.", word = word, name = name));
    }
    Ok((new, word, name, warning))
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
    fn paste_templates_quote_column_names_as_values() {
        let cols = [col("a'); DROP TABLE t; --", "PRI")];
        for kind in [Paste::Insert, Paste::Update, Paste::Delete] {
            let sql = paste_sql(kind, Dialect::Postgres, "d", "t", &cols);
            assert!(sql.contains("'a''); DROP TABLE t; --'"), "{sql}");
        }
    }

    #[test]
    fn filters_follow_the_selected_node() {
        assert_eq!(scope_of(&Node::Server), (String::new(), None));
        assert_eq!(scope_of(&Node::Database("d".into())), ("d".into(), Some(ObjectKind::Table)));
        assert_eq!(scope_of(&Node::Folder("d".into(), ObjectKind::View)), ("d".into(), Some(ObjectKind::View)));
        let m = |text: &str, regex| Matcher::new(Some(&Filter { text: text.into(), regex }));
        assert!(m("SER", false).matches("users"));
        assert!(m("^u.*s$", true).matches("Users") && !m("^s", true).matches("users"));
        assert!(m("(", true).matches("anything"));
    }

    #[test]
    fn dropping_a_column_names_its_users() {
        use sqlvanta_core::db::ddl::{ColumnDef, IndexDef, IndexPart};
        let column = |n: &str| ColumnDef { name: n.into(), ..Default::default() };
        let part = IndexPart { column: "a".into(), ..Default::default() };
        let index = IndexDef { name: "ix".into(), parts: vec![part], ..Default::default() };
        let old = TableDesign { columns: vec![column("a"), column("b")], indexes: vec![index], ..Default::default() };
        let (new, word, _, warning) = without_part(&old, &Node::Column("d".into(), "t".into(), "a".into())).unwrap();
        assert_eq!((word, new.columns.len(), new.indexes.len()), ("column", 1, 0));
        assert!(warning.contains("ix"), "{warning}");
        assert!(without_part(&old, &Node::Index("d".into(), "t".into(), "nope".into())).is_err());
    }

    #[test]
    fn a_postgres_trigger_is_dropped_from_the_clicked_table() {
        let node = Node::TableTrigger("s".into(), "orders".into(), "audit".into());
        let (_, kind, _, sql) = drop_statement(Dialect::Postgres, &node).unwrap();
        assert_eq!(kind, ObjectKind::Trigger);
        assert_eq!(sql, "DROP TRIGGER IF EXISTS \"audit\" ON \"s\".\"orders\"");
    }

    #[test]
    fn node_scope() {
        let n = Node::Column("d".into(), "t".into(), "c".into());
        assert_eq!(n.database(), Some("d"));
        assert_eq!(n.table(), Some(("d", "t", false)));
        assert_eq!(Node::Server.database(), None);
    }
}
