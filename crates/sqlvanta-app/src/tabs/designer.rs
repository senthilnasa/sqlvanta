//! Visual table designer: columns, indexes, foreign keys, checks and options.

use std::collections::{HashMap, HashSet};

use egui::RichText;
use sqlvanta_core::db::ddl::{CheckDef, ColumnDef, DefaultValue, ForeignKeyDef, IndexDef, IndexKind, IndexPart, TableDesign, FK_ACTIONS};
use sqlvanta_core::db::meta;
use sqlvanta_core::profile::EngineKind;
use uuid::Uuid;

use super::{Action, AppCtx, ServerHandle, TabView};
use crate::runtime::{self, Task};
use crate::theme;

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

fn common_types(kind: EngineKind) -> &'static [&'static str] {
    match kind {
        EngineKind::MySql => &[
            "tinyint",
            "smallint",
            "mediumint",
            "int",
            "bigint",
            "decimal",
            "float",
            "double",
            "bit",
            "boolean",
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
            "date",
            "time",
            "datetime",
            "timestamp",
            "year",
            "enum",
            "set",
            "json",
            "uuid",
            "geometry",
            "point",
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
    }
}

fn default_text_type(kind: EngineKind) -> &'static str {
    match kind {
        EngineKind::Sqlite => "text",
        _ => "varchar(255)",
    }
}

