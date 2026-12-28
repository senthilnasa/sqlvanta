//! Visual table designer: columns, indexes, foreign keys, checks and options.

use crate::i18n::{mark, tr};
use std::collections::{HashMap, HashSet};

use egui::RichText;
use egui_extras::{Column, TableBuilder};
use sqlvanta_core::db::ddl::{
    engine_has_foreign_keys, CheckDef, ColumnDef, DefaultValue, ForeignKeyDef, IndexDef, IndexKind, IndexPart, TableDesign, FK_ACTIONS,
    ROW_FORMATS,
};
use sqlvanta_core::db::{meta, Flavor, ServerInfo};
use sqlvanta_core::profile::EngineKind;
use uuid::Uuid;

use super::{Action, AppCtx, Cmd, ServerHandle, TabView};
use crate::runtime::{self, Task};
use crate::theme;
use crate::widgets::strip::{strip, StripEvent, StripTab};

// ---------------------------------------------------------------------------
// Pure helpers (unit tested)
// ---------------------------------------------------------------------------

/// A column data type split into the pieces the grid edits separately.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TypeParts {
    pub base: String,
    /// Text inside the first parentheses (length, precision, enum values).
    pub args: String,
    pub unsigned: bool,
    pub zerofill: bool,
    /// Anything else after the type, e.g. `with time zone`.
    pub extra: String,
}

pub fn parse_type(t: &str) -> TypeParts {
    let t = t.trim();
    let mut p = TypeParts::default();
    let (head, tail) = match t.find('(') {
        Some(open) => {
            // Find the matching close paren, ignoring parens inside quotes.
            let mut depth = 0;
            let mut in_q = false;
            let mut close = None;
            for (i, ch) in t.char_indices().skip_while(|(i, _)| *i < open) {
                match ch {
                    '\'' => in_q = !in_q,
                    '(' if !in_q => depth += 1,
                    ')' if !in_q => {
                        depth -= 1;
                        if depth == 0 {
                            close = Some(i);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            match close {
                Some(c) => {
                    p.args = t[open + 1..c].to_string();
                    (t[..open].trim().to_string(), t[c + 1..].trim().to_string())
                }
                None => (t.to_string(), String::new()),
            }
        }
        None => (t.to_string(), String::new()),
    };
    let mut extra: Vec<String> = Vec::new();
    let mut head_words: Vec<String> = Vec::new();
    for w in head.split_whitespace() {
        match w.to_ascii_lowercase().as_str() {
            "unsigned" => p.unsigned = true,
            "zerofill" => p.zerofill = true,
            _ => head_words.push(w.to_string()),
        }
    }
    for w in tail.split_whitespace() {
        match w.to_ascii_lowercase().as_str() {
            "unsigned" => p.unsigned = true,
            "zerofill" => p.zerofill = true,
            _ => extra.push(w.to_string()),
        }
    }
    p.base = head_words.join(" ");
    p.extra = extra.join(" ");
    p
}

pub fn compose_type(p: &TypeParts) -> String {
    let mut s = p.base.trim().to_string();
    if !p.args.trim().is_empty() {
        s.push_str(&format!("({})", p.args.trim()));
    }
    if p.unsigned {
        s.push_str(" unsigned");
    }
    if p.zerofill {
        s.push_str(" zerofill");
    }
    if !p.extra.trim().is_empty() {
        s.push(' ');
        s.push_str(p.extra.trim());
    }
    s
}

pub fn is_pk(d: &TableDesign, col: &str) -> bool {
    d.indexes.iter().any(|i| i.kind == IndexKind::Primary && i.parts.iter().any(|p| p.column == col))
}

pub fn set_pk(d: &mut TableDesign, col: &str, on: bool) {
    let pos = d.indexes.iter().position(|i| i.kind == IndexKind::Primary);
    if on {
        let idx = match pos {
            Some(p) => p,
            None => {
                d.indexes.insert(0, IndexDef { name: "PRIMARY".into(), kind: IndexKind::Primary, ..Default::default() });
                0
            }
        };
        if !d.indexes[idx].parts.iter().any(|p| p.column == col) {
            d.indexes[idx].parts.push(IndexPart { column: col.to_string(), ..Default::default() });
        }
        if let Some(c) = d.columns.iter_mut().find(|c| c.name == col) {
            c.nullable = false;
        }
    } else if let Some(p) = pos {
        d.indexes[p].parts.retain(|x| x.column != col);
        if d.indexes[p].parts.is_empty() {
            d.indexes.remove(p);
        }
    }
}

/// What a foreign key still lacks, or has twice.
fn fk_problem(f: &ForeignKeyDef) -> Option<&'static str> {
    let twice = |l: &[String]| l.iter().enumerate().any(|(i, c)| !c.is_empty() && l[..i].contains(c));
    if f.ref_table.is_empty() {
        Some(tr("Choose the referenced table."))
    } else if f.columns.is_empty() || f.columns.iter().chain(&f.ref_columns).any(String::is_empty) {
        Some(tr("Choose both columns of every pair, or remove the pair."))
    } else if twice(&f.columns) || twice(&f.ref_columns) {
        Some(tr("Each column can be in the key only once."))
    } else {
        None
    }
}

/// Keep indexes and foreign keys pointing at a renamed column.
pub fn rename_column_refs(d: &mut TableDesign, old: &str, new: &str) {
    if old == new {
        return;
    }
    for i in &mut d.indexes {
        for p in &mut i.parts {
            if p.column == old {
                p.column = new.to_string();
            }
        }
    }
    for f in &mut d.foreign_keys {
        for c in &mut f.columns {
            if c == old {
                *c = new.to_string();
            }
        }
    }
}

/// Drop index parts and foreign key columns that reference a removed column;
/// indexes and keys left without columns are removed.
pub fn remove_column_refs(d: &mut TableDesign, col: &str) {
    for i in &mut d.indexes {
        i.parts.retain(|p| p.column != col);
    }
    d.indexes.retain(|i| !i.parts.is_empty());
    d.foreign_keys.retain(|f| !f.columns.iter().any(|c| c == col));
}

fn unique_name(existing: impl Iterator<Item = String>, base: &str) -> String {
    let set: HashSet<String> = existing.collect();
    if !set.contains(base) {
        return base.to_string();
    }
    (2..).map(|n| format!("{base}_{n}")).find(|n| !set.contains(n)).unwrap()
}

/// Data types offered for a server, newest ones only where it has them.
fn data_types(kind: EngineKind, server: &ServerInfo) -> Vec<&'static str> {
    let list: &[&str] = match kind {
        EngineKind::MySql => &[
            "tinyint",
            "smallint",
            "mediumint",
            "int",
            "bigint",
            "serial",
            "decimal",
            "numeric",
            "float",
            "double",
            "real",
            "bit",
            "bool",
            "boolean",
            "date",
            "datetime",
            "timestamp",
            "time",
            "year",
            "char",
            "varchar",
            "tinytext",
            "text",
            "mediumtext",
            "longtext",
            "binary",
            "varbinary",
            "tinyblob",
            "blob",
            "mediumblob",
            "longblob",
            "enum",
            "set",
            "geometry",
            "point",
            "linestring",
            "polygon",
            "multipoint",
            "multilinestring",
            "multipolygon",
            "geometrycollection",
        ],
        EngineKind::Postgres => &[
            "smallint",
            "integer",
            "bigint",
            "serial",
            "bigserial",
            "numeric",
            "real",
            "double precision",
            "boolean",
            "char",
            "varchar",
            "text",
            "bytea",
            "date",
            "time",
            "timestamp",
            "timestamptz",
            "interval",
            "uuid",
            "json",
            "jsonb",
            "inet",
            "money",
        ],
        EngineKind::SqlServer => &[
            "tinyint",
            "smallint",
            "int",
            "bigint",
            "decimal",
            "numeric",
            "float",
            "real",
            "bit",
            "money",
            "char",
            "varchar",
            "nchar",
            "nvarchar",
            "text",
            "ntext",
            "binary",
            "varbinary",
            "date",
            "time",
            "datetime",
            "datetime2",
            "datetimeoffset",
            "uniqueidentifier",
            "xml",
        ],
        EngineKind::Sqlite => &["integer", "text", "real", "blob", "numeric", "boolean", "varchar", "date", "datetime"],
        EngineKind::Oracle => &[
            "number",
            "binary_float",
            "binary_double",
            "varchar2",
            "nvarchar2",
            "char",
            "nchar",
            "clob",
            "nclob",
            "blob",
            "raw",
            "date",
            "timestamp",
            "timestamp with time zone",
            "timestamp with local time zone",
            "interval year to month",
            "interval day to second",
            "rowid",
            "xmltype",
        ],
        // Not SQL databases; the designer is not offered for them.
        EngineKind::MongoDb | EngineKind::Redis => &[],
    };
    let mut types = list.to_vec();
    if kind == EngineKind::MySql {
        let maria = server.flavor == Flavor::MariaDb;
        for (name, maria_since, mysql_since) in [
            ("json", Some((10, 2, 7)), Some((5, 7, 8))),
            ("uuid", Some((10, 7, 0)), None),
            ("inet4", Some((10, 10, 0)), None),
            ("inet6", Some((10, 5, 0)), None),
            ("vector", Some((11, 7, 0)), Some((9, 0, 0))),
        ] {
            let since = if maria { maria_since } else { mysql_since };
            if since.is_some_and(|(a, b, c)| server.at_least(a, b, c)) {
                types.push(name);
            }
        }
    }
    types
}

/// The Default cell: empty = none, `NULL`, `CURRENT_TIMESTAMP`, `(expression)`
/// or a value. Values that would read as one of those are quoted.
pub fn default_text(d: &DefaultValue) -> String {
    match d {
        DefaultValue::None => String::new(),
        DefaultValue::Null => "NULL".into(),
        DefaultValue::Expression(e) => e.clone(),
        DefaultValue::Literal(v) if parse_default_text(v) == *d => v.clone(),
        DefaultValue::Literal(v) => format!("'{v}'"),
    }
}

pub fn parse_default_text(text: &str) -> DefaultValue {
    let upper = text.to_ascii_uppercase();
    if text.is_empty() {
        DefaultValue::None
    } else if upper == "NULL" {
        DefaultValue::Null
    } else if text.len() >= 2 && text.starts_with('\'') && text.ends_with('\'') {
        DefaultValue::Literal(text[1..text.len() - 1].to_string())
    } else if ["CURRENT_TIMESTAMP", "CURRENT_DATE", "NOW(", "LOCALTIME"].iter().any(|p| upper.starts_with(p))
        || (text.starts_with('(') && text.ends_with(')'))
        || text.ends_with("()")
    {
        DefaultValue::Expression(text.to_string())
    } else {
        DefaultValue::Literal(text.to_string())
    }
}

/// Values of an `ENUM(...)` / `SET(...)` argument list.
pub fn parse_enum(args: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut chars = args.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\'' {
            continue;
        }
        let mut v = String::new();
        while let Some(c) = chars.next() {
            if c == '\'' {
                if chars.peek() != Some(&'\'') {
                    break;
                }
                chars.next();
            }
            v.push(c);
        }
        out.push(v);
    }
    out
}

pub fn compose_enum(values: &[String]) -> String {
    values.iter().map(|v| format!("'{}'", v.replace('\'', "''"))).collect::<Vec<_>>().join(",")
}

/// Columns whose type has a character set.
fn is_textual(base: &str) -> bool {
    let t = base.to_ascii_lowercase();
    ["char", "text", "enum", "set"].iter().any(|p| t.contains(p)) && !t.contains("binary")
}

/// Indexes and foreign keys that use any of `columns`.
pub fn column_users(d: &TableDesign, columns: &[String]) -> Vec<String> {
    let mut out: Vec<String> = d
        .indexes
        .iter()
        .filter(|i| i.parts.iter().any(|p| columns.contains(&p.column)))
        .map(|i| tr!("index {name}", name = i.name))
        .collect();
    out.extend(
        d.foreign_keys.iter().filter(|f| f.columns.iter().any(|c| columns.contains(c))).map(|f| tr!("foreign key {name}", name = f.name)),
    );
    out
}

fn default_text_type(kind: EngineKind) -> &'static str {
    match kind {
        EngineKind::Sqlite => "text",
        EngineKind::Oracle => "varchar2(255)",
        _ => "varchar(255)",
    }
}