fn default_int_type(kind: EngineKind) -> &'static str {
    match kind {
        EngineKind::Sqlite => "integer",
        EngineKind::Postgres => "integer",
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
    Options,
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
    sel_index: usize,
    sel_fk: usize,

    meta_task: Task<Result<MysqlMeta, String>>,
    mysql_meta: MysqlMeta,
    dbs_task: Task<Result<Vec<String>, String>>,
    databases: Vec<String>,
    ref_tasks: Vec<Task<Result<RefMsg, String>>>,
    ref_tables: HashMap<String, Vec<String>>,
    ref_cols: HashMap<(String, String), Vec<String>>,
    requested: HashSet<String>,

    show_preview: bool,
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
            sel_index: 0,
            sel_fk: 0,
            meta_task: Task::idle(),
            mysql_meta: MysqlMeta::default(),
            dbs_task: Task::idle(),
            databases: Vec::new(),
            ref_tasks: Vec::new(),
            ref_tables: HashMap::new(),
            ref_cols: HashMap::new(),
            requested: HashSet::new(),
            show_preview: false,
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
                let d = new_design(self.kind);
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
                        "No changes to apply".to_string()
                    } else {
                        format!("Table “{}” saved", self.save_name)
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
        if !self.show_preview || self.preview_task.is_running() {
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

    fn columns_ui(&mut self, ui: &mut egui::Ui, d: &mut TableDesign) {
        let kind = self.kind;
        let mysql = self.is_mysql();
        let has_comment = matches!(kind, EngineKind::MySql | EngineKind::Postgres);
        let types = common_types(kind);

        ui.horizontal(|ui| {
            if ui.button("➕ Add column").clicked() {
                let name = unique_name(d.columns.iter().map(|c| c.name.clone()), "column");
                d.columns.push(ColumnDef { name, data_type: default_text_type(kind).into(), nullable: true, ..Default::default() });
            }
            ui.label(RichText::new("Changing a column name keeps indexes and keys pointing at it.").color(theme::muted(ui)).small());
        });
        ui.add_space(4.0);

        let mut remove: Option<usize> = None;
        let mut up: Option<usize> = None;
        let mut down: Option<usize> = None;
        let mut dup: Option<usize> = None;
        let mut renames: Vec<(String, String)> = Vec::new();
        let mut pk_toggles: Vec<(String, bool)> = Vec::new();
        let n = d.columns.len();

        egui::ScrollArea::both().auto_shrink([false, false]).show(ui, |ui| {
            egui::Grid::new(self.uid.to_string() + "cols").striped(true).spacing([8.0, 4.0]).show(ui, |ui| {
                for h in ["#", "PK", "Name", "Type", "Length / values"] {
                    ui.label(RichText::new(h).strong());
                }
                ui.label(RichText::new("Null").strong());
                ui.label(RichText::new("Default").strong());
                ui.label(RichText::new("AI").strong());
                if mysql {
                    ui.label(RichText::new("Unsigned").strong());
                    ui.label(RichText::new("Zerofill").strong());
                }
                if has_comment {
                    ui.label(RichText::new("Comment").strong());
                }
                ui.label(RichText::new("Generated as").strong());
                ui.label("");
                ui.end_row();

                for i in 0..n {
                    let pk_now = is_pk(d, &d.columns[i].name);
                    let c = &mut d.columns[i];
                    ui.label(RichText::new((i + 1).to_string()).color(theme::muted(ui)));
                    let mut pk = pk_now;
                    if ui.checkbox(&mut pk, "").changed() {
                        pk_toggles.push((c.name.clone(), pk));
                    }
                    let old_name = c.name.clone();
                    if ui.add(egui::TextEdit::singleline(&mut c.name).desired_width(130.0)).changed() {
                        renames.push((old_name, c.name.clone()));
                    }
                    // Type: free text with a list of common types.
                    let mut parts = parse_type(&c.data_type);
                    let before = parts.clone();
                    ui.horizontal(|ui| {
                        ui.add(egui::TextEdit::singleline(&mut parts.base).desired_width(100.0));
                        ui.menu_button("⏷", |ui| {
                            egui::ScrollArea::vertical().max_height(300.0).show(ui, |ui| {
                                for t in types {
                                    if ui.selectable_label(parts.base.eq_ignore_ascii_case(t), *t).clicked() {
                                        parts.base = (*t).to_string();
                                        ui.close();
                                    }
                                }
                            });
                        });
                    });
                    ui.add(egui::TextEdit::singleline(&mut parts.args).desired_width(80.0));
                    if parts != before {
                        c.data_type = compose_type(&parts);
                    }
                    ui.checkbox(&mut c.nullable, "");
                    // Default.
                    ui.horizontal(|ui| {
                        let generated = !c.generated.trim().is_empty();
                        ui.add_enabled_ui(!generated, |ui| {
                            let cur = match &c.default {
                                DefaultValue::None => 0,
                                DefaultValue::Null => 1,
                                DefaultValue::Literal(_) => 2,
                                DefaultValue::Expression(_) => 3,
                            };
                            let mut sel = cur;
                            egui::ComboBox::from_id_salt((self.uid, "def", i))
                                .width(90.0)
                                .selected_text(["none", "NULL", "literal", "expression"][cur])
                                .show_ui(ui, |ui| {
                                    for (k, l) in ["none", "NULL", "literal", "expression"].iter().enumerate() {
                                        ui.selectable_value(&mut sel, k, *l);
                                    }
                                });
                            if sel != cur {
                                let text = match &c.default {
                                    DefaultValue::Literal(s) | DefaultValue::Expression(s) => s.clone(),
                                    _ => String::new(),
                                };
                                c.default = match sel {
                                    0 => DefaultValue::None,
                                    1 => DefaultValue::Null,
                                    2 => DefaultValue::Literal(text),
                                    _ => DefaultValue::Expression(text),
                                };
                            }
                            match &mut c.default {
                                DefaultValue::Literal(s) | DefaultValue::Expression(s) => {
                                    ui.add(egui::TextEdit::singleline(s).desired_width(110.0));
                                }
                                _ => {}
                            }
                        });
                    });
                    ui.checkbox(&mut c.auto_increment, "");
                    if mysql {
                        let mut p = parse_type(&c.data_type);
                        let (mut u, mut z) = (p.unsigned, p.zerofill);
                        let uc = ui.checkbox(&mut u, "").changed();
                        let zc = ui.checkbox(&mut z, "").changed();
                        if uc || zc {
                            p.unsigned = u;
                            p.zerofill = z;
                            c.data_type = compose_type(&p);
                        }
                    }
                    if has_comment {
                        ui.add(egui::TextEdit::singleline(&mut c.comment).desired_width(140.0));
                    }
                    ui.horizontal(|ui| {
                        ui.add(egui::TextEdit::singleline(&mut c.generated).desired_width(120.0).hint_text("expression"));
                        if !c.generated.trim().is_empty() {
                            ui.checkbox(&mut c.generated_stored, "stored");
                        }
                    });
                    ui.horizontal(|ui| {
                        if ui.add_enabled(i > 0, egui::Button::new("⏶").small()).on_hover_text("Move up").clicked() {
                            up = Some(i);
                        }
                        if ui.add_enabled(i + 1 < n, egui::Button::new("⏷").small()).on_hover_text("Move down").clicked() {
                            down = Some(i);
                        }
                        if ui.add(egui::Button::new("⎘").small()).on_hover_text("Duplicate").clicked() {
                            dup = Some(i);
                        }
                        if ui.add(egui::Button::new(RichText::new("🗑").color(theme::DANGER)).small()).on_hover_text("Remove").clicked() {
                            remove = Some(i);
                        }
                    });
                    ui.end_row();
                }
            });
        });

        for (old, new) in renames {
            rename_column_refs(d, &old, &new);
        }
        for (name, on) in pk_toggles {
            set_pk(d, &name, on);
        }
        if let Some(i) = up {
            d.columns.swap(i, i - 1);
        }
        if let Some(i) = down {
            d.columns.swap(i, i + 1);
        }
        if let Some(i) = dup {
            let mut c = d.columns[i].clone();
            c.original_name = None;
            c.name = unique_name(d.columns.iter().map(|c| c.name.clone()), &format!("{}_copy", c.name));
            c.auto_increment = false;
            d.columns.insert(i + 1, c);
        }
        if let Some(i) = remove {
            let name = d.columns.remove(i).name;
            remove_column_refs(d, &name);
            self.sel_index = self.sel_index.min(d.indexes.len().saturating_sub(1));
            self.sel_fk = self.sel_fk.min(d.foreign_keys.len().saturating_sub(1));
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
            if ui.button("➕ Add index").clicked() {
                let name = unique_name(d.indexes.iter().map(|i| i.name.clone()), "idx");
                d.indexes.push(IndexDef {
                    name,
                    kind: IndexKind::Index,
                    parts: col_names.first().map(|c| IndexPart { column: c.clone(), ..Default::default() }).into_iter().collect(),
                    ..Default::default()
                });
                sel = d.indexes.len() - 1;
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
                ui.label(RichText::new("No indexes. Add one on the left.").color(theme::muted(ui)));
                return;
            };
            let mut remove = false;
            ui.horizontal(|ui| {
                ui.label("Name");
                ui.add(egui::TextEdit::singleline(&mut ix.name).desired_width(160.0));
                ui.label("Kind");
                egui::ComboBox::from_id_salt((self.uid, "ixkind")).selected_text(ix.kind.label()).show_ui(ui, |ui| {
                    for k in &kinds {
                        ui.selectable_value(&mut ix.kind, *k, k.label());
                    }
                });
                if ui.add(egui::Button::new(RichText::new("🗑 Remove index").color(theme::DANGER))).clicked() {
                    remove = true;
                }
            });
            if mysql {
                ui.horizontal(|ui| {
                    ui.label("Comment");
                    ui.add(egui::TextEdit::singleline(&mut ix.comment).desired_width(300.0));
                });
            }
            ui.add_space(6.0);
            ui.label(RichText::new("Columns").strong());
            let mut rm_part: Option<usize> = None;
            let mut up: Option<usize> = None;
            let mut down: Option<usize> = None;
            let np = ix.parts.len();
            egui::Grid::new(self.uid.to_string() + "ixparts").striped(true).show(ui, |ui| {
                ui.label("");
                ui.label("Column");
                if mysql {
                    ui.label("Prefix length");
                }
                ui.label("Descending");
                ui.label("");
                ui.end_row();
                for (pi, p) in ix.parts.iter_mut().enumerate() {
                    ui.label(RichText::new((pi + 1).to_string()).color(theme::muted(ui)));
                    egui::ComboBox::from_id_salt((self.uid, "ixcol", pi))
                        .selected_text(if p.column.is_empty() { "choose…" } else { &p.column })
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
                        if ui.add(egui::Button::new(RichText::new("✖").color(theme::DANGER)).small()).clicked() {
                            rm_part = Some(pi);
                        }
                    });
                    ui.end_row();
                }
            });
            if ui.button("➕ Add column").clicked() {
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

        egui::Panel::left(self.uid.to_string() + "fklist").resizable(true).default_size(220.0).show(ui, |ui| {
            if ui.button("➕ Add foreign key").clicked() {
                let name = unique_name(d.foreign_keys.iter().map(|f| f.name.clone()), &format!("fk_{}", own_name));
                d.foreign_keys.push(ForeignKeyDef {
                    name,
                    columns: vec![own_cols.first().cloned().unwrap_or_default()],
                    ref_columns: vec![String::new()],
                    on_delete: "RESTRICT".into(),
                    on_update: "RESTRICT".into(),
                    ..Default::default()
                });
                sel = d.foreign_keys.len() - 1;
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
                ui.label(RichText::new("No foreign keys. Add one on the left.").color(theme::muted(ui)));
                return;
            };
            let mut remove = false;
            ui.horizontal(|ui| {
                ui.label("Name");
                ui.add(egui::TextEdit::singleline(&mut f.name).desired_width(200.0));
                if ui.add(egui::Button::new(RichText::new("🗑 Remove key").color(theme::DANGER))).clicked() {
                    remove = true;
                }
            });
            ui.add_space(6.0);
            let schema = if f.ref_schema.is_empty() { current_db.clone() } else { f.ref_schema.clone() };
            ui.horizontal(|ui| {
                ui.label("Referenced database");
                let mut chosen = schema.clone();
                egui::ComboBox::from_id_salt((self.uid, "fkschema")).selected_text(&chosen).show_ui(ui, |ui| {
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
                    for rc in &mut f.ref_columns {
                        rc.clear();
                    }
                }
            });
            let schema = if f.ref_schema.is_empty() { current_db.clone() } else { f.ref_schema.clone() };
            self.ensure_tables(ctx, &schema);
            let self_ref = schema == current_db && f.ref_table == own_name;
            let mut tables = self.ref_tables.get(&schema).cloned().unwrap_or_default();
            if schema == current_db && !own_name.is_empty() && !tables.contains(&own_name) {
                tables.push(own_name.clone());
            }
            ui.horizontal(|ui| {
                ui.label("Referenced table");
                let before = f.ref_table.clone();
                egui::ComboBox::from_id_salt((self.uid, "fktable"))
                    .selected_text(if f.ref_table.is_empty() { "choose…" } else { &f.ref_table })
                    .show_ui(ui, |ui| {
                        for t in &tables {
                            ui.selectable_value(&mut f.ref_table, t.clone(), t);
                        }
                    });
                if before != f.ref_table {
                    for rc in &mut f.ref_columns {
                        rc.clear();
                    }
                }
                if !self.ref_tables.contains_key(&schema) {
                    ui.spinner();
                }
            });
            let ref_cols: Vec<String> = if self_ref || (schema == current_db && f.ref_table == own_name) {
                own_cols.clone()
            } else {
                self.ensure_cols(ctx, &schema, &f.ref_table);
                self.ref_cols.get(&(schema.clone(), f.ref_table.clone())).cloned().unwrap_or_default()
            };

            ui.add_space(6.0);
            ui.label(RichText::new("Column mapping").strong());
            let n = f.columns.len().max(f.ref_columns.len());
            f.columns.resize(n, String::new());
            f.ref_columns.resize(n, String::new());
            let mut rm: Option<usize> = None;
            egui::Grid::new(self.uid.to_string() + "fkcols").striped(true).show(ui, |ui| {
                ui.label("Column");
                ui.label("References");
                ui.label("");
                ui.end_row();
                for i in 0..n {
                    egui::ComboBox::from_id_salt((self.uid, "fklocal", i))
                        .selected_text(if f.columns[i].is_empty() { "choose…" } else { &f.columns[i] })
                        .show_ui(ui, |ui| {
                            for c in &own_cols {
                                ui.selectable_value(&mut f.columns[i], c.clone(), c);
                            }
                        });
                    egui::ComboBox::from_id_salt((self.uid, "fkref", i))
                        .selected_text(if f.ref_columns[i].is_empty() { "choose…" } else { &f.ref_columns[i] })
                        .show_ui(ui, |ui| {
                            for c in &ref_cols {
                                ui.selectable_value(&mut f.ref_columns[i], c.clone(), c);
                            }
                        });
                    if ui.add_enabled(n > 1, egui::Button::new("✖").small()).clicked() {
                        rm = Some(i);
                    }
                    ui.end_row();
                }
            });
            if ui.button("➕ Add column pair").clicked() {
                f.columns.push(String::new());
                f.ref_columns.push(String::new());
            }
            if let Some(i) = rm {
                f.columns.remove(i);
                f.ref_columns.remove(i);
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                for (label, val, salt) in [("ON DELETE", &mut f.on_delete, "ondel"), ("ON UPDATE", &mut f.on_update, "onupd")] {
                    ui.label(label);
                    egui::ComboBox::from_id_salt((self.uid, salt))
                        .selected_text(if val.is_empty() { "(default)" } else { val.as_str() })
                        .show_ui(ui, |ui| {
                            ui.selectable_value(val, String::new(), "(default)");
                            for a in FK_ACTIONS {
                                ui.selectable_value(val, a.to_string(), a);
                            }
                        });
                }
            });
            if remove {
                d.foreign_keys.remove(sel);
                self.sel_fk = sel.saturating_sub(1);
            }
        });
    }

    // -- Checks ------------------------------------------------------------

    fn checks_ui(&mut self, ui: &mut egui::Ui, d: &mut TableDesign) {
        if ui.button("➕ Add check").clicked() {
            let name = unique_name(d.checks.iter().map(|c| c.name.clone()), "chk");
            d.checks.push(CheckDef { name, clause: String::new(), original_name: None });
        }
        ui.add_space(4.0);
        let mut rm: Option<usize> = None;
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            egui::Grid::new(self.uid.to_string() + "checks").striped(true).show(ui, |ui| {
                ui.label(RichText::new("Name").strong());
                ui.label(RichText::new("Expression").strong());
                ui.label("");
                ui.end_row();
                for (i, c) in d.checks.iter_mut().enumerate() {
                    ui.add(egui::TextEdit::singleline(&mut c.name).desired_width(160.0));
                    ui.add(egui::TextEdit::singleline(&mut c.clause).desired_width(420.0).hint_text("e.g. price > 0"));
                    if ui.add(egui::Button::new(RichText::new("🗑").color(theme::DANGER)).small()).clicked() {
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

    // -- Options -----------------------------------------------------------

    fn options_ui(&mut self, ui: &mut egui::Ui, d: &mut TableDesign) {
        let mysql = self.is_mysql();
        let has_comment = matches!(self.kind, EngineKind::MySql | EngineKind::Postgres);
        egui::Grid::new(self.uid.to_string() + "opts").num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
            ui.label("Table name");
            ui.add(egui::TextEdit::singleline(&mut d.name).desired_width(260.0));
            ui.end_row();
            if mysql {
                ui.label("Engine");
                ui.horizontal(|ui| {
                    ui.add(egui::TextEdit::singleline(&mut d.engine).desired_width(140.0));
                    egui::ComboBox::from_id_salt((self.uid, "engine")).selected_text("pick").width(80.0).show_ui(ui, |ui| {
                        for e in &self.mysql_meta.engines {
                            ui.selectable_value(&mut d.engine, e.clone(), e);
                        }
                    });
                });
                ui.end_row();

                let cur_charset =
                    self.mysql_meta.collations.iter().find(|(c, _)| *c == d.collation).map(|(_, cs)| cs.clone()).unwrap_or_default();
                ui.label("Character set");
                egui::ComboBox::from_id_salt((self.uid, "charset"))
                    .selected_text(if cur_charset.is_empty() { "(server default)" } else { &cur_charset })
                    .show_ui(ui, |ui| {
                        for (cs, default_coll) in &self.mysql_meta.charsets {
                            if ui.selectable_label(*cs == cur_charset, cs).clicked() {
                                d.collation = default_coll.clone();
                            }
                        }
                    });
                ui.end_row();
                ui.label("Collation");
                egui::ComboBox::from_id_salt((self.uid, "collation"))
                    .selected_text(if d.collation.is_empty() { "(server default)" } else { &d.collation })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut d.collation, String::new(), "(server default)");
                        for (coll, cs) in &self.mysql_meta.collations {
                            if cur_charset.is_empty() || *cs == cur_charset {
                                ui.selectable_value(&mut d.collation, coll.clone(), coll);
                            }
                        }
                    });
                ui.end_row();
            }
            if has_comment {
                ui.label("Comment");
                ui.add(egui::TextEdit::multiline(&mut d.comment).desired_rows(3).desired_width(360.0));
                ui.end_row();
            }
        });
        if !mysql {
            ui.add_space(8.0);
            ui.label(
                RichText::new(format!(
                    "Engine, character set and collation are specific to MySQL and MariaDB; {} does not use them.",
                    self.kind.label()
                ))
                .color(theme::muted(ui)),
            );
        }
    }
}

impl TabView for DesignerTab {
    fn title(&self) -> String {
        match &self.table {
            Some(t) => format!("Design · {t}"),
            None => "New table".into(),
        }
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
    fn key(&self) -> Option<String> {
        Some(format!("design:{}:{}:{}", self.server.id, self.database, self.table.clone().unwrap_or_else(|| format!("new-{}", self.uid))))
    }

    fn ui(&mut self, ui: &mut egui::Ui, app: &mut AppCtx) {
        let ectx = ui.ctx().clone();
        if !self.server.session.capabilities().table_designer {
            ui.add_space(20.0);
            ui.label(format!("The table designer is not supported on {}.", self.kind.label()));
            return;
        }
        if self.design.is_none() && !self.load_task.is_running() && self.load_error.is_none() && !self.save_task.is_running() {
            self.start_load(&ectx);
            self.start_meta(&ectx);
        }
        self.poll_tasks(&ectx, app);

        if let Some(e) = self.load_error.clone() {
            ui.colored_label(theme::DANGER, e);
            if ui.button("Retry").clicked() {
                self.load_error = None;
            }
            return;
        }
        let Some(mut d) = self.design.take() else {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Loading design…");
            });
            return;
        };
        let read_only = self.server.session.profile().read_only;
        let saving = self.save_task.is_running();
        let dirty = d != self.baseline;

        ui.horizontal(|ui| {
            let can_save = dirty && !read_only && !saving;
            if ui.add_enabled(can_save, egui::Button::new("💾 Save")).clicked() {
                self.design = Some(d.clone());
                self.save(&ectx);
            }
            if ui.add_enabled(dirty && !saving, egui::Button::new("↺ Revert")).clicked() {
                d = self.baseline.clone();
                self.sel_index = 0;
                self.sel_fk = 0;
            }
            ui.toggle_value(&mut self.show_preview, "Preview SQL");
            if saving {
                ui.spinner();
            }
            ui.separator();
            ui.label(RichText::new(format!("{}.{}", self.database, if d.name.is_empty() { "?" } else { &d.name })).strong());
            if dirty {
                ui.label(RichText::new("⏺ unsaved changes").color(theme::WARNING));
            }
            if read_only {
                ui.label(RichText::new("Read-only connection: saving is disabled").color(theme::WARNING));
            }
        });
        if let Some(e) = &self.save_error {
            ui.colored_label(theme::DANGER, e);
        }
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.page, Page::Columns, format!("Columns ({})", d.columns.len()));
            ui.selectable_value(&mut self.page, Page::Indexes, format!("Indexes ({})", d.indexes.len()));
            ui.selectable_value(&mut self.page, Page::ForeignKeys, format!("Foreign keys ({})", d.foreign_keys.len()));
            ui.selectable_value(&mut self.page, Page::Checks, format!("Checks ({})", d.checks.len()));
            ui.selectable_value(&mut self.page, Page::Options, "Options");
        });
        ui.separator();

        if self.show_preview {
            egui::Panel::bottom(self.uid.to_string() + "preview").resizable(true).default_size(170.0).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("SQL preview").strong());
                    if self.preview_task.is_running() {
                        ui.spinner();
                    }
                });
                egui::ScrollArea::both().auto_shrink([false, false]).show(ui, |ui| match &self.preview {
                    None => {
                        ui.label(RichText::new("Calculating…").color(theme::muted(ui)));
                    }
                    Some(Err(e)) => {
                        ui.colored_label(theme::DANGER, e);
                    }
                    Some(Ok(s)) if s.is_empty() => {
                        ui.label(RichText::new("No changes").color(theme::muted(ui)));
                    }
                    Some(Ok(s)) => {
                        let text = s.iter().map(|x| format!("{x};")).collect::<Vec<_>>().join("\n\n");
                        let job = crate::widgets::highlight::layout(
                            &text,
                            egui::FontId::monospace(app.settings.font_size),
                            &theme::syntax(app.dark),
                        );
                        ui.add(egui::Label::new(job).selectable(true));
                    }
                });
            });
        }

        egui::CentralPanel::default().show(ui, |ui| match self.page {
            Page::Columns => self.columns_ui(ui, &mut d),
            Page::Indexes => self.indexes_ui(ui, &mut d),
            Page::ForeignKeys => self.fks_ui(ui, &mut d, &ectx),
            Page::Checks => self.checks_ui(ui, &mut d),
            Page::Options => self.options_ui(ui, &mut d),
        });

        if self.design.is_none() {
            self.design = Some(d);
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
    fn unique_names() {
        assert_eq!(unique_name(["a".to_string()].into_iter(), "a"), "a_2");
        assert_eq!(unique_name(std::iter::empty(), "a"), "a");
    }
}