fn default_int_type(kind: EngineKind) -> &'static str {
    match kind {
        EngineKind::Sqlite => "integer",
        EngineKind::Postgres => "integer",
        EngineKind::Oracle => "number(10)",
        _ => "int",
    }
}

fn new_design(kind: EngineKind) -> TableDesign {
    let mut d = TableDesign {
        name: "new_table".into(),
        engine: if kind == EngineKind::MySql { "InnoDB".into() } else { String::new() },
        columns: vec![ColumnDef {
            name: "id".into(),
            data_type: default_int_type(kind).into(),
            nullable: false,
            auto_increment: true,
            ..Default::default()
        }],
        ..Default::default()
    };
    set_pk(&mut d, "id", true);
    d
}

// ---------------------------------------------------------------------------
// Tab
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Columns,
    Indexes,
    ForeignKeys,
    Checks,
    Advanced,
    Preview,
}

const PAGES: [(Page, &str); 6] = [
    (Page::Columns, mark("Columns")),
    (Page::Indexes, mark("Indexes")),
    (Page::ForeignKeys, mark("Foreign Keys")),
    (Page::Checks, mark("Check Constraint")),
    (Page::Advanced, mark("Advanced")),
    (Page::Preview, mark("SQL Preview")),
];

/// Selection and dialogs of the column grid.
#[derive(Default)]
struct ColumnGrid {
    /// Row the keyboard commands apply to.
    current: usize,
    /// Rows ticked for deleting.
    marked: HashSet<usize>,
    hide_language: bool,
    /// Rows waiting for "Do you want to drop…?".
    drop_ask: Option<Vec<usize>>,
    /// ENUM / SET editor: row and values.
    values: Option<(usize, Vec<String>)>,
}

#[derive(Default)]
struct MysqlMeta {
    engines: Vec<String>,
    charsets: Vec<(String, String)>,
    /// (collation, charset)
    collations: Vec<(String, String)>,
}

enum RefMsg {
    Tables(String, Vec<String>),
    Columns(String, String, Vec<String>),
}

pub struct DesignerTab {
    server: ServerHandle,
    database: String,
    table: Option<String>,
    uid: Uuid,
    kind: EngineKind,

    design: Option<TableDesign>,
    /// What the form was loaded with; `dirty()` compares against it.
    baseline: TableDesign,
    /// Existing design to diff against (None for a new table).
    original: Option<TableDesign>,
    load_task: Task<Result<TableDesign, String>>,
    load_error: Option<String>,

    page: Page,
    grid: ColumnGrid,
    sel_index: usize,
    sel_fk: usize,
    /// Add a row to the starting page after loading.
    add_on_load: bool,

    meta_task: Task<Result<MysqlMeta, String>>,
    mysql_meta: MysqlMeta,
    dbs_task: Task<Result<Vec<String>, String>>,
    databases: Vec<String>,
    ref_tasks: Vec<Task<Result<RefMsg, String>>>,
    ref_tables: HashMap<String, Vec<String>>,
    ref_cols: HashMap<(String, String), Vec<String>>,
    requested: HashSet<String>,

    preview_task: Task<Result<Vec<String>, String>>,
    preview: Option<Result<Vec<String>, String>>,
    preview_for: Option<TableDesign>,
    preview_pending_for: Option<TableDesign>,

    save_task: Task<Result<usize, String>>,
    save_name: String,
    save_error: Option<String>,
}

impl DesignerTab {
    pub fn open(server: ServerHandle, database: String, table: Option<String>) -> Self {
        let kind = server.session.kind();
        Self {
            server,
            database,
            table,
            uid: Uuid::new_v4(),
            kind,
            design: None,
            baseline: TableDesign::default(),
            original: None,
            load_task: Task::idle(),
            load_error: None,
            page: Page::Columns,
            grid: ColumnGrid::default(),
            sel_index: 0,
            sel_fk: 0,
            add_on_load: false,
            meta_task: Task::idle(),
            mysql_meta: MysqlMeta::default(),
            dbs_task: Task::idle(),
            databases: Vec::new(),
            ref_tasks: Vec::new(),
            ref_tables: HashMap::new(),
            ref_cols: HashMap::new(),
            requested: HashSet::new(),
            preview_task: Task::idle(),
            preview: None,
            preview_for: None,
            preview_pending_for: None,
            save_task: Task::idle(),
            save_name: String::new(),
            save_error: None,
        }
    }

    /// Start on the Indexes page.
    pub fn on_indexes(mut self) -> Self {
        self.page = Page::Indexes;
        self
    }

    /// Add a row to the page it starts on, once the table is loaded.
    pub fn adding(mut self) -> Self {
        self.add_on_load = true;
        self
    }

    /// Start on the Foreign keys page.
    pub fn on_foreign_keys(mut self) -> Self {
        self.page = Page::ForeignKeys;
        self
    }

    fn start_load(&mut self, ctx: &egui::Context) {
        self.design = None;
        self.load_error = None;
        self.preview = None;
        self.preview_for = None;
        match self.table.clone() {
            None => {
                let mut d = new_design(self.kind);
                d.options.mariadb = self.server.session.info().flavor == Flavor::MariaDb;
                self.baseline = d.clone();
                self.original = None;
                self.design = Some(d);
            }
            Some(t) => {
                let session = self.server.session.clone();
                let db = self.database.clone();
                self.load_task = runtime::spawn(ctx, async move {
                    let mut c = session.conn().await.map_err(|e| e.to_string())?;
                    c.table_design(&db, &t).await.map_err(|e| e.to_string())
                });
            }
        }
    }

    fn start_meta(&mut self, ctx: &egui::Context) {
        let session = self.server.session.clone();
        if self.kind == EngineKind::MySql {
            self.meta_task = runtime::spawn(ctx, async move {
                let mut c = session.conn().await.map_err(|e| e.to_string())?;
                let m = c.as_mysql().map_err(|e| e.to_string())?;
                Ok(MysqlMeta {
                    engines: meta::engines(m).await.unwrap_or_default(),
                    charsets: meta::charsets(m).await.unwrap_or_default(),
                    collations: meta::collations(m).await.unwrap_or_default(),
                })
            });
        }
        let session = self.server.session.clone();
        self.dbs_task = runtime::spawn(ctx, async move {
            let mut c = session.conn().await.map_err(|e| e.to_string())?;
            let d = c.list_databases().await.map_err(|e| e.to_string())?;
            Ok(d.into_iter().map(|d| d.name).collect())
        });
    }

    fn ensure_tables(&mut self, ctx: &egui::Context, db: &str) {
        if self.requested.insert(format!("t:{db}")) {
            let session = self.server.session.clone();
            let db = db.to_string();
            self.ref_tasks.push(runtime::spawn(ctx, async move {
                let mut c = session.conn().await.map_err(|e| e.to_string())?;
                let o = c.list_objects(&db).await.map_err(|e| e.to_string())?;
                Ok(RefMsg::Tables(db, o.tables.into_iter().map(|t| t.name).collect()))
            }));
        }
    }

    fn ensure_cols(&mut self, ctx: &egui::Context, db: &str, table: &str) {
        if table.is_empty() {
            return;
        }
        if self.requested.insert(format!("c:{db}:{table}")) {
            let session = self.server.session.clone();
            let (db, table) = (db.to_string(), table.to_string());
            self.ref_tasks.push(runtime::spawn(ctx, async move {
                let mut c = session.conn().await.map_err(|e| e.to_string())?;
                let cols = c.columns(&db, &table).await.map_err(|e| e.to_string())?;
                Ok(RefMsg::Columns(db, table, cols.into_iter().map(|c| c.name).collect()))
            }));
        }
    }

    fn poll_tasks(&mut self, ctx: &egui::Context, app: &mut AppCtx) {
        if let Some(r) = self.load_task.take() {
            match r {
                Ok(d) => {
                    self.baseline = d.clone();
                    self.original = Some(d.clone());
                    self.design = Some(d);
                    self.sel_index = 0;
                    self.sel_fk = 0;
                    self.load_error = None;
                    if std::mem::take(&mut self.add_on_load) {
                        self.add_row();
                    }
                }
                Err(e) => self.load_error = Some(e),
            }
        }
        if let Some(Ok(m)) = self.meta_task.take() {
            self.mysql_meta = m;
        }
        if let Some(Ok(d)) = self.dbs_task.take() {
            self.databases = d;
        }
        let mut finished = Vec::new();
        for (i, t) in self.ref_tasks.iter_mut().enumerate() {
            if let Some(r) = t.take() {
                finished.push((i, r));
            }
        }
        for (i, r) in finished.into_iter().rev() {
            self.ref_tasks.remove(i);
            match r {
                Ok(RefMsg::Tables(db, t)) => {
                    self.ref_tables.insert(db, t);
                }
                Ok(RefMsg::Columns(db, t, c)) => {
                    self.ref_cols.insert((db, t), c);
                }
                Err(_) => {}
            }
        }
        if let Some(r) = self.preview_task.take() {
            self.preview = Some(r);
            self.preview_for = self.preview_pending_for.take();
        }
        if let Some(r) = self.save_task.take() {
            match r {
                Ok(n) => {
                    app.toasts.success(if n == 0 {
                        tr("No changes to apply").to_string()
                    } else {
                        tr!("Table “{save_name}” saved", save_name = self.save_name)
                    });
                    self.save_error = None;
                    self.table = Some(self.save_name.clone());
                    app.push(Action::Refresh { server: self.server.id, database: Some(self.database.clone()) });
                    self.start_load(ctx);
                }
                Err(e) => self.save_error = Some(e),
            }
        }
    }

    fn save(&mut self, ctx: &egui::Context) {
        let Some(new) = self.design.clone() else { return };
        let old = self.original.clone();
        let db = self.database.clone();
        let session = self.server.session.clone();
        let server = self.server.name.clone();
        self.save_name = new.name.clone();
        self.save_error = None;
        self.save_task = runtime::spawn(ctx, async move {
            let mut c = session.conn().await.map_err(|e| e.to_string())?;
            let stmts = c.design_sql(&db, old.as_ref(), &new).map_err(|e| e.to_string())?;
            if stmts.is_empty() {
                return Ok(0);
            }
            let started = std::time::Instant::now();
            let r = c.apply_ddl(&stmts).await;
            crate::tabs::log_sql(&server, &db, &stmts.join(";\n"), r.is_ok(), started.elapsed());
            r.map_err(|e| e.to_string())?;
            Ok(stmts.len())
        });
    }

    fn update_preview(&mut self, ctx: &egui::Context) {
        if self.page != Page::Preview || self.preview_task.is_running() {
            return;
        }
        let Some(d) = &self.design else { return };
        if self.preview_for.as_ref() == Some(d) {
            return;
        }
        let new = d.clone();
        let old = self.original.clone();
        let db = self.database.clone();
        let session = self.server.session.clone();
        self.preview_pending_for = Some(new.clone());
        self.preview_task = runtime::spawn(ctx, async move {
            let c = session.conn().await.map_err(|e| e.to_string())?;
            c.design_sql(&db, old.as_ref(), &new).map_err(|e| e.to_string())
        });
    }

    fn is_mysql(&self) -> bool {
        self.kind == EngineKind::MySql
    }

    // -- Columns -----------------------------------------------------------

    fn add_column(&mut self, d: &mut TableDesign, at: usize) {
        let name = unique_name(d.columns.iter().map(|c| c.name.clone()), "column");
        let column = ColumnDef { name, data_type: default_text_type(self.kind).into(), nullable: true, ..Default::default() };
        let at = at.min(d.columns.len());
        d.columns.insert(at, column);
        self.grid.current = at;
        self.grid.marked.clear();
    }

    /// The ticked rows, or the current one.
    fn chosen_columns(&self, d: &TableDesign) -> Vec<usize> {
        let mut v: Vec<usize> = self.grid.marked.iter().copied().filter(|i| *i < d.columns.len()).collect();
        if v.is_empty() && self.grid.current < d.columns.len() {
            v.push(self.grid.current);
        }
        v.sort_unstable();
        v
    }

    fn move_column(&mut self, d: &mut TableDesign, down: bool) {
        let i = self.grid.current;
        let j = if down { i + 1 } else { i.wrapping_sub(1) };
        if i < d.columns.len() && j < d.columns.len() {
            d.columns.swap(i, j);
            self.grid.current = j;
            self.grid.marked.clear();
        }
    }

    /// Ask before dropping columns the table already has; new ones just go.
    fn delete_columns(&mut self, d: &mut TableDesign) {
        let rows = self.chosen_columns(d);
        if rows.iter().any(|i| d.columns[*i].original_name.is_some() && self.original.is_some()) {
            self.grid.drop_ask = Some(rows);
        } else {
            self.remove_columns(d, &rows);
        }
    }

    fn remove_columns(&mut self, d: &mut TableDesign, rows: &[usize]) {
        for i in rows.iter().rev().filter(|i| **i < d.columns.len()).copied().collect::<Vec<_>>() {
            let name = d.columns.remove(i).name;
            remove_column_refs(d, &name);
        }
        self.grid.marked.clear();
        self.grid.current = self.grid.current.min(d.columns.len().saturating_sub(1));
        self.sel_index = self.sel_index.min(d.indexes.len().saturating_sub(1));
        self.sel_fk = self.sel_fk.min(d.foreign_keys.len().saturating_sub(1));
    }

    fn drop_question(&mut self, ctx: &egui::Context, d: &mut TableDesign) {
        let Some(rows) = self.grid.drop_ask.clone() else { return };
        let names: Vec<String> = rows.iter().filter_map(|i| d.columns.get(*i)).map(|c| c.name.clone()).collect();
        let users = column_users(d, &names);
        let mut answer = None;
        egui::Modal::new(egui::Id::unique((self.uid, "dropcols"))).show(ctx, |ui| {
            ui.set_max_width(440.0);
            ui.heading(tr("Drop column"));
            ui.label(tr!("Do you want to drop the selected column(s)?\n\n{names}", names = names.join(", ")));
            if !users.is_empty() {
                ui.add_space(6.0);
                ui.colored_label(
                    theme::warning(),
                    tr!("Used by {users}. They will be changed, or removed when no column is left.", users = users.join(", ")),
                );
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button(tr("Yes")).clicked() {
                    answer = Some(true);
                }
                if ui.button(tr("No")).clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                    answer = Some(false);
                }
            });
        });
        if let Some(yes) = answer {
            self.grid.drop_ask = None;
            if yes {
                self.remove_columns(d, &rows);
            }
        }
    }

    /// The ENUM / SET value list editor.
    fn values_editor(&mut self, ctx: &egui::Context, d: &mut TableDesign) {
        let Some((row, mut values)) = self.grid.values.take() else { return };
        let Some(column) = d.columns.get_mut(row) else { return };
        let mut open = true;
        egui::Modal::new(egui::Id::unique((self.uid, "values"))).show(ctx, |ui| {
            ui.set_min_width(340.0);
            ui.heading(tr!("Values of {name}", name = column.name));
            let mut action = None;
            egui::ScrollArea::vertical().max_height(300.0).show(ui, |ui| {
                for (i, v) in values.iter_mut().enumerate() {
                    ui.horizontal(|ui| {
                        ui.add(egui::TextEdit::singleline(v).desired_width(220.0).id(egui::Id::unique((self.uid, "value", i))));
                        for (label, tip, op) in [("⏶", tr("Move up"), 0), ("⏷", tr("Move down"), 1), ("✖", tr("Remove"), 2)] {
                            if ui.small_button(label).on_hover_text(tip).clicked() {
                                action = Some((i, op));
                            }
                        }
                    });
                }
            });
            match action {
                Some((i, 0)) if i > 0 => values.swap(i, i - 1),
                Some((i, 1)) if i + 1 < values.len() => values.swap(i, i + 1),
                Some((i, 2)) => {
                    values.remove(i);
                }
                _ => {}
            }
            if ui.button(tr("➕ Add value")).clicked() {
                values.push(String::new());
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button("OK").clicked() {
                    let mut p = parse_type(&column.data_type);
                    p.args = compose_enum(&values);
                    column.data_type = compose_type(&p);
                    open = false;
                }
                if ui.button(tr("Cancel")).clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                    open = false;
                }
            });
        });
        if open {
            self.grid.values = Some((row, values));
        }
    }

    fn columns_ui(&mut self, ui: &mut egui::Ui, d: &mut TableDesign) {
        let mysql = self.is_mysql();
        let has_comment = matches!(self.kind, EngineKind::MySql | EngineKind::Postgres | EngineKind::Oracle);
        let types = data_types(self.kind, self.server.session.info());
        let language = mysql && !self.grid.hide_language;
        let n = d.columns.len();

        ui.horizontal(|ui| {
            if ui.button("➕").on_hover_text(crate::icons::keys(tr("Add column (Alt+Ins inserts above the current one)"))).clicked() {
                self.add_column(d, n);
            }
            let any = !d.columns.is_empty();
            if ui
                .add_enabled(any, egui::Button::new("➖"))
                .on_hover_text(crate::icons::keys(tr("Drop selected column(s) (Alt+Del)")))
                .clicked()
            {
                self.delete_columns(d);
            }
            if ui.add_enabled(any, egui::Button::new("⏶")).on_hover_text(crate::icons::keys(tr("Move up (Alt+Up)"))).clicked() {
                self.move_column(d, false);
            }
            if ui.add_enabled(any, egui::Button::new("⏷")).on_hover_text(crate::icons::keys(tr("Move down (Alt+Down)"))).clicked() {
                self.move_column(d, true);
            }
            if mysql {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.checkbox(&mut self.grid.hide_language, tr("Hide language options"));
                });
            }
        });

        // (heading, width, minimum width)
        let mut heads: Vec<(&str, f32, f32)> =
            vec![("", 24.0, 24.0), (tr("Column Name"), 210.0, 90.0), (tr("Data Type"), 140.0, 90.0), (tr("Length"), 70.0, 40.0)];
        heads.extend([(tr("Default"), 130.0, 60.0), (tr("PK?"), 36.0, 30.0), (tr("Not Null?"), 74.0, 40.0)]);
        if mysql {
            heads.push((tr("Unsigned?"), 72.0, 40.0));
        }
        heads.push((tr("Auto Incr?"), 72.0, 40.0));
        if mysql {
            heads.push((tr("Zerofill?"), 62.0, 40.0));
        }
        if language {
            heads.extend([(tr("Charset"), 100.0, 60.0), (tr("Collation"), 160.0, 60.0)]);
        }
        if mysql {
            heads.push((tr("On Update"), 76.0, 40.0));
        }
        if has_comment {
            heads.push((tr("Comment"), 180.0, 60.0));
        }
        heads.extend([(tr("Virtuality"), 96.0, 70.0), (tr("Expression"), 200.0, 80.0)]);

        // The widths are for the default text size.
        let k = (egui::TextStyle::Body.resolve(ui.style()).size / 13.0).max(1.0);
        for h in &mut heads {
            h.1 *= k;
        }
        let height = ui.text_style_height(&egui::TextStyle::Body) + 9.0;
        let mut renames: Vec<(String, String)> = Vec::new();
        let mut pk_toggles: Vec<(String, bool)> = Vec::new();
        let mut new_name = String::new();
        let mut current = None;
        let mut values_for = None;

        egui::ScrollArea::horizontal().id_salt((self.uid, "colsx", language)).auto_shrink([false, false]).show(ui, |ui| {
            let mut table = TableBuilder::new(ui)
                .id_salt((self.uid, "cols", language))
                .striped(true)
                .auto_shrink([false, false])
                .cell_layout(egui::Layout::left_to_right(egui::Align::Center));
            for (_, width, min) in &heads {
                table = table.column(Column::initial(*width).at_least(*min).resizable(true).clip(true));
            }
            let table = table.header(height, |mut header| {
                for (title, ..) in &heads {
                    header.col(|ui| {
                        ui.add(egui::Label::new(RichText::new(*title).strong()).truncate());
                    });
                }
            });
            table.body(|body| {
                body.rows(height, n + 1, |mut row| {
                    let i = row.index();
                    row.set_selected(i == self.grid.current || self.grid.marked.contains(&i));
                    let id = |what: &str| egui::Id::unique((self.uid, what, i));
                    let text = |ui: &mut egui::Ui, value: &mut String, what: &str| {
                        ui.add(egui::TextEdit::singleline(value).id(id(what)).desired_width(f32::INFINITY).frame(egui::Frame::NONE))
                    };
                    // The blank row at the end adds a column as soon as it is named.
                    if i == n {
                        row.col(|_| {});
                        row.col(|ui| {
                            text(ui, &mut new_name, "name");
                        });
                        for _ in 2..heads.len() {
                            row.col(|_| {});
                        }
                        return;
                    }
                    let pk = is_pk(d, &d.columns[i].name);
                    let table_collation = d.collation.clone();
                    let c = &mut d.columns[i];
                    let mut parts = parse_type(&c.data_type);
                    let before = parts.clone();
                    let mut touched = false;
                    let mut see = |r: &egui::Response| touched |= r.has_focus() || r.clicked();

                    row.col(|ui| {
                        let mut on = self.grid.marked.contains(&i);
                        if ui.checkbox(&mut on, "").changed() {
                            if on {
                                self.grid.marked.insert(i);
                            } else {
                                self.grid.marked.remove(&i);
                            }
                        }
                    });
                    row.col(|ui| {
                        let old = c.name.clone();
                        let r = text(ui, &mut c.name, "name");
                        see(&r);
                        // All of a name that is wider than its cell.
                        let r = if old.chars().count() > 20 { r.on_hover_text(&old) } else { r };
                        if r.changed() {
                            renames.push((old, c.name.clone()));
                        }
                    });
                    row.col(|ui| {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.menu_button("⏷", |ui| {
                                egui::ScrollArea::vertical().max_height(320.0).show(ui, |ui| {
                                    for t in &types {
                                        if ui.selectable_label(parts.base.eq_ignore_ascii_case(t), *t).clicked() {
                                            let list = |b: &str| b.eq_ignore_ascii_case("enum") || b.eq_ignore_ascii_case("set");
                                            // ENUM and SET open their editor right away.
                                            if list(t) {
                                                values_for = Some(i);
                                            }
                                            if list(t) != list(&parts.base) {
                                                parts.args.clear();
                                            }
                                            if t.eq_ignore_ascii_case("varchar") && parts.args.is_empty() {
                                                parts.args = "255".into();
                                            }
                                            parts.base = (*t).to_string();
                                            ui.close();
                                        }
                                    }
                                });
                            });
                            see(&text(ui, &mut parts.base, "type"));
                        });
                    });
                    row.col(|ui| {
                        if parts.base.eq_ignore_ascii_case("enum") || parts.base.eq_ignore_ascii_case("set") {
                            let label = if parts.args.is_empty() { tr("values…") } else { &parts.args };
                            if ui.add(egui::Button::new(label).frame(false).truncate()).on_hover_text(tr("Edit the values")).clicked() {
                                values_for = Some(i);
                            }
                        } else {
                            see(&text(ui, &mut parts.args, "length"));
                        }
                    });
                    let generated = !c.generated.trim().is_empty();
                    row.col(|ui| {
                        ui.add_enabled_ui(!generated, |ui| {
                            let mut v = default_text(&c.default);
                            let r = text(ui, &mut v, "default");
                            see(&r);
                            if r.on_hover_text(tr("Empty: no default. NULL, CURRENT_TIMESTAMP, (expression) or a value; '' for empty text"))
                                .changed()
                            {
                                c.default = parse_default_text(&v);
                            }
                        });
                    });
                    row.col(|ui| {
                        let mut on = pk;
                        if ui.checkbox(&mut on, "").changed() {
                            pk_toggles.push((c.name.clone(), on));
                        }
                    });
                    row.col(|ui| {
                        let mut not_null = !c.nullable;
                        if ui.add_enabled(!pk, egui::Checkbox::without_text(&mut not_null)).changed() {
                            c.nullable = !not_null;
                        }
                    });
                    if mysql {
                        row.col(|ui| {
                            ui.checkbox(&mut parts.unsigned, "");
                        });
                    }
                    row.col(|ui| {
                        ui.checkbox(&mut c.auto_increment, "");
                    });
                    if mysql {
                        row.col(|ui| {
                            ui.checkbox(&mut parts.zerofill, "");
                        });
                    }
                    if language {
                        let textual = is_textual(&parts.base);
                        let charset = self
                            .mysql_meta
                            .collations
                            .iter()
                            .find(|(name, _)| *name == c.collation)
                            .map(|(_, cs)| cs.clone())
                            .unwrap_or_default();
                        row.col(|ui| {
                            ui.add_enabled_ui(textual, |ui| {
                                egui::ComboBox::from_id_salt(id("charset"))
                                    .width(ui.available_width() - 8.0)
                                    .selected_text(&charset)
                                    .show_ui(ui, |ui| {
                                        if ui.selectable_label(c.collation.is_empty(), tr("(table default)")).clicked() {
                                            c.collation.clear();
                                        }
                                        for (cs, default) in &self.mysql_meta.charsets {
                                            if ui.selectable_label(*cs == charset, cs).clicked() {
                                                c.collation = default.clone();
                                            }
                                        }
                                    });
                            });
                        });
                        row.col(|ui| {
                            ui.add_enabled_ui(textual, |ui| {
                                egui::ComboBox::from_id_salt(id("collation"))
                                    .width(ui.available_width() - 8.0)
                                    .truncate()
                                    .selected_text(&c.collation)
                                    .show_ui(ui, |ui| {
                                        ui.selectable_value(&mut c.collation, String::new(), tr("(table default)"));
                                        let of = if charset.is_empty() {
                                            self.mysql_meta.collations.iter().find(|(n, _)| *n == table_collation).map(|x| x.1.clone())
                                        } else {
                                            Some(charset.clone())
                                        };
                                        for (name, cs) in &self.mysql_meta.collations {
                                            if of.as_ref().is_none_or(|o| o == cs) {
                                                ui.selectable_value(&mut c.collation, name.clone(), name);
                                            }
                                        }
                                    });
                            });
                        });
                    }
                    if mysql {
                        row.col(|ui| {
                            let timed = matches!(parts.base.to_ascii_lowercase().as_str(), "timestamp" | "datetime");
                            let mut on = !c.on_update.is_empty();
                            let r = ui.add_enabled(timed || on, egui::Checkbox::without_text(&mut on));
                            if r.on_hover_text("ON UPDATE CURRENT_TIMESTAMP").changed() {
                                c.on_update = match (on, parts.args.trim()) {
                                    (false, _) => String::new(),
                                    (true, "") => "CURRENT_TIMESTAMP".into(),
                                    (true, precision) => format!("CURRENT_TIMESTAMP({precision})"),
                                };
                            }
                        });
                    }
                    if has_comment {
                        row.col(|ui| {
                            see(&text(ui, &mut c.comment, "comment"));
                        });
                    }
                    row.col(|ui| {
                        ui.add_enabled_ui(generated, |ui| {
                            let shown = match (generated, c.generated_stored) {
                                (false, _) => "(none)",
                                (true, true) => "STORED",
                                (true, false) => "VIRTUAL",
                            };
                            egui::ComboBox::from_id_salt(id("virtual")).width(ui.available_width() - 8.0).selected_text(shown).show_ui(
                                ui,
                                |ui| {
                                    if ui.selectable_label(false, "(none)").clicked() {
                                        c.generated.clear();
                                    }
                                    ui.selectable_value(&mut c.generated_stored, false, "VIRTUAL");
                                    ui.selectable_value(&mut c.generated_stored, true, "STORED");
                                },
                            );
                        })
                        .response
                        .on_disabled_hover_text(tr("Type an expression first"));
                    });
                    row.col(|ui| {
                        see(&text(ui, &mut c.generated, "expression"));
                    });

                    if parts != before {
                        c.data_type = compose_type(&parts);
                    }
                    if touched || row.response().clicked() {
                        current = Some(i);
                    }
                });
            });
        });

        if let Some(i) = current {
            self.grid.current = i;
        }
        if !new_name.is_empty() {
            d.columns.push(ColumnDef {
                name: new_name,
                data_type: default_text_type(self.kind).into(),
                nullable: true,
                ..Default::default()
            });
            self.grid.current = n;
        }
        for (old, new) in renames {
            rename_column_refs(d, &old, &new);
        }
        for (name, on) in pk_toggles {
            set_pk(d, &name, on);
        }
        if let Some(i) = values_for {
            let args = parse_type(&d.columns[i].data_type).args;
            self.grid.values = Some((i, parse_enum(&args)));
        }
    }

    // -- Indexes -----------------------------------------------------------

    fn indexes_ui(&mut self, ui: &mut egui::Ui, d: &mut TableDesign) {
        let mysql = self.is_mysql();
        let kinds: Vec<IndexKind> = IndexKind::ALL
            .iter()
            .copied()
            .filter(|k| mysql || matches!(k, IndexKind::Primary | IndexKind::Unique | IndexKind::Index))
            .collect();
        let col_names: Vec<String> = d.columns.iter().map(|c| c.name.clone()).collect();
        self.sel_index = self.sel_index.min(d.indexes.len().saturating_sub(1));
        let mut sel = self.sel_index;

        egui::Panel::left(self.uid.to_string() + "ixlist").resizable(true).default_size(220.0).show(ui, |ui| {
            if ui.button(tr("➕ Add index")).clicked() {
                self.add_index(d);
                sel = self.sel_index;
            }
            ui.separator();
            for (i, ix) in d.indexes.iter().enumerate() {
                if ui.selectable_label(i == sel, format!("{}  [{}]", ix.name, ix.kind.label())).clicked() {
                    sel = i;
                }
            }
        });
        self.sel_index = sel;
        egui::CentralPanel::default().show(ui, |ui| {
            let Some(ix) = d.indexes.get_mut(sel) else {
                ui.label(RichText::new(tr("No indexes. Add one on the left.")).color(theme::muted(ui)));
                return;
            };
            let mut remove = false;
            ui.horizontal(|ui| {
                ui.label(tr("Name"));
                let before = ix.name.clone();
                ui.add(egui::TextEdit::singleline(&mut ix.name).desired_width(160.0));
                if before != ix.name && d.options.invisible.remove(&before) {
                    d.options.invisible.insert(ix.name.clone());
                }
                ui.label(tr("Kind"));
                egui::ComboBox::from_id_salt((self.uid, "ixkind")).selected_text(ix.kind.label()).show_ui(ui, |ui| {
                    for k in &kinds {
                        ui.selectable_value(&mut ix.kind, *k, k.label());
                    }
                });
                if ui.add(egui::Button::new(RichText::new(tr("🗑 Remove index")).color(theme::danger()))).clicked() {
                    remove = true;
                }
            });
            if mysql {
                ui.horizontal(|ui| {
                    ui.label(tr("Comment"));
                    ui.add(egui::TextEdit::singleline(&mut ix.comment).desired_width(300.0));
                });
                let server = self.server.session.info();
                let supported = if server.flavor == Flavor::MariaDb { server.at_least(10, 6, 0) } else { server.at_least(8, 0, 11) };
                ui.horizontal(|ui| {
                    ui.label(tr("Visibility"));
                    let mut hidden = d.options.invisible.contains(&ix.name);
                    let off = if d.options.mariadb { "IGNORED" } else { "INVISIBLE" };
                    ui.add_enabled_ui(supported && ix.kind != IndexKind::Primary, |ui| {
                        egui::ComboBox::from_id_salt((self.uid, "ixvis")).selected_text(if hidden { off } else { "VISIBLE" }).show_ui(
                            ui,
                            |ui| {
                                ui.selectable_value(&mut hidden, false, "VISIBLE");
                                ui.selectable_value(&mut hidden, true, off);
                            },
                        );
                    })
                    .response
                    .on_disabled_hover_text(tr("Needs MySQL 8.0.11 or MariaDB 10.6; primary keys are always visible"));
                    if hidden {
                        d.options.invisible.insert(ix.name.clone());
                    } else {
                        d.options.invisible.remove(&ix.name);
                    }
                });
            }
            ui.add_space(6.0);
            ui.label(RichText::new(tr("Columns")).strong());
            let mut rm_part: Option<usize> = None;
            let mut up: Option<usize> = None;
            let mut down: Option<usize> = None;
            let np = ix.parts.len();
            egui::Grid::new(self.uid.to_string() + "ixparts").striped(true).show(ui, |ui| {
                ui.label("");
                ui.label(tr("Column"));
                if mysql {
                    ui.label(tr("Prefix length"));
                }
                ui.label(tr("Descending"));
                ui.label("");
                ui.end_row();
                for (pi, p) in ix.parts.iter_mut().enumerate() {
                    ui.label(RichText::new((pi + 1).to_string()).color(theme::muted(ui)));
                    egui::ComboBox::from_id_salt((self.uid, "ixcol", pi))
                        .selected_text(if p.column.is_empty() { tr("choose…") } else { &p.column })
                        .show_ui(ui, |ui| {
                            for c in &col_names {
                                ui.selectable_value(&mut p.column, c.clone(), c);
                            }
                        });
                    if mysql {
                        let mut len = p.length.map(|l| l.to_string()).unwrap_or_default();
                        if ui.add(egui::TextEdit::singleline(&mut len).desired_width(60.0)).changed() {
                            p.length = len.trim().parse::<u32>().ok().filter(|l| *l > 0);
                        }
                    }
                    ui.checkbox(&mut p.descending, "");
                    ui.horizontal(|ui| {
                        if ui.add_enabled(pi > 0, egui::Button::new("⏶").small()).clicked() {
                            up = Some(pi);
                        }
                        if ui.add_enabled(pi + 1 < np, egui::Button::new("⏷").small()).clicked() {
                            down = Some(pi);
                        }
                        if ui.add(egui::Button::new(RichText::new("✖").color(theme::danger())).small()).clicked() {
                            rm_part = Some(pi);
                        }
                    });
                    ui.end_row();
                }
            });
            if ui.button(tr("➕ Add column")).clicked() {
                let used: HashSet<&str> = ix.parts.iter().map(|p| p.column.as_str()).collect();
                let next = col_names.iter().find(|c| !used.contains(c.as_str())).cloned().unwrap_or_default();
                ix.parts.push(IndexPart { column: next, ..Default::default() });
            }
            if let Some(i) = up {
                ix.parts.swap(i, i - 1);
            }
            if let Some(i) = down {
                ix.parts.swap(i, i + 1);
            }
            if let Some(i) = rm_part {
                ix.parts.remove(i);
            }
            if remove {
                d.indexes.remove(sel);
                self.sel_index = sel.saturating_sub(1);
            }
        });
    }

    // -- Foreign keys ------------------------------------------------------

    fn fks_ui(&mut self, ui: &mut egui::Ui, d: &mut TableDesign, ctx: &egui::Context) {
        let own_cols: Vec<String> = d.columns.iter().map(|c| c.name.clone()).collect();
        let own_name = d.name.clone();
        self.sel_fk = self.sel_fk.min(d.foreign_keys.len().saturating_sub(1));
        let mut sel = self.sel_fk;
        let current_db = self.database.clone();

        if self.is_mysql() && !engine_has_foreign_keys(&d.engine) {
            ui.colored_label(
                theme::warning(),
                tr!(
                    "The {engine} engine does not enforce foreign keys: the server ignores them. Change the engine to InnoDB.",
                    engine = d.engine
                ),
            );
        }
        egui::Panel::left(self.uid.to_string() + "fklist").resizable(true).default_size(220.0).show(ui, |ui| {
            if ui.button(tr("➕ Add foreign key")).clicked() {
                self.add_foreign_key(d);
                sel = self.sel_fk;
            }
            ui.separator();
            for (i, f) in d.foreign_keys.iter().enumerate() {
                if ui.selectable_label(i == sel, &f.name).clicked() {
                    sel = i;
                }
            }
        });
        self.sel_fk = sel;
        egui::CentralPanel::default().show(ui, |ui| {
            let Some(f) = d.foreign_keys.get_mut(sel) else {
                ui.label(RichText::new(tr("No foreign keys. Add one on the left.")).color(theme::muted(ui)));
                return;
            };
            let mut remove = false;
            let before = f.clone();
            let mut schema = if f.ref_schema.is_empty() { current_db.clone() } else { f.ref_schema.clone() };
            let mut tables = Vec::new();
            let width = 260.0;
            egui::Grid::new((self.uid, "fkhead")).num_columns(3).spacing([12.0, 6.0]).show(ui, |ui| {
                ui.label(tr("Name"));
                ui.add(egui::TextEdit::singleline(&mut f.name).desired_width(width));
                if ui.add(egui::Button::new(RichText::new(tr("🗑 Remove key")).color(theme::danger()))).clicked() {
                    remove = true;
                }
                ui.end_row();

                ui.label(tr("Referenced database"));
                let mut chosen = schema.clone();
                egui::ComboBox::from_id_salt((self.uid, "fkschema")).width(width).selected_text(&chosen).truncate().show_ui(ui, |ui| {
                    let mut dbs = self.databases.clone();
                    if !dbs.contains(&current_db) {
                        dbs.push(current_db.clone());
                    }
                    for db in dbs {
                        ui.selectable_value(&mut chosen, db.clone(), db);
                    }
                });
                if chosen != schema {
                    f.ref_schema = if chosen == current_db { String::new() } else { chosen.clone() };
                    f.ref_table.clear();
                    schema = chosen;
                }
                ui.end_row();

                self.ensure_tables(ctx, &schema);
                tables = self.ref_tables.get(&schema).cloned().unwrap_or_default();
                if schema == current_db && !own_name.is_empty() && !tables.contains(&own_name) {
                    tables.push(own_name.clone());
                }
                ui.label(tr("Referenced table"));
                egui::ComboBox::from_id_salt((self.uid, "fktable"))
                    .width(width)
                    .truncate()
                    .selected_text(if f.ref_table.is_empty() { tr("choose…") } else { &f.ref_table })
                    .show_ui(ui, |ui| {
                        for t in &tables {
                            ui.selectable_value(&mut f.ref_table, t.clone(), t);
                        }
                    });
                if !self.ref_tables.contains_key(&schema) {
                    ui.spinner();
                }
                ui.end_row();
            });
            if (&before.ref_schema, &before.ref_table) != (&f.ref_schema, &f.ref_table) {
                f.ref_columns.iter_mut().for_each(String::clear);
            }
            let self_ref = schema == current_db && f.ref_table == own_name;
            let ref_cols: Vec<String> = if self_ref {
                own_cols.clone()
            } else {
                self.ensure_cols(ctx, &schema, &f.ref_table);
                self.ref_cols.get(&(schema.clone(), f.ref_table.clone())).cloned().unwrap_or_default()
            };

            ui.add_space(6.0);
            ui.label(RichText::new(tr("Column mapping")).strong());
            let n = f.columns.len().max(f.ref_columns.len());
            f.columns.resize(n, String::new());
            f.ref_columns.resize(n, String::new());
            let mut rm: Option<usize> = None;
            let pick = |ui: &mut egui::Ui, id: (Uuid, &str, usize), value: &mut String, all: &[String], used: &[String]| {
                let shown = if value.is_empty() { tr("choose…") } else { value.as_str() }.to_string();
                egui::ComboBox::from_id_salt(id).width(190.0).truncate().selected_text(shown).show_ui(ui, |ui| {
                    // A column can take part once.
                    for c in all.iter().filter(|c| *c == value || !used.contains(c)).cloned().collect::<Vec<_>>() {
                        ui.selectable_value(value, c.clone(), c);
                    }
                });
            };
            egui::Grid::new(self.uid.to_string() + "fkcols").spacing([12.0, 6.0]).show(ui, |ui| {
                ui.label(tr!("Column of {own_name}", own_name = own_name));
                ui.label(if f.ref_table.is_empty() {
                    tr("Referenced column").to_string()
                } else {
                    tr!("Column of {ref_table}", ref_table = f.ref_table)
                });
                ui.label("");
                ui.end_row();
                for i in 0..n {
                    let (used, ref_used) = (f.columns.clone(), f.ref_columns.clone());
                    pick(ui, (self.uid, "fklocal", i), &mut f.columns[i], &own_cols, &used);
                    pick(ui, (self.uid, "fkref", i), &mut f.ref_columns[i], &ref_cols, &ref_used);
                    if ui.add_enabled(n > 1, egui::Button::new("✖").small()).clicked() {
                        rm = Some(i);
                    }
                    ui.end_row();
                }
            });
            if ui.button(tr("➕ Add column pair")).clicked() {
                f.columns.push(String::new());
                f.ref_columns.push(String::new());
            }
            if let Some(i) = rm {
                f.columns.remove(i);
                f.ref_columns.remove(i);
            }
            ui.add_space(6.0);
            egui::Grid::new((self.uid, "fkacts")).num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
                for (label, val, salt) in [
                    (tr("When a referenced row is deleted"), &mut f.on_delete, "ondel"),
                    (tr("When its key is changed"), &mut f.on_update, "onupd"),
                ] {
                    ui.label(label).on_hover_text(if salt == "ondel" { "ON DELETE" } else { "ON UPDATE" });
                    egui::ComboBox::from_id_salt((self.uid, salt))
                        .width(160.0)
                        .selected_text(if val.is_empty() { "(default)" } else { val.as_str() })
                        .show_ui(ui, |ui| {
                            ui.selectable_value(val, String::new(), "(default)");
                            for a in FK_ACTIONS {
                                ui.selectable_value(val, a.to_string(), a);
                            }
                        });
                    ui.end_row();
                }
            });
            if let Some(p) = fk_problem(f).filter(|_| !self.baseline.foreign_keys.contains(f)) {
                ui.add_space(8.0);
                ui.colored_label(theme::warning(), p);
            }
            if remove {
                d.foreign_keys.remove(sel);
                self.sel_fk = sel.saturating_sub(1);
            }
        });
    }

    // -- Checks ------------------------------------------------------------

    fn checks_ui(&mut self, ui: &mut egui::Ui, d: &mut TableDesign) {
        if ui.button(tr("➕ Add check")).clicked() {
            add_check(d);
        }
        ui.add_space(4.0);
        let mut rm: Option<usize> = None;
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            egui::Grid::new(self.uid.to_string() + "checks").striped(true).show(ui, |ui| {
                ui.label(RichText::new(tr("Name")).strong());
                ui.label(RichText::new(tr("Expression")).strong());
                ui.label("");
                ui.end_row();
                for (i, c) in d.checks.iter_mut().enumerate() {
                    ui.add(egui::TextEdit::singleline(&mut c.name).desired_width(160.0));
                    ui.add(egui::TextEdit::singleline(&mut c.clause).desired_width(420.0).hint_text(tr("e.g. price > 0")));
                    if ui.add(egui::Button::new(RichText::new("🗑").color(theme::danger())).small()).clicked() {
                        rm = Some(i);
                    }
                    ui.end_row();
                }
            });
        });
        if let Some(i) = rm {
            d.checks.remove(i);
        }
    }

    // -- Header and advanced options ---------------------------------------

    /// Table name, database, engine, character set and collation.
    fn header_ui(&mut self, ui: &mut egui::Ui, d: &mut TableDesign) {
        let mysql = self.is_mysql();
        let width = 240.0;
        egui::Grid::new((self.uid, "head")).num_columns(4).spacing([12.0, 6.0]).show(ui, |ui| {
            ui.label(tr("Table Name"));
            ui.add(egui::TextEdit::singleline(&mut d.name).desired_width(width));
            if mysql {
                ui.label(tr("Engine"));
                egui::ComboBox::from_id_salt((self.uid, "engine"))
                    .width(width)
                    .selected_text(if d.engine.is_empty() { tr("(server default)") } else { &d.engine })
                    .show_ui(ui, |ui| {
                        for e in &self.mysql_meta.engines {
                            ui.selectable_value(&mut d.engine, e.clone(), e);
                        }
                    });
            }
            ui.end_row();

            let charset = self.mysql_meta.collations.iter().find(|(c, _)| *c == d.collation).map(|(_, cs)| cs.clone()).unwrap_or_default();
            ui.label(tr("Database"));
            // An existing table stays in its database.
            ui.add_enabled_ui(self.table.is_none(), |ui| {
                egui::ComboBox::from_id_salt((self.uid, "database")).width(width).selected_text(&self.database).show_ui(ui, |ui| {
                    for db in &self.databases {
                        ui.selectable_value(&mut self.database, db.clone(), db);
                    }
                });
            });
            if mysql {
                ui.label(tr("Character Set"));
                egui::ComboBox::from_id_salt((self.uid, "charset"))
                    .width(width)
                    .selected_text(if charset.is_empty() { tr("(database default)") } else { &charset })
                    .show_ui(ui, |ui| {
                        for (cs, default) in &self.mysql_meta.charsets {
                            if ui.selectable_label(*cs == charset, cs).clicked() {
                                d.collation = default.clone();
                            }
                        }
                    });
                ui.end_row();
                ui.label("");
                ui.label("");
                ui.label(tr("Collation"));
                egui::ComboBox::from_id_salt((self.uid, "collation"))
                    .width(width)
                    .selected_text(if d.collation.is_empty() { tr("(database default)") } else { &d.collation })
                    .show_ui(ui, |ui| {
                        if self.original.is_none() {
                            ui.selectable_value(&mut d.collation, String::new(), tr("(database default)"));
                        }
                        for (coll, cs) in &self.mysql_meta.collations {
                            if charset.is_empty() || *cs == charset {
                                ui.selectable_value(&mut d.collation, coll.clone(), coll);
                            }
                        }
                    });
            }
            ui.end_row();
        });
    }

    fn advanced_ui(&mut self, ui: &mut egui::Ui, d: &mut TableDesign) {
        let mysql = self.is_mysql();
        let has_comment = matches!(self.kind, EngineKind::MySql | EngineKind::Postgres | EngineKind::Oracle);
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            egui::Grid::new((self.uid, "advanced")).num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
                if has_comment {
                    ui.label(tr("Comment"));
                    ui.add(egui::TextEdit::multiline(&mut d.comment).desired_rows(2).desired_width(360.0));
                    ui.end_row();
                }
                if !mysql {
                    return;
                }
                let o = &mut d.options;
                for (label, value) in [
                    (tr("Auto increment"), &mut o.auto_increment),
                    (tr("Average row length"), &mut o.avg_row_length),
                    (tr("Maximum rows"), &mut o.max_rows),
                    (tr("Minimum rows"), &mut o.min_rows),
                ] {
                    ui.label(label);
                    if ui.add(egui::TextEdit::singleline(value).desired_width(160.0)).changed() {
                        value.retain(|c| c.is_ascii_digit());
                    }
                    ui.end_row();
                }
                ui.label(tr("Row format"));
                egui::ComboBox::from_id_salt((self.uid, "rowformat"))
                    .width(160.0)
                    .selected_text(if o.row_format.is_empty() { "DEFAULT" } else { &o.row_format })
                    .show_ui(ui, |ui| {
                        for f in ROW_FORMATS {
                            if ui.selectable_label(o.row_format == f, f).clicked() {
                                o.row_format = f.to_string();
                            }
                        }
                    });
                ui.end_row();
                ui.label(tr("Checksum"));
                ui.checkbox(&mut o.checksum, tr("Maintain a live checksum"));
                ui.end_row();
                ui.label(tr("Delay key write"));
                ui.checkbox(&mut o.delay_key_write, tr("Write keys when the table is closed (MyISAM, Aria)"));
                ui.end_row();
            });
            if !mysql {
                ui.add_space(8.0);
                ui.label(
                    RichText::new(tr!(
                        "The advanced table options are specific to MySQL and MariaDB; {kind} has none.",
                        kind = self.kind.label()
                    ))
                    .color(theme::muted(ui)),
                );
            }
        });
    }

    fn preview_ui(&mut self, ui: &mut egui::Ui, app: &AppCtx) {
        let text = match &self.preview {
            Some(Ok(s)) if !s.is_empty() => s.iter().map(|x| format!("{x};")).collect::<Vec<_>>().join("\n\n"),
            _ => String::new(),
        };
        ui.horizontal(|ui| {
            if ui.add_enabled(!text.is_empty(), egui::Button::new(tr("Copy"))).clicked() {
                ui.ctx().copy_text(text.clone());
            }
            if self.preview_task.is_running() {
                ui.spinner();
            }
        });
        egui::ScrollArea::both().auto_shrink([false, false]).show(ui, |ui| match &self.preview {
            None => {
                ui.label(RichText::new(tr("Calculating…")).color(theme::muted(ui)));
            }
            Some(Err(e)) => {
                ui.colored_label(theme::danger(), e);
            }
            Some(Ok(_)) if text.is_empty() => {
                ui.label(RichText::new(tr("No changes")).color(theme::muted(ui)));
            }
            Some(Ok(_)) => {
                let font = egui::FontId::monospace(app.settings.font_size);
                let job = crate::widgets::highlight::layout(&text, font, &theme::syntax(app.dark));
                ui.add(egui::Label::new(job).selectable(true));
            }
        });
    }

    // -- Keyboard and saving -------------------------------------------------

    fn can_save(&self) -> bool {
        !self.server.session.profile().read_only
            && !self.save_task.is_running()
            && self.design.as_ref().is_some_and(|d| *d != self.baseline)
    }

    fn revert(&mut self) {
        self.design = Some(self.baseline.clone());
        self.grid = ColumnGrid { hide_language: self.grid.hide_language, ..Default::default() };
        self.sel_index = 0;
        self.sel_fk = 0;
        self.save_error = None;
    }

    /// Alt+Ins / Del / Up / Down act on the rows of the current page.
    fn keys(&mut self, ctx: &egui::Context, d: &mut TableDesign) {
        use egui::{Key, Modifiers};
        let [insert, delete, up, down] =
            ctx.input_mut(|i| [Key::Insert, Key::Delete, Key::ArrowUp, Key::ArrowDown].map(|k| i.consume_key(Modifiers::ALT, k)));
        match self.page {
            Page::Columns => {
                if insert {
                    self.add_column(d, self.grid.current);
                }
                if delete && !d.columns.is_empty() {
                    self.delete_columns(d);
                }
                if up || down {
                    self.move_column(d, down);
                }
            }
            Page::Indexes => {
                if insert {
                    self.add_index(d);
                }
                if delete && self.sel_index < d.indexes.len() {
                    d.indexes.remove(self.sel_index);
                    self.sel_index = self.sel_index.saturating_sub(1);
                }
            }
            Page::ForeignKeys => {
                if insert {
                    self.add_foreign_key(d);
                }
                if delete && self.sel_fk < d.foreign_keys.len() {
                    d.foreign_keys.remove(self.sel_fk);
                    self.sel_fk = self.sel_fk.saturating_sub(1);
                }
            }
            Page::Checks => {
                if insert {
                    add_check(d);
                }
            }
            Page::Advanced | Page::Preview => {}
        }
    }

    /// A new column, index or foreign key, by the current page.
    fn add_row(&mut self) {
        let Some(mut d) = self.design.take() else { return };
        match self.page {
            Page::Indexes => self.add_index(&mut d),
            Page::ForeignKeys => self.add_foreign_key(&mut d),
            _ => self.add_column(&mut d, usize::MAX),
        }
        self.design = Some(d);
    }

    fn add_index(&mut self, d: &mut TableDesign) {
        let name = unique_name(d.indexes.iter().map(|i| i.name.clone()), "idx");
        let parts = d.columns.first().map(|c| IndexPart { column: c.name.clone(), ..Default::default() }).into_iter().collect();
        d.indexes.push(IndexDef { name, kind: IndexKind::Index, parts, ..Default::default() });
        self.sel_index = d.indexes.len() - 1;
    }

    fn add_foreign_key(&mut self, d: &mut TableDesign) {
        let name = unique_name(d.foreign_keys.iter().map(|f| f.name.clone()), &format!("fk_{}", d.name));
        d.foreign_keys.push(ForeignKeyDef {
            name,
            columns: vec![d.columns.first().map(|c| c.name.clone()).unwrap_or_default()],
            ref_columns: vec![String::new()],
            on_delete: "RESTRICT".into(),
            on_update: "RESTRICT".into(),
            ..Default::default()
        });
        self.sel_fk = d.foreign_keys.len() - 1;
    }
}

fn add_check(d: &mut TableDesign) {
    let name = unique_name(d.checks.iter().map(|c| c.name.clone()), "chk");
    d.checks.push(CheckDef { name, clause: String::new(), original_name: None });
}

impl TabView for DesignerTab {
    fn title(&self) -> String {
        let star = if self.dirty() { "*" } else { "" };
        match &self.table {
            Some(t) => format!("{t}{star}"),
            None => tr!("New table{star}", star = star),
        }
    }
    fn tip(&self) -> String {
        tr!("Table designer: {database}.{unwrap_or}", database = self.database, unwrap_or = self.table.as_deref().unwrap_or("(new)"))
    }
    fn icon(&self) -> crate::icons::Icon {
        crate::icons::Icon::TableEdit
    }
    fn server(&self) -> Option<Uuid> {
        Some(self.server.id)
    }
    fn dirty(&self) -> bool {
        self.design.as_ref().is_some_and(|d| *d != self.baseline)
    }
    fn start(&self) -> (usize, bool) {
        (PAGES.iter().position(|p| p.0 == self.page).unwrap_or(0), self.add_on_load)
    }
    fn show_start(&mut self, (page, add): (usize, bool)) {
        self.page = PAGES[page].0;
        if !add {
        } else if self.design.is_some() {
            self.add_row();
        } else {
            self.add_on_load = true;
        }
    }
    fn key(&self) -> Option<String> {
        Some(format!("design:{}:{}:{}", self.server.id, self.database, self.table.clone().unwrap_or_else(|| format!("new-{}", self.uid))))
    }

    fn command(&mut self, cmd: &Cmd, _ctx: &mut AppCtx, egui: &egui::Context) -> bool {
        match cmd {
            // Alt+S / Ctrl+S
            Cmd::Save => {
                if self.can_save() {
                    self.save(egui);
                }
            }
            // Alt+1…6 pick a page.
            Cmd::LowerTab(n) => match PAGES.get(n.wrapping_sub(1)) {
                Some((p, _)) => self.page = *p,
                None => return false,
            },
            _ => return false,
        }
        true
    }

    fn ui(&mut self, ui: &mut egui::Ui, app: &mut AppCtx) {
        let ectx = ui.ctx().clone();
        if !self.server.session.capabilities().table_designer {
            ui.add_space(20.0);
            ui.label(tr!("The table designer is not supported on {kind}.", kind = self.kind.label()));
            return;
        }
        if self.design.is_none() && !self.load_task.is_running() && self.load_error.is_none() && !self.save_task.is_running() {
            self.start_load(&ectx);
            self.start_meta(&ectx);
        }
        self.poll_tasks(&ectx, app);

        if let Some(e) = self.load_error.clone() {
            ui.colored_label(theme::danger(), e);
            if ui.button(tr("Retry")).clicked() {
                self.load_error = None;
            }
            return;
        }
        // Alt+R
        if ectx.input_mut(|i| i.consume_key(egui::Modifiers::ALT, egui::Key::R)) && self.dirty() {
            self.revert();
        }
        let Some(mut d) = self.design.take() else {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(tr("Loading design…"));
            });
            return;
        };
        let read_only = self.server.session.profile().read_only;
        self.keys(&ectx, &mut d);

        self.header_ui(ui, &mut d);
        ui.add_space(4.0);
        let labels: Vec<StripTab> = PAGES
            .iter()
            .enumerate()
            .map(|(i, (p, name))| {
                let count = match p {
                    Page::Columns => Some(d.columns.len()),
                    Page::Indexes => Some(d.indexes.len()),
                    Page::ForeignKeys => Some(d.foreign_keys.len()),
                    Page::Checks => Some(d.checks.len()),
                    _ => None,
                };
                let count = count.map(|c| format!(" ({c})")).unwrap_or_default();
                StripTab { icon: None, label: format!("{} {}{count}", i + 1, tr(name)), tip: String::new(), closable: false, color: None }
            })
            .collect();
        let active = PAGES.iter().position(|p| p.0 == self.page).unwrap_or(0);
        let strip_id = egui::Id::unique((self.uid, "pages"));
        if let Some(StripEvent::Select(i)) = strip(ui, strip_id, &labels, active, false, theme::strip(app.dark), &mut |_, _| {}) {
            self.page = PAGES[i].0;
        }

        let (mut save, mut revert) = (false, false);
        let dirty = d != self.baseline;
        // A new or changed foreign key that the server would refuse.
        let problem = d
            .foreign_keys
            .iter()
            .filter(|f| !self.baseline.foreign_keys.contains(f))
            .find_map(|f| fk_problem(f).map(|p| tr!("Foreign key {name}: {p}", name = f.name, p = p)));
        egui::Panel::bottom((self.uid, "buttons")).show(ui, |ui| {
            if let Some(e) = &self.save_error {
                ui.colored_label(theme::danger(), e);
            }
            ui.horizontal(|ui| {
                if read_only {
                    ui.label(RichText::new(tr("Read-only connection: saving is disabled")).color(theme::warning()));
                } else if dirty {
                    ui.label(RichText::new(tr("⏺ Unsaved changes")).color(theme::warning()));
                }
                if let Some(p) = &problem {
                    ui.add(egui::Label::new(RichText::new(p).color(theme::danger())).truncate());
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let size = egui::vec2(80.0, 24.0);
                    let saving = self.save_task.is_running();
                    revert = ui
                        .add_enabled(dirty && !saving, egui::Button::new(tr("Revert")).min_size(size))
                        .on_hover_text(crate::icons::keys("Alt+R"))
                        .clicked();
                    let can = dirty && !read_only && !saving && problem.is_none();
                    save = ui
                        .add_enabled(can, egui::Button::new(tr("Save")).min_size(size))
                        .on_hover_text(crate::icons::keys("Alt+S"))
                        .on_disabled_hover_text(problem.as_deref().unwrap_or(tr("Nothing to save")))
                        .clicked();
                    if saving {
                        ui.spinner();
                    }
                });
            });
        });

        egui::CentralPanel::default().show(ui, |ui| match self.page {
            Page::Columns => self.columns_ui(ui, &mut d),
            Page::Indexes => self.indexes_ui(ui, &mut d),
            Page::ForeignKeys => self.fks_ui(ui, &mut d, &ectx),
            Page::Checks => self.checks_ui(ui, &mut d),
            Page::Advanced => self.advanced_ui(ui, &mut d),
            Page::Preview => self.preview_ui(ui, app),
        });
        self.drop_question(&ectx, &mut d);
        self.values_editor(&ectx, &mut d);

        self.design = Some(d);
        if save {
            self.save(&ectx);
        }
        if revert {
            self.revert();
        }
        self.update_preview(&ectx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn type_round_trip() {
        let p = parse_type("int(10) unsigned zerofill");
        assert_eq!(p.base, "int");
        assert_eq!(p.args, "10");
        assert!(p.unsigned && p.zerofill);
        assert_eq!(compose_type(&p), "int(10) unsigned zerofill");

        let p = parse_type("varchar(255)");
        assert_eq!((p.base.as_str(), p.args.as_str()), ("varchar", "255"));
        assert_eq!(compose_type(&p), "varchar(255)");

        let p = parse_type("int unsigned");
        assert_eq!(p.base, "int");
        assert!(p.unsigned);
        assert_eq!(compose_type(&p), "int unsigned");

        let p = parse_type("enum('a','b)c')");
        assert_eq!(p.base, "enum");
        assert_eq!(p.args, "'a','b)c'");

        let p = parse_type("timestamp(3) with time zone");
        assert_eq!(p.extra, "with time zone");
        assert_eq!(compose_type(&p), "timestamp(3) with time zone");

        let p = parse_type("double precision");
        assert_eq!(p.base, "double precision");
    }

    fn design() -> TableDesign {
        let mut d = TableDesign {
            name: "t".into(),
            columns: vec![
                ColumnDef { name: "id".into(), data_type: "int".into(), ..Default::default() },
                ColumnDef { name: "owner".into(), data_type: "int".into(), nullable: true, ..Default::default() },
            ],
            ..Default::default()
        };
        d.foreign_keys.push(ForeignKeyDef {
            name: "fk".into(),
            columns: vec!["owner".into()],
            ref_table: "u".into(),
            ref_columns: vec!["id".into()],
            ..Default::default()
        });
        d
    }

    #[test]
    fn primary_key_toggle() {
        let mut d = design();
        set_pk(&mut d, "id", true);
        assert!(is_pk(&d, "id"));
        assert!(!d.columns[0].nullable);
        set_pk(&mut d, "owner", true);
        assert_eq!(d.indexes[0].parts.len(), 2);
        set_pk(&mut d, "id", false);
        set_pk(&mut d, "owner", false);
        assert!(d.indexes.is_empty());
    }

    #[test]
    fn rename_and_remove_propagate() {
        let mut d = design();
        set_pk(&mut d, "owner", true);
        rename_column_refs(&mut d, "owner", "owner_id");
        assert_eq!(d.foreign_keys[0].columns, vec!["owner_id"]);
        assert!(is_pk(&d, "owner_id"));
        remove_column_refs(&mut d, "owner_id");
        assert!(d.indexes.is_empty());
        assert!(d.foreign_keys.is_empty());
    }

    #[test]
    fn new_design_has_pk() {
        let d = new_design(EngineKind::MySql);
        assert_eq!(d.engine, "InnoDB");
        assert!(is_pk(&d, "id"));
    }

    #[test]
    fn default_cell_round_trips() {
        for d in [
            DefaultValue::None,
            DefaultValue::Null,
            DefaultValue::Literal(String::new()),
            DefaultValue::Literal("NULL".into()),
            DefaultValue::Literal("a b".into()),
            DefaultValue::Literal("now()".into()),
            DefaultValue::Expression("CURRENT_TIMESTAMP(3)".into()),
            DefaultValue::Expression("uuid()".into()),
            DefaultValue::Expression("(1 + 1)".into()),
        ] {
            assert_eq!(parse_default_text(&default_text(&d)), d, "{d:?}");
        }
    }

    #[test]
    fn enum_values_round_trip() {
        let v = vec!["a".to_string(), "it's".to_string(), "b,c".to_string()];
        assert_eq!(parse_enum(&compose_enum(&v)), v);
        assert_eq!(compose_enum(&v), "'a','it''s','b,c'");
    }

    #[test]
    fn types_follow_the_server_version() {
        let server = |v: &str| {
            let (flavor, major, minor, patch) = ServerInfo::parse_version(v);
            ServerInfo { version: v.into(), flavor, major, minor, patch, tls: false, current_user: String::new() }
        };
        let old = data_types(EngineKind::MySql, &server("10.4.2-MariaDB"));
        assert!(old.contains(&"json") && !old.contains(&"uuid"));
        let new = data_types(EngineKind::MySql, &server("11.8.1-MariaDB"));
        assert!(["uuid", "inet4", "inet6", "vector"].iter().all(|t| new.contains(t)));
        assert!(!data_types(EngineKind::MySql, &server("8.4.0")).contains(&"uuid"));
    }

    #[test]
    fn column_users_lists_indexes_and_keys() {
        let mut d = design();
        set_pk(&mut d, "owner", true);
        assert_eq!(column_users(&d, &["owner".into()]), ["index PRIMARY", "foreign key fk"]);
        assert!(column_users(&d, &["id".into()]).is_empty());
    }

    #[test]
    fn foreign_key_problems() {
        let mut f = ForeignKeyDef { name: "fk".into(), columns: vec!["a".into()], ref_columns: vec!["id".into()], ..Default::default() };
        assert!(fk_problem(&f).unwrap().contains("referenced table"));
        f.ref_table = "t".into();
        assert_eq!(fk_problem(&f), None);
        f.columns.push("b".into());
        f.ref_columns.push(String::new());
        assert!(fk_problem(&f).unwrap().contains("both columns"));
        // The pair from a user's screenshot: the same referenced column twice.
        f.ref_columns[1] = "id".into();
        assert!(fk_problem(&f).unwrap().contains("only once"));
        f.ref_columns[1] = "id2".into();
        assert_eq!(fk_problem(&f), None);
    }

    #[test]
    fn unique_names() {
        assert_eq!(unique_name(["a".to_string()].into_iter(), "a"), "a_2");
        assert_eq!(unique_name(std::iter::empty(), "a"), "a");
    }
}
