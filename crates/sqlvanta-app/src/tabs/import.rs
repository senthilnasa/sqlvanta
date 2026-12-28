//! Import into tables of any connection: from delimited text, JSON, XML and
//! spreadsheet files (one or many), another open connection, or an ODBC source.

mod source;

use crate::i18n::tr;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use egui::RichText;
use egui_extras::{Column, TableBuilder};
use serde::{Deserialize, Serialize};
use sqlvanta_core::db::{CancelToken, Cell};
use sqlvanta_core::engine::Dialect;
use sqlvanta_core::io::import::{
    auto_mapping, import_table, run_source_action, Existing, FileOptions, ImportFormat, ImportMode, ImportOptions, ImportProgress,
    ImportReport, LineEnd, NewTable, SourceAction, TargetTable,
};
use sqlvanta_core::io::reader;
use sqlvanta_core::jobs::{Endpoint, ImportTask, Job, Task as JobTask};
use uuid::Uuid;

use self::source::{inspect, open, Loaded, OdbcRef, SourceSpec};
use super::backup::is_system_schema;
use super::{Action, AppCtx, ServerHandle, TabView};
use crate::runtime::{self, Task};
use crate::theme;

const TEXT_FILES: [&str; 10] = ["csv", "tsv", "txt", "json", "xml", "xlsx", "xlsm", "xlsb", "xls", "ods"];

#[derive(Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
enum Kind {
    #[default]
    Files,
    Connection,
    Odbc,
}

/// One source table and where it goes.
#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(default)]
struct Item {
    include: bool,
    /// File path, or the name of the source table (empty for a query).
    from: String,
    sheet: String,
    where_clause: String,
    query: String,
    target: String,
    existing: Existing,
    structure_only: bool,
    /// Source column -> target column (`None` = skip).
    mapping: Vec<Option<String>>,
    /// The new table, once the source was read (and possibly edited).
    design: Option<NewTable>,
    /// Edited CREATE TABLE text; `None` = generated from `design`.
    sql: Option<String>,
    #[serde(skip)]
    loaded: Option<Result<Loaded, String>>,
    #[cfg(windows)]
    #[serde(skip)]
    odbc: Option<sqlvanta_core::io::odbc::OdbcTable>,
}

/// The saved form of a setup. Passwords and connection strings are not kept.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Setup {
    kind: Kind,
    target_connection: String,
    database: String,
    source_connection: String,
    source_db: String,
    file: FileOptions,
    items: Vec<Item>,
    options: ImportOptions,
}

struct Run {
    task: Task<Vec<(String, Result<ImportReport, String>)>>,
    progress: Arc<Mutex<(usize, usize, String, ImportProgress)>>,
    cancel: CancelToken,
}

/// Connected ODBC source.
// ODBC sources exist on Windows only.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Default)]
struct Odbc {
    dsns: Vec<(String, String)>,
    connect: String,
    user: String,
    password: String,
    #[cfg(windows)]
    source: Option<sqlvanta_core::io::odbc::Source>,
    #[cfg(windows)]
    task: Option<Task<Result<sqlvanta_core::io::odbc::Source, String>>>,
    /// The connection string in use, including the password (memory only).
    full: String,
}

type Lists = Task<Result<(Vec<String>, Vec<String>), String>>;
type Loading = Task<Result<Loaded, String>>;
type Names = Task<Result<Vec<String>, String>>;

pub struct ImportTab {
    server: ServerHandle,
    database: String,
    /// Databases and tables of the target.
    databases: Vec<String>,
    tables: Vec<String>,
    lists: Lists,
    listed: Option<(Uuid, String)>,
    columns: HashMap<String, Result<Vec<String>, String>>,
    columns_task: Option<(String, Names)>,

    kind: Kind,
    file: FileOptions,
    /// The options the sources were last read with.
    read_with: FileOptions,
    charset_found: String,
    /// Chosen files being looked at (workbook sheets, character set).
    picking: Task<(Vec<Item>, String)>,
    picked: Option<Vec<PathBuf>>,
    source_server: Option<Uuid>,
    source_db: String,
    source_lists: Lists,
    source_listed: Option<(Uuid, String)>,
    source_dbs: Vec<String>,
    odbc: Odbc,

    items: Vec<Item>,
    current: usize,
    loading: Option<(usize, Loading)>,
    sql_task: Option<(String, Names)>,
    sql_text: (String, String),

    options: ImportOptions,
    action: SourceAction,
    action_set: String,
    run: Option<Run>,
    report: Vec<(String, Result<ImportReport, String>)>,
    ask: bool,
    error: Option<String>,
    refresh: bool,
    /// The table the tab was opened from.
    preset: Option<String>,
}

fn stem(path: &str) -> String {
    Path::new(path).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
}

fn file_item(path: &str, sheet: &str, target: String) -> Item {
    Item { include: true, from: path.into(), sheet: sheet.into(), target, ..Default::default() }
}

/// Items for chosen files: one per file, one per sheet of a workbook. A single
/// source goes into `preset` when the tab was opened from a table.
fn file_items(paths: &[PathBuf], sheets: impl Fn(&Path) -> Vec<String>, preset: Option<&str>) -> Vec<Item> {
    let mut out = Vec::new();
    for p in paths {
        let path = p.display().to_string();
        match sheets(p).as_slice() {
            [] | [_] => out.push(file_item(&path, "", stem(&path))),
            many => out.extend(many.iter().map(|s| file_item(&path, s, s.clone()))),
        }
    }
    if let (Some(t), [one]) = (preset, out.as_mut_slice()) {
        one.target = t.into();
    }
    out
}

/// Importable files of a folder, sorted.
fn folder_files(dir: &Path) -> Vec<PathBuf> {
    let known = |p: &PathBuf| p.extension().is_some_and(|e| TEXT_FILES.iter().any(|x| e.eq_ignore_ascii_case(x))) && p.is_file();
    let mut files: Vec<PathBuf> =
        std::fs::read_dir(dir).map(|d| d.filter_map(|e| e.ok().map(|e| e.path())).filter(known).collect()).unwrap_or_default();
    files.sort();
    files
}

/// The new table with the user's names applied: skipped columns dropped, and
/// indexes and foreign keys following renamed columns.
fn design_for(design: &NewTable, source: &[String], mapping: &[Option<String>]) -> (NewTable, Vec<(usize, String)>) {
    let mut table = design.clone();
    let mut map = Vec::new();
    let mut columns = Vec::new();
    let mut renamed: HashMap<String, Option<String>> = HashMap::new();
    for (i, c) in design.columns.iter().enumerate() {
        let name = if mapping.get(i).is_some_and(Option::is_none) { None } else { Some(c.name.clone()) };
        if let Some(n) = &name {
            map.push((i, n.clone()));
            columns.push(c.clone());
        }
        if let Some(s) = source.get(i) {
            renamed.insert(s.clone(), name);
        }
    }
    table.columns = columns;
    let follow = |c: &String| renamed.get(c).cloned().unwrap_or_else(|| Some(c.clone()));
    table.indexes.retain_mut(|ix| ix.parts.iter_mut().all(|p| follow(&p.column).map(|n| p.column = n).is_some()));
    table.foreign_keys.retain_mut(|fk| fk.columns.iter_mut().all(|c| follow(c).map(|n| *c = n).is_some()));
    (table, map)
}

fn split(sql: &str) -> Vec<String> {
    sqlvanta_core::sql::split_statements(sql).into_iter().map(|s| s.sql).collect()
}

/// Everything the background import needs.
struct Plan {
    target: Arc<sqlvanta_core::engine::Session>,
    database: String,
    jobs: Vec<(Item, SourceSpec, bool)>,
    options: ImportOptions,
    action: SourceAction,
}

/// Change the source rows that were written, keyed by the source primary key.
async fn source_action(spec: &SourceSpec, action: &SourceAction, key: &[String], rows: &[Vec<Cell>]) -> Result<u64, String> {
    match spec {
        SourceSpec::Db { session, db, table, .. } => {
            run_source_action(session, db, table, action, key, rows).await.map_err(|e| e.to_string())
        }
        #[cfg(windows)]
        SourceSpec::Odbc { from, .. } => {
            use sqlvanta_core::io::{import::source_action_sql, odbc};
            let (src, table) = from.table.as_ref().ok_or(tr("No table"))?;
            let sql = source_action_sql(
                action,
                &src.table_sql(table),
                |c| odbc::quote(src.quote, c),
                |v| sqlvanta_core::compare::data::literal(Dialect::Sqlite, v, false),
                key,
                rows,
            );
            odbc::execute(&from.connection, &sql).map_err(|e| e.to_string())?;
            Ok(rows.len() as u64)
        }
        _ => Ok(0),
    }
}

async fn run_one(
    plan: &Plan,
    item: &Item,
    spec: &SourceSpec,
    exists: bool,
    cancel: &CancelToken,
    progress: &mut (dyn FnMut(ImportProgress) + Send),
    foreign_keys: &mut Vec<String>,
) -> Result<ImportReport, String> {
    let e = |e: sqlvanta_core::Error| e.to_string();
    let mut conn = plan.target.dedicated(0).await.map_err(e)?;
    // The table is created before the rows are imported.
    conn.backslash_escapes().await.map_err(e)?;
    let dialect = conn.dialect();
    let create_new = !exists || item.existing == Existing::Drop;
    let needs_design = create_new || (plan.action != SourceAction::Keep && spec.is_table());
    let loaded = match (&item.loaded, &item.design) {
        (Some(Ok(l)), _) => Some(l.clone()),
        _ if needs_design => Some(inspect(spec, dialect).await?),
        _ => None,
    };
    let (source_columns, rows) = open(spec).await?;
    let mut job =
        TargetTable { name: item.target.clone(), existing: item.existing, structure_only: item.structure_only, ..Default::default() };
    job.mapping = item.mapping.iter().enumerate().filter_map(|(i, t)| Some((i, t.clone()?))).collect();
    let design = item.design.clone().or_else(|| loaded.as_ref().map(|l| l.design.clone()));
    if create_new {
        let design = design.as_ref().ok_or(tr("The source has not been read"))?;
        let (table, map) = design_for(design, &source_columns, &item.mapping);
        job.mapping = map;
        job.create = match &item.sql {
            Some(sql) => split(sql),
            None => table.create_sql(&conn, &plan.database, &item.target).map_err(e)?,
        };
        foreign_keys.extend(table.foreign_key_sql(&conn, &plan.database, &item.target).map_err(e)?);
    } else if !item.mapping.is_empty() && job.mapping.is_empty() {
        return Err(tr("No column is mapped").into());
    }
    // Primary key of the source, for actions on its rows.
    let key: Vec<String> = match (&loaded, spec.is_table(), &plan.action) {
        (Some(l), true, a) if *a != SourceAction::Keep => {
            job.keep = l.design.columns.iter().enumerate().filter(|(_, c)| c.primary).map(|(i, _)| i).collect();
            job.keep.iter().filter_map(|&i| source_columns.get(i).cloned()).collect()
        }
        _ => Vec::new(),
    };
    let mut report =
        import_table(&mut conn, &plan.database, &job, &source_columns, rows, &plan.options, cancel, progress).await.map_err(e)?;
    if plan.action != SourceAction::Keep && spec.is_table() && !item.structure_only {
        report.note = if key.is_empty() {
            tr("Source rows kept: the source table has no primary key.").into()
        } else if !report.ok() || report.rows_failed > 0 {
            tr("Source rows kept: not every row was imported.").into()
        } else {
            match source_action(spec, &plan.action, &key, &report.keys).await {
                Ok(n) => trn!("{n} source row(s) changed.", "{n} source row(s) changed.", n, n = n),
                Err(e) => tr!("Source rows not changed: {e}", e = e),
            }
        };
    }
    report.keys.clear();
    Ok(report)
}

async fn run_all(
    plan: Plan,
    cancel: CancelToken,
    progress: Arc<Mutex<(usize, usize, String, ImportProgress)>>,
    repaint: egui::Context,
) -> Vec<(String, Result<ImportReport, String>)> {
    let mut out = Vec::new();
    let mut foreign_keys = Vec::new();
    let total = plan.jobs.len();
    for (n, (item, spec, exists)) in plan.jobs.iter().enumerate() {
        if cancel.is_cancelled() {
            break;
        }
        let zero = ImportProgress { rows_read: 0, rows_affected: 0, rows_failed: 0 };
        if let Ok(mut g) = progress.lock() {
            *g = (n, total, item.target.clone(), zero);
        }
        let mut tick = |p: ImportProgress| {
            if let Ok(mut g) = progress.lock() {
                g.3 = p;
            }
            repaint.request_repaint();
        };
        let r = run_one(&plan, item, spec, *exists, &cancel, &mut tick, &mut foreign_keys).await;
        out.push((item.target.clone(), r));
    }
    // Foreign keys go last, when every referenced table is there.
    if !foreign_keys.is_empty() && !cancel.is_cancelled() {
        match plan.target.dedicated(0).await {
            Ok(mut c) => {
                for sql in foreign_keys {
                    if let Err(e) = c.apply_ddl(std::slice::from_ref(&sql)).await {
                        out.push((tr("Foreign key").into(), Err(format!("{e} -- {sql}"))));
                    }
                }
            }
            Err(e) => out.push((tr("Foreign keys").into(), Err(e.to_string()))),
        }
    }
    out
}

impl ImportTab {
    pub fn new(server: ServerHandle, database: String, table: String) -> Self {
        let preset = (!table.is_empty()).then_some(table);
        Self {
            server,
            database,
            databases: Vec::new(),
            tables: Vec::new(),
            lists: Task::idle(),
            listed: None,
            columns: HashMap::new(),
            columns_task: None,
            kind: Kind::Files,
            file: FileOptions::default(),
            read_with: FileOptions::default(),
            charset_found: String::new(),
            picking: Task::idle(),
            picked: None,
            source_server: None,
            source_db: String::new(),
            source_lists: Task::idle(),
            source_listed: None,
            source_dbs: Vec::new(),
            odbc: Odbc::default(),
            items: Vec::new(),
            current: 0,
            loading: None,
            sql_task: None,
            sql_text: Default::default(),
            options: ImportOptions::default(),
            action: SourceAction::Keep,
            action_set: String::new(),
            run: None,
            report: Vec::new(),
            ask: false,
            error: None,
            refresh: false,
            preset,
        }
    }

    /// The tab opened on "import external data", with ODBC or another
    /// connection preselected.
    pub fn external(server: ServerHandle, database: String) -> Self {
        let mut tab = Self::new(server, database, String::new());
        tab.kind = if cfg!(windows) { Kind::Odbc } else { Kind::Connection };
        tab
    }

    /// Preset a source file (used by the screenshot targets).
    pub fn preset_file(&mut self, path: &str) {
        self.set_files(&[PathBuf::from(path)]);
    }

    fn set_files(&mut self, paths: &[PathBuf]) {
        if let Some(f) = paths.first().and_then(|p| ImportFormat::from_path(&p.display().to_string())) {
            self.file.format = f;
        }
        if paths.first().is_some_and(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("tsv"))) {
            self.file.delimiter = "\t".into();
        }
        self.items.clear();
        self.reset_sources();
        self.read_with = self.file.clone();
        self.picked = Some(paths.to_vec());
    }

    /// Open the picked files in the background.
    fn look_at_files(&mut self, egui_ctx: &egui::Context) {
        if let Some(paths) = self.picked.take() {
            let preset = self.preset.clone();
            self.picking = runtime::spawn(egui_ctx, async move {
                let sheets = |p: &Path| {
                    let excel = ImportFormat::from_path(&p.display().to_string()) == Some(ImportFormat::Excel);
                    if excel {
                        reader::sheet_names(p).unwrap_or_default()
                    } else {
                        Vec::new()
                    }
                };
                let items = file_items(&paths, sheets, preset.as_deref());
                let charset = paths.first().and_then(|p| reader::charset_of(p, "").ok());
                (items, charset.map(|c| c.name().to_string()).unwrap_or_default())
            });
        }
        if let Some((items, charset)) = self.picking.take() {
            if self.kind == Kind::Files {
                if items.is_empty() {
                    self.error = Some(tr("No data files found.").into());
                }
                (self.items, self.charset_found) = (items, charset);
            }
        }
    }

    fn reset_sources(&mut self) {
        self.current = 0;
        self.loading = None;
        self.sql_task = None;
        self.sql_text = Default::default();
        self.report.clear();
        self.error = None;
    }

    /// Read the sources again (options changed).
    fn reread(&mut self) {
        for i in &mut self.items {
            (i.loaded, i.design, i.sql, i.mapping) = (None, None, None, Vec::new());
        }
        self.loading = None;
        self.sql_text = Default::default();
    }

    fn exists(&self, item: &Item) -> bool {
        self.tables.iter().any(|t| t.eq_ignore_ascii_case(&item.target))
    }

    fn spec(&self, ctx: &AppCtx, item: &Item) -> Option<SourceSpec> {
        match self.kind {
            Kind::Files => {
                let mut opts = self.file.clone();
                opts.sheet = item.sheet.clone();
                if let Some(f) = ImportFormat::from_path(&item.from) {
                    opts.format = f;
                }
                Some(SourceSpec::File { path: PathBuf::from(&item.from), opts })
            }
            Kind::Connection => Some(SourceSpec::Db {
                session: ctx.server(self.source_server?)?.session.clone(),
                db: self.source_db.clone(),
                table: item.from.clone(),
                where_clause: item.where_clause.clone(),
                query: item.query.clone(),
            }),
            Kind::Odbc => Some(SourceSpec::Odbc {
                from: OdbcRef {
                    connection: self.odbc.full.clone(),
                    #[cfg(windows)]
                    table: self.odbc.source.clone().zip(item.odbc.clone()),
                },
                where_clause: item.where_clause.clone(),
                query: item.query.clone(),
            }),
        }
    }

    fn lists(&self, ctx: &egui::Context, session: Arc<sqlvanta_core::engine::Session>, db: String) -> Lists {
        runtime::spawn(ctx, async move {
            let mut c = session.conn().await.map_err(|e| e.to_string())?;
            let dbs = c.list_databases().await.map_err(|e| e.to_string())?;
            let tables = match db.is_empty() {
                true => Vec::new(),
                false => c.list_objects(&db).await.map_err(|e| e.to_string())?.tables.into_iter().map(|t| t.name).collect(),
            };
            Ok((
                dbs.into_iter().map(|d| d.name).filter(|n| !is_system_schema(n) && !sqlvanta_core::db::meta::is_oracle_system(n)).collect(),
                tables,
            ))
        })
    }

    /// Start what is missing and collect what finished.
    fn update(&mut self, egui_ctx: &egui::Context, ctx: &AppCtx) {
        let target = (self.server.id, self.database.clone());
        if self.listed.as_ref() != Some(&target) && !self.lists.is_running() {
            self.listed = Some(target);
            self.columns.clear();
            self.lists = self.lists(egui_ctx, self.server.session.clone(), self.database.clone());
        }
        if let Some(r) = self.lists.take() {
            match r {
                Ok((d, t)) => (self.databases, self.tables) = (d, t),
                Err(e) => self.error = Some(e),
            }
        }
        if let (Kind::Connection, Some(id)) = (self.kind, self.source_server) {
            let key = (id, self.source_db.clone());
            if self.source_listed.as_ref() != Some(&key) && !self.source_lists.is_running() {
                if let Some(h) = ctx.server(id) {
                    self.source_listed = Some(key);
                    self.source_lists = self.lists(egui_ctx, h.session.clone(), self.source_db.clone());
                }
            }
        }
        if let Some(r) = self.source_lists.take() {
            match r {
                Ok((d, t)) => {
                    self.source_dbs = d;
                    self.items = t.into_iter().map(|t| Item { include: false, target: t.clone(), from: t, ..Default::default() }).collect();
                    self.reset_sources();
                }
                Err(e) => self.error = Some(e),
            }
        }
        self.look_at_files(egui_ctx);
        self.poll_odbc();
        self.load_current(egui_ctx, ctx);
        if let Some((t, task)) = &mut self.columns_task {
            if let Some(r) = task.take() {
                self.columns.insert(t.clone(), r);
                self.columns_task = None;
            }
        }
        if let Some(run) = &mut self.run {
            if let Some(r) = run.task.take() {
                self.report = r;
                self.run = None;
                self.refresh = true;
                self.listed = None;
            }
        }
    }

    fn load_current(&mut self, egui_ctx: &egui::Context, ctx: &AppCtx) {
        if let Some((i, task)) = &mut self.loading {
            let i = *i;
            if let Some(r) = task.take() {
                self.loading = None;
                if let Some(item) = self.items.get_mut(i) {
                    item.loaded = Some(r);
                }
            }
            return;
        }
        let Some(item) = self.items.get(self.current) else { return };
        if item.loaded.is_some() || self.run.is_some() {
            return;
        }
        let Some(spec) = self.spec(ctx, item) else { return };
        let dialect = self.server.session.dialect();
        self.loading = Some((self.current, runtime::spawn(egui_ctx, async move { inspect(&spec, dialect).await })));
    }

    fn poll_odbc(&mut self) {
        #[cfg(windows)]
        if let Some(r) = self.odbc.task.as_mut().and_then(|t| t.take()) {
            self.odbc.task = None;
            match r {
                Ok(s) => {
                    self.items = s
                        .tables
                        .iter()
                        .map(|t| Item { from: t.name.clone(), target: t.name.clone(), odbc: Some(t.clone()), ..Default::default() })
                        .collect();
                    self.odbc.source = Some(s);
                    self.reset_sources();
                }
                Err(e) => self.error = Some(e),
            }
        }
    }

    fn start(&mut self, egui_ctx: &egui::Context, ctx: &AppCtx) {
        let jobs: Vec<(Item, SourceSpec, bool)> =
            self.items.iter().filter(|i| i.include).filter_map(|i| Some((i.clone(), self.spec(ctx, i)?, self.exists(i)))).collect();
        let action = match &self.action {
            SourceAction::Update(_) => SourceAction::Update(self.action_set.clone()),
            a => a.clone(),
        };
        let plan = Plan { target: self.server.session.clone(), database: self.database.clone(), jobs, options: self.options, action };
        let progress = Arc::new(Mutex::new((0, 0, String::new(), ImportProgress { rows_read: 0, rows_affected: 0, rows_failed: 0 })));
        let cancel = CancelToken::new();
        self.report.clear();
        let task = runtime::spawn(egui_ctx, run_all(plan, cancel.clone(), progress.clone(), egui_ctx.clone()));
        self.run = Some(Run { task, progress, cancel });
    }

    /// Why the import cannot start, if it cannot.
    fn blocked(&self) -> Option<&'static str> {
        let chosen: Vec<&Item> = self.items.iter().filter(|i| i.include).collect();
        if self.server.session.profile().read_only {
            Some(tr("The target connection is read-only."))
        } else if self.database.is_empty() {
            Some(tr("Choose the target database."))
        } else if chosen.is_empty() {
            Some(tr("Tick at least one table to import."))
        } else if chosen.iter().any(|i| i.target.trim().is_empty()) {
            Some(tr("Every ticked table needs a target name."))
        } else {
            None
        }
    }

    fn setup(&self, ctx: &AppCtx) -> Setup {
        let source = self.source_server.and_then(|id| ctx.server(id)).map(|s| s.name.clone()).unwrap_or_default();
        Setup {
            kind: self.kind,
            target_connection: self.server.name.clone(),
            database: self.database.clone(),
            source_connection: source,
            source_db: self.source_db.clone(),
            file: self.file.clone(),
            items: self.items.clone(),
            options: self.options,
        }
    }

    /// A new scheduled job for the one chosen file.
    fn schedule(&self, ctx: &mut AppCtx) {
        let Some(item) = self.items.iter().find(|i| i.include) else { return };
        let mut source = self.file.clone();
        if let Some(f) = ImportFormat::from_path(&item.from) {
            source.format = f;
        }
        source.sheet = item.sheet.clone();
        let task = ImportTask {
            target: Endpoint::new(self.server.name.clone(), self.database.clone()),
            table: item.target.clone(),
            file: item.from.clone(),
            truncate: item.existing == Existing::Truncate,
            source,
            mapping: item.mapping.iter().enumerate().filter_map(|(i, t)| Some((i, t.clone()?))).collect(),
            options: self.options,
        };
        let job = Job::new(tr!("Import {target}", target = item.target), JobTask::Import(Box::new(task)));
        ctx.push(Action::OpenTab(Box::new(super::schedules::SchedulesTab::editing(job))));
    }

    fn apply_setup(&mut self, ctx: &AppCtx, s: Setup) {
        let find = |name: &str| ctx.servers.values().find(|h| h.name == name);
        if let Some(h) = find(&s.target_connection) {
            self.server = h.clone();
        }
        (self.kind, self.database, self.file, self.options) = (s.kind, s.database, s.file, s.options);
        self.read_with = self.file.clone();
        self.source_server = find(&s.source_connection).map(|h| h.id);
        self.source_db = s.source_db;
        self.source_listed = self.source_server.map(|id| (id, self.source_db.clone()));
        self.items = s.items;
        self.reset_sources();
        if self.kind == Kind::Odbc {
            self.items.clear();
            self.error = Some(tr("ODBC passwords are not saved: connect to the source again.").into());
        }
    }

    fn target_ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(tr("Import into")).strong());
            let mut servers: Vec<&ServerHandle> = ctx.servers.values().filter(|s| s.session.kind().is_sql()).collect();
            servers.sort_by(|a, b| a.name.cmp(&b.name));
            let mut picked = None;
            egui::ComboBox::from_id_salt("imp_target").selected_text(&self.server.name).width(150.0).show_ui(ui, |ui| {
                for s in servers {
                    if ui.selectable_label(s.id == self.server.id, &s.name).clicked() && s.id != self.server.id {
                        picked = Some(s.clone());
                    }
                }
            });
            if let Some(s) = picked {
                self.server = s;
                self.database.clear();
                self.tables.clear();
                self.reread();
            }
            let text = if self.database.is_empty() { tr("Choose database…") } else { self.database.as_str() };
            let mut db = None;
            egui::ComboBox::from_id_salt("imp_target_db").selected_text(text).width(170.0).show_ui(ui, |ui| {
                for d in &self.databases {
                    if ui.selectable_label(*d == self.database, d).clicked() {
                        db = Some(d.clone());
                    }
                }
            });
            if let Some(d) = db {
                self.database = d;
                self.preset = None;
            }
            ui.separator();
            if ui.button(tr("Load setup…")).clicked() {
                if let Some(p) = rfd::FileDialog::new().add_filter(tr("Import setup"), &["json"]).pick_file() {
                    let read = std::fs::read(&p).map_err(|e| e.to_string());
                    match read.and_then(|b| serde_json::from_slice::<Setup>(&b).map_err(|e| e.to_string())) {
                        Ok(s) => self.apply_setup(ctx, s),
                        Err(e) => self.error = Some(e),
                    }
                }
            }
            let one = self.kind == Kind::Files && self.items.iter().filter(|i| i.include).count() == 1;
            let tip = tr("Run this import from a saved job (one file into one existing table)");
            if ui.add_enabled(one, egui::Button::new(tr("Schedule…"))).on_hover_text(tip).on_disabled_hover_text(tip).clicked() {
                self.schedule(ctx);
            }
            if ui.add_enabled(!self.items.is_empty(), egui::Button::new(tr("Save setup…"))).clicked() {
                if let Some(p) = rfd::FileDialog::new().set_file_name("import.json").add_filter(tr("Import setup"), &["json"]).save_file() {
                    let done = serde_json::to_vec_pretty(&self.setup(ctx))
                        .map_err(|e| e.to_string())
                        .and_then(|b| std::fs::write(&p, b).map_err(|e| e.to_string()));
                    match done {
                        Ok(()) => ctx.toasts.success(tr!("Saved {path}", path = p.display())),
                        Err(e) => ctx.toasts.error(tr!("Cannot save: {e}", e = e)),
                    }
                }
            }
        });
    }

    fn source_ui(&mut self, ui: &mut egui::Ui, ctx: &AppCtx) {
        let before = self.kind;
        ui.horizontal(|ui| {
            ui.label(RichText::new(tr("Source")).strong());
            ui.selectable_value(&mut self.kind, Kind::Files, tr("Files (CSV, JSON, XML, Excel)"));
            ui.selectable_value(&mut self.kind, Kind::Connection, tr("Another connection"));
            ui.add_enabled_ui(cfg!(windows), |ui| {
                ui.selectable_value(&mut self.kind, Kind::Odbc, tr("ODBC source"))
                    .on_disabled_hover_text(tr("ODBC sources are available on Windows"));
            });
        });
        if before != self.kind {
            self.items.clear();
            self.source_listed = None;
            self.reset_sources();
        }
        match self.kind {
            Kind::Files => self.files_ui(ui),
            Kind::Connection => self.connection_ui(ui, ctx),
            Kind::Odbc => self.odbc_ui(ui),
        }
    }

    fn files_ui(&mut self, ui: &mut egui::Ui) {
        ui.horizontal_wrapped(|ui| {
            if ui.button(tr("Choose file(s)…")).clicked() {
                let dialog = rfd::FileDialog::new().add_filter(tr("Data files"), &TEXT_FILES).add_filter(tr("All files"), &["*"]);
                if let Some(paths) = dialog.pick_files() {
                    self.set_files(&paths);
                }
            }
            if ui.button(tr("Folder of text files…")).on_hover_text(tr("One table per file")).clicked() {
                if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                    self.set_files(&folder_files(&dir));
                }
            }
            match self.items.as_slice() {
                [] => ui.label(RichText::new(tr("No file chosen")).color(theme::muted(ui))),
                [one] => ui.label(&one.from),
                many => ui.label(tr!("{count} tables", count = many.len())),
            };
        });
        if self.items.is_empty() {
            return;
        }
        let is = |f: ImportFormat| self.items.iter().any(|i| ImportFormat::from_path(&i.from).unwrap_or(self.file.format) == f);
        let (csv, xml, excel) = (is(ImportFormat::Csv), is(ImportFormat::Xml), is(ImportFormat::Excel));
        let found = self.charset_found.clone();
        let o = &mut self.file;
        ui.horizontal_wrapped(|ui| {
            if csv {
                ui.label(tr("Delimiter"));
                let mut shown = o.delimiter.replace('\t', "\\t");
                if ui.add(egui::TextEdit::singleline(&mut shown).desired_width(30.0)).changed() {
                    o.delimiter = shown.replace("\\t", "\t");
                }
                for (label, slot) in [(tr("Enclosed by"), &mut o.enclosure), (tr("Escaped by"), &mut o.escape)] {
                    ui.label(label);
                    let mut text = slot.map(String::from).unwrap_or_default();
                    if ui.add(egui::TextEdit::singleline(&mut text).desired_width(20.0).char_limit(1)).changed() {
                        *slot = text.chars().next();
                    }
                }
                ui.label(tr("Line end"));
                let text = match &o.line_end {
                    LineEnd::Auto => tr("Automatic"),
                    LineEnd::Custom(s) if s == "\n" => "LF",
                    LineEnd::Custom(s) if s == "\r\n" => "CR LF",
                    LineEnd::Custom(s) if s == "\r" => "CR",
                    LineEnd::Custom(_) => tr("Other"),
                };
                egui::ComboBox::from_id_salt("imp_eol").selected_text(text).width(90.0).show_ui(ui, |ui| {
                    ui.selectable_value(&mut o.line_end, LineEnd::Auto, tr("Automatic"));
                    for (v, l) in [("\n", "LF"), ("\r\n", "CR LF"), ("\r", "CR")] {
                        ui.selectable_value(&mut o.line_end, LineEnd::Custom(v.into()), l);
                    }
                });
                ui.label(tr("NULL text"));
                let mut null = o.null_token.clone().unwrap_or_default();
                if ui.add(egui::TextEdit::singleline(&mut null).desired_width(50.0)).changed() {
                    o.null_token = (!null.is_empty()).then_some(null);
                }
                ui.checkbox(&mut o.empty_as_null, tr("Empty is NULL"));
            }
            if csv || excel {
                ui.checkbox(&mut o.has_header, tr("First line has column names"));
                ui.label(tr("Skip rows"));
                ui.add(egui::DragValue::new(&mut o.skip_rows).range(0..=1_000_000));
            }
            if xml {
                ui.label(tr("Rows identified by"));
                ui.add(egui::TextEdit::singleline(&mut o.row_tag).desired_width(80.0));
            }
            if !excel {
                ui.label(tr("Character set"));
                let text = match o.charset.as_str() {
                    "" => tr!("Detect ({found})", found = found),
                    c => c.to_string(),
                };
                egui::ComboBox::from_id_salt("imp_charset").selected_text(text).width(140.0).show_ui(ui, |ui| {
                    ui.selectable_value(&mut o.charset, String::new(), tr("Detect"));
                    for c in reader::CHARSETS {
                        ui.selectable_value(&mut o.charset, c.to_string(), c);
                    }
                });
            }
        });
        // Not while a box is still being typed in.
        if self.read_with != self.file && !ui.ctx().egui_wants_keyboard_input() {
            self.read_with = self.file.clone();
            self.reread();
        }
    }

    fn connection_ui(&mut self, ui: &mut egui::Ui, ctx: &AppCtx) {
        ui.horizontal(|ui| {
            let mut servers: Vec<&ServerHandle> = ctx.servers.values().filter(|s| s.session.kind().is_sql()).collect();
            servers.sort_by(|a, b| a.name.cmp(&b.name));
            let current = self.source_server.and_then(|id| ctx.server(id));
            let text = current.map_or(tr("Choose connection…"), |s| s.name.as_str());
            egui::ComboBox::from_id_salt("imp_source").selected_text(text).width(150.0).show_ui(ui, |ui| {
                for s in servers {
                    if ui.selectable_label(self.source_server == Some(s.id), &s.name).clicked() {
                        self.source_server = Some(s.id);
                        self.source_db.clear();
                        self.items.clear();
                    }
                }
            });
            let text = if self.source_db.is_empty() { tr("Choose database…") } else { self.source_db.as_str() };
            egui::ComboBox::from_id_salt("imp_source_db").selected_text(text).width(170.0).show_ui(ui, |ui| {
                for d in &self.source_dbs {
                    ui.selectable_value(&mut self.source_db, d.clone(), d);
                }
            });
            let ready = self.source_server.is_some() && !self.source_db.is_empty();
            if ui.add_enabled(ready, egui::Button::new(tr("Add a query…"))).on_hover_text(tr("Import the result of a SELECT")).clicked() {
                self.add_query();
            }
        });
    }

    fn add_query(&mut self) {
        let item = Item { include: true, query: "SELECT ".into(), target: "query_result".into(), ..Default::default() };
        self.items.insert(0, item);
        self.reset_sources();
        // Wait for the user to write the query before reading it.
        self.items[0].loaded = Some(Err(tr("Write the query, then press Read.").into()));
    }

    #[cfg(not(windows))]
    fn odbc_ui(&mut self, ui: &mut egui::Ui) {
        ui.label(tr("ODBC sources are available on Windows."));
    }

    #[cfg(windows)]
    fn odbc_ui(&mut self, ui: &mut egui::Ui) {
        use sqlvanta_core::io::odbc;
        ui.horizontal_wrapped(|ui| {
            egui::ComboBox::from_id_salt("imp_dsn").selected_text(tr("Data sources (DSN)")).width(170.0).show_ui(ui, |ui| {
                if self.odbc.dsns.is_empty() {
                    ui.label(tr("Press Refresh to list them"));
                }
                for (name, driver) in &self.odbc.dsns {
                    if ui.selectable_label(false, format!("{name}  ({driver})")).clicked() {
                        self.odbc.connect = odbc::attribute("DSN", name);
                    }
                }
            });
            if ui.button(tr("Refresh")).clicked() || self.odbc.dsns.is_empty() && ui.is_visible() && self.odbc.connect.is_empty() {
                match odbc::data_sources() {
                    Ok(d) => {
                        self.odbc.dsns = d
                            .into_iter()
                            .map(|d| (d.name, format!("{}, {}", d.driver, if d.system { tr("system") } else { tr("user") })))
                            .collect();
                    }
                    Err(e) => self.error = Some(e.to_string()),
                }
                if self.odbc.connect.is_empty() {
                    self.odbc.connect = "DSN=".into();
                }
            }
            if ui.button(tr("File DSN…")).clicked() {
                if let Some(p) = rfd::FileDialog::new().add_filter(tr("File DSN"), &["dsn"]).pick_file() {
                    self.odbc.connect = odbc::attribute("FILEDSN", &p.display().to_string());
                }
            }
            if ui.button(tr("Access or Excel file…")).clicked() {
                if let Some(p) = rfd::FileDialog::new().add_filter(tr("Access, Excel"), &["mdb", "accdb", "xls", "xlsx"]).pick_file() {
                    if let Some(c) = odbc::file_connection_string(&p.display().to_string()) {
                        self.odbc.connect = c;
                    }
                }
            }
            if ui.button(tr("ODBC administrator")).clicked() {
                if let Err(e) = std::process::Command::new("odbcad32.exe").spawn() {
                    self.error = Some(tr!("Cannot open the ODBC administrator: {e}", e = e));
                }
            }
        });
        ui.horizontal_wrapped(|ui| {
            ui.label(tr("Connection string"));
            ui.add(egui::TextEdit::singleline(&mut self.odbc.connect).desired_width(360.0));
            ui.label(tr("User"));
            ui.add(egui::TextEdit::singleline(&mut self.odbc.user).desired_width(100.0));
            ui.label(tr("Password"));
            ui.add(egui::TextEdit::singleline(&mut self.odbc.password).password(true).desired_width(100.0));
            let busy = self.odbc.task.is_some();
            if ui.add_enabled(!busy && !self.odbc.connect.trim().is_empty(), egui::Button::new(tr("Connect"))).clicked() {
                self.odbc.full = odbc::connection_string(&self.odbc.connect, &self.odbc.user, &self.odbc.password);
                let full = self.odbc.full.clone();
                self.error = None;
                self.odbc.task = Some(runtime::spawn(ui.ctx(), async move { odbc::open(&full).map_err(|e| e.to_string()) }));
            }
            if busy {
                ui.spinner();
            }
            let connected = self.odbc.source.is_some();
            if ui.add_enabled(connected, egui::Button::new(tr("Add a query…"))).clicked() {
                self.add_query();
            }
        });
    }

    fn items_ui(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            if ui.small_button(tr("All")).clicked() {
                self.items.iter_mut().for_each(|i| i.include = true);
            }
            if ui.small_button(tr("None")).clicked() {
                self.items.iter_mut().for_each(|i| i.include = false);
            }
        });
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            for (n, item) in self.items.iter_mut().enumerate() {
                ui.horizontal(|ui| {
                    ui.checkbox(&mut item.include, "");
                    let name = if !item.query.is_empty() {
                        "(query)".to_string()
                    } else if !item.sheet.is_empty() {
                        item.sheet.clone()
                    } else {
                        Path::new(&item.from).file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default()
                    };
                    if ui.selectable_label(self.current == n, name).clicked() {
                        self.current = n;
                    }
                });
            }
        });
    }

    fn item_ui(&mut self, ui: &mut egui::Ui, ctx: &AppCtx) {
        let n = self.current;
        let exists = self.items.get(n).is_some_and(|i| self.exists(i));
        let kind = self.kind;
        let loading = self.loading.as_ref().is_some_and(|l| l.0 == n);
        let Some(item) = self.items.get_mut(n) else {
            ui.label(RichText::new(tr("Choose a source above.")).color(theme::muted(ui)));
            return;
        };
        let mut reread = false;
        ui.horizontal_wrapped(|ui| {
            ui.label(tr("Target table"));
            if ui.add(egui::TextEdit::singleline(&mut item.target).desired_width(200.0)).changed() {
                (item.mapping, item.sql) = (Vec::new(), None);
            }
            egui::ComboBox::from_id_salt("imp_existing_table").selected_text(tr("Existing…")).width(90.0).show_ui(ui, |ui| {
                for t in &self.tables {
                    if ui.selectable_label(*t == item.target, t).clicked() {
                        item.target = t.clone();
                        (item.mapping, item.sql) = (Vec::new(), None);
                    }
                }
            });
            if exists {
                ui.label(tr("The table exists:"));
                let before = item.existing;
                egui::ComboBox::from_id_salt("imp_existing").selected_text(crate::i18n::tr_or(item.existing.label())).show_ui(ui, |ui| {
                    for e in Existing::ALL {
                        ui.selectable_value(&mut item.existing, e, crate::i18n::tr_or(e.label()));
                    }
                });
                if before != item.existing {
                    (item.mapping, item.sql) = (Vec::new(), None);
                }
            } else {
                ui.label(RichText::new(tr("new table")).color(theme::success()));
            }
            ui.checkbox(&mut item.structure_only, tr("Structure only"));
        });
        if kind != Kind::Files {
            if item.query.is_empty() {
                ui.horizontal(|ui| {
                    ui.label("WHERE");
                    let w = ui.add(egui::TextEdit::singleline(&mut item.where_clause).desired_width(420.0));
                    reread |= w.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    reread |= ui.button(tr("Read")).clicked();
                });
            } else {
                ui.add(egui::TextEdit::multiline(&mut item.query).code_editor().desired_rows(2).desired_width(f32::INFINITY));
                reread |= ui.button(tr("Read")).clicked();
            }
        }
        if reread {
            (item.loaded, item.design, item.sql, item.mapping) = (None, None, None, Vec::new());
            return;
        }
        if loading {
            ui.spinner();
            return;
        }
        let loaded = match &item.loaded {
            Some(Ok(l)) => l.clone(),
            Some(Err(e)) => {
                ui.colored_label(theme::danger(), e);
                return;
            }
            None => return,
        };
        let create_new = !exists || item.existing == Existing::Drop;
        if create_new {
            if item.design.is_none() || item.mapping.len() != loaded.columns.len() {
                item.design.get_or_insert_with(|| loaded.design.clone());
                if item.mapping.len() != loaded.columns.len() {
                    item.mapping = loaded.columns.iter().cloned().map(Some).collect();
                }
            }
        } else if item.mapping.len() != loaded.columns.len() {
            let by_position = kind == Kind::Files
                && !self.file.has_header
                && matches!(ImportFormat::from_path(&item.from), Some(ImportFormat::Csv | ImportFormat::Excel));
            let target = item.target.clone();
            match self.columns.get(&target) {
                Some(Ok(cols)) => item.mapping = auto_mapping(&loaded.columns, cols, by_position),
                Some(Err(e)) => {
                    ui.colored_label(theme::danger(), e);
                }
                None => {
                    if self.columns_task.is_none() {
                        let (s, db, t) = (self.server.session.clone(), self.database.clone(), target.clone());
                        let task = runtime::spawn(ui.ctx(), async move {
                            let mut c = s.conn().await.map_err(|e| e.to_string())?;
                            let cols = c.columns(&db, &t).await.map_err(|e| e.to_string())?;
                            Ok(cols.into_iter().map(|c| c.name).collect())
                        });
                        self.columns_task = Some((target, task));
                    }
                    ui.spinner();
                }
            }
        }
        let loaded = &loaded;
        let preview_height = (ui.available_height() * 0.38).clamp(90.0, 260.0);
        egui::Panel::bottom(egui::Id::unique("imp_preview_panel"))
            .resizable(true)
            .default_size(preview_height)
            .min_size(70.0)
            .show(ui, |ui| preview_ui(ui, loaded));
        egui::CentralPanel::default().show(ui, |ui| {
            if create_new {
                let dialect = self.server.session.dialect();
                let columns = loaded.columns.clone();
                self.design_ui(ui, ctx, n, &columns, dialect);
            } else {
                let cols = self.columns.get(&self.items[n].target).and_then(|c| c.as_ref().ok()).cloned().unwrap_or_default();
                mapping_ui(ui, &mut self.items[n].mapping, &loaded.columns, &cols);
            }
        });
    }

    /// Editable definition of the new table.
    fn design_ui(&mut self, ui: &mut egui::Ui, _ctx: &AppCtx, n: usize, source: &[String], dialect: Dialect) {
        let mysql = dialect == Dialect::MySql;
        let item = &mut self.items[n];
        let Some(design) = &mut item.design else { return };
        ui.horizontal(|ui| {
            ui.label(RichText::new(tr("New table")).strong());
            if mysql {
                ui.label(tr("Engine"));
                let text = if design.engine.is_empty() { tr("Server default") } else { design.engine.as_str() };
                egui::ComboBox::from_id_salt("imp_engine").selected_text(text).show_ui(ui, |ui| {
                    ui.selectable_value(&mut design.engine, String::new(), tr("Server default"));
                    for e in ["InnoDB", "MyISAM", "MEMORY", "Aria", "ARCHIVE"] {
                        ui.selectable_value(&mut design.engine, e.to_string(), e);
                    }
                });
            }
            let mut edit = item.sql.is_some();
            if ui.checkbox(&mut edit, tr("Edit CREATE TABLE")).changed() {
                item.sql = edit.then(|| self.sql_text.1.clone());
            }
            if !design.indexes.is_empty() || !design.foreign_keys.is_empty() {
                ui.label(tr!(
                    "{count} index(es), {count2} foreign key(s) come along",
                    count = design.indexes.len(),
                    count2 = design.foreign_keys.len()
                ));
            }
        });
        egui::ScrollArea::both().auto_shrink([false, false]).show(ui, |ui| {
            if let Some(sql) = &mut item.sql {
                ui.add(egui::TextEdit::multiline(sql).code_editor().desired_width(f32::INFINITY).desired_rows(8));
                return;
            }
            egui::Grid::new("imp_design").striped(true).spacing([8.0, 3.0]).show(ui, |ui| {
                let mut heads = vec![tr("Import"), tr("Column"), tr("Type"), tr("Length"), tr("Default"), "PK", tr("Not null")];
                if mysql {
                    heads.push(tr("Unsigned"));
                }
                heads.push(tr("Auto incr."));
                for h in heads {
                    ui.label(RichText::new(h).strong());
                }
                ui.end_row();
                for (i, c) in design.columns.iter_mut().enumerate() {
                    let mut on = item.mapping.get(i).is_some_and(Option::is_some);
                    if ui.checkbox(&mut on, "").changed() {
                        if let Some(m) = item.mapping.get_mut(i) {
                            *m = on.then(|| c.name.clone());
                        }
                    }
                    let text = |ui: &mut egui::Ui, v: &mut String, w: f32| {
                        ui.add_sized([w, ui.spacing().interact_size.y], egui::TextEdit::singleline(v)).changed()
                    };
                    if text(ui, &mut c.name, 150.0) && on {
                        item.mapping[i] = Some(c.name.clone());
                    }
                    text(ui, &mut c.data_type, 100.0);
                    text(ui, &mut c.length, 55.0);
                    text(ui, &mut c.default, 90.0);
                    ui.checkbox(&mut c.primary, "");
                    ui.checkbox(&mut c.not_null, "");
                    if mysql {
                        ui.checkbox(&mut c.unsigned, "");
                    }
                    ui.checkbox(&mut c.auto_increment, "");
                    ui.end_row();
                }
            });
            // The statement as it will be run.
            let (table, _) = design_for(design, source, &item.mapping);
            let key = format!("{table:?}|{}|{}|{:?}", self.database, item.target, self.server.id);
            if let Some((k, task)) = &mut self.sql_task {
                if let Some(r) = task.take() {
                    let text = r
                        .map(|v| v.join(";\n") + ";")
                        .unwrap_or_else(|e| format!("-- {}", sqlvanta_core::sql::comment_text(&e.to_string())));
                    self.sql_text = (k.clone(), text);
                    self.sql_task = None;
                }
            } else if self.sql_text.0 != key {
                let (s, db, name) = (self.server.session.clone(), self.database.clone(), item.target.clone());
                let task = runtime::spawn(ui.ctx(), async move {
                    let c = s.conn().await.map_err(|e| e.to_string())?;
                    table.create_sql(&c, &db, &name).map_err(|e| e.to_string())
                });
                self.sql_task = Some((key, task));
            }
            ui.add_space(6.0);
            ui.add(egui::TextEdit::multiline(&mut self.sql_text.1.as_str()).code_editor().desired_width(f32::INFINITY));
        });
    }

    fn bottom_ui(&mut self, ui: &mut egui::Ui, ctx: &AppCtx) {
        let dialect = self.server.session.dialect();
        let o = &mut self.options;
        if !o.mode.supported(dialect) {
            o.mode = ImportMode::Insert;
        }
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.label(tr("Rows"));
            egui::ComboBox::from_id_salt("imp_mode").selected_text(crate::i18n::tr_or(o.mode.label())).show_ui(ui, |ui| {
                for m in ImportMode::ALL {
                    ui.add_enabled_ui(m.supported(dialect), |ui| {
                        let item = ui.selectable_value(&mut o.mode, m, crate::i18n::tr_or(m.label()));
                        if let Some(note) = m.limit_note() {
                            item.on_disabled_hover_text(note);
                        }
                    });
                }
            });
            ui.label(tr("Batch"));
            ui.add(egui::DragValue::new(&mut o.batch_size).range(1..=10_000));
            ui.checkbox(&mut o.transaction, tr("All or nothing per table"));
            ui.add_enabled(!o.transaction, egui::Checkbox::new(&mut o.stop_on_error, tr("Stop on first error")));
            ui.checkbox(&mut o.disable_fk_checks, tr("Disable foreign key checks"));
        });
        let has_tables = self.kind != Kind::Files;
        if has_tables {
            ui.horizontal_wrapped(|ui| {
                ui.label(tr("Source rows after import"));
                let text = match self.action {
                    SourceAction::Keep => tr("Keep"),
                    SourceAction::Delete => tr("Delete them"),
                    SourceAction::Update(_) => tr("Update them"),
                };
                egui::ComboBox::from_id_salt("imp_action").selected_text(text).show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.action, SourceAction::Keep, tr("Keep"));
                    ui.selectable_value(&mut self.action, SourceAction::Delete, tr("Delete them"));
                    let update = matches!(self.action, SourceAction::Update(_));
                    if ui.selectable_label(update, tr("Update them")).clicked() {
                        self.action = SourceAction::Update(String::new());
                    }
                });
                if matches!(self.action, SourceAction::Update(_)) {
                    ui.label("SET");
                    ui.add(egui::TextEdit::singleline(&mut self.action_set).hint_text("imported = 1").desired_width(260.0));
                }
            });
        } else {
            self.action = SourceAction::Keep;
        }
        ui.horizontal(|ui| {
            if let Some(run) = &self.run {
                if ui.button(tr("Stop")).clicked() {
                    run.cancel.cancel();
                }
                let (n, total, table, p) = run.progress.lock().map(|g| g.clone()).unwrap_or_else(|p| p.into_inner().clone());
                ui.spinner();
                ui.label(tr!(
                    "{table} ({n}/{total}): {rows_read} rows read, {rows_affected} affected, {rows_failed} failed",
                    table = table,
                    n = n + 1,
                    total = total,
                    rows_read = p.rows_read,
                    rows_affected = p.rows_affected,
                    rows_failed = p.rows_failed
                ));
                return;
            }
            let blocked = self.blocked();
            let incomplete = matches!(&self.action, SourceAction::Update(_)) && self.action_set.trim().is_empty();
            if ui.add_enabled(blocked.is_none() && !incomplete, egui::Button::new(tr("⬇ Start import"))).clicked() {
                let destructive = self.action != SourceAction::Keep
                    || self.options.mode == ImportMode::Replace
                    || self.items.iter().any(|i| i.include && self.exists(i) && matches!(i.existing, Existing::Drop | Existing::Truncate));
                if destructive {
                    self.ask = true;
                } else {
                    let egui_ctx = ui.ctx().clone();
                    self.start(&egui_ctx, ctx);
                }
            }
            if let Some(why) = blocked {
                ui.label(RichText::new(why).color(theme::muted(ui)));
            }
        });
        if !self.report.is_empty() {
            report_ui(ui, &self.report);
        }
    }

    /// Exactly what the import will destroy.
    fn warning(&self) -> String {
        let mut lines = Vec::new();
        for i in self.items.iter().filter(|i| i.include && self.exists(i)) {
            match i.existing {
                Existing::Drop => lines.push(tr!("Table '{target}' is dropped and created again.", target = i.target)),
                Existing::Truncate => lines.push(tr!("All rows of table '{target}' are deleted first.", target = i.target)),
                _ => {}
            }
        }
        if self.options.mode == ImportMode::Replace {
            lines.push(tr("Rows with the same key as an imported row are replaced.").into());
        }
        match self.action {
            SourceAction::Delete => lines.push(tr("The imported rows are DELETED FROM THE SOURCE.").into()),
            SourceAction::Update(_) => {
                lines.push(tr!("The imported rows of the SOURCE are updated: SET {action_set}", action_set = self.action_set))
            }
            SourceAction::Keep => {}
        }
        tr!(
            "Target: database '{database}' on {name}.\n{lines}\nThis cannot be undone.",
            database = self.database,
            name = self.server.name,
            lines = lines.join("\n")
        )
    }
}

fn mapping_ui(ui: &mut egui::Ui, mapping: &mut [Option<String>], source: &[String], target: &[String]) {
    ui.label(RichText::new(tr("Column mapping")).strong());
    egui::ScrollArea::vertical().id_salt("imp_map").auto_shrink([false, false]).show(ui, |ui| {
        egui::Grid::new("imp_map_grid").striped(true).num_columns(3).spacing([14.0, 4.0]).show(ui, |ui| {
            for (i, (src, slot)) in source.iter().zip(mapping).enumerate() {
                ui.label(src);
                ui.label("➡");
                let text = slot.clone().unwrap_or_else(|| tr("(skip)").into());
                egui::ComboBox::from_id_salt(("imp_col", i)).selected_text(text).width(200.0).show_ui(ui, |ui| {
                    ui.selectable_value(slot, None, tr("(skip)"));
                    for t in target {
                        ui.selectable_value(slot, Some(t.clone()), t);
                    }
                });
                ui.end_row();
            }
        });
    });
}

fn preview_ui(ui: &mut egui::Ui, loaded: &Loaded) {
    ui.label(RichText::new(tr!("Preview (first {count} rows)", count = loaded.preview.len())).strong());
    if loaded.columns.is_empty() {
        return;
    }
    let h = 20.0;
    egui::ScrollArea::horizontal().id_salt("imp_preview_scroll").show(ui, |ui| {
        TableBuilder::new(ui)
            .id_salt("imp_preview")
            .striped(true)
            .columns(Column::initial(110.0).at_least(50.0).clip(true).resizable(true), loaded.columns.len())
            .header(h, |mut row| {
                for c in &loaded.columns {
                    row.col(|ui| {
                        ui.strong(c);
                    });
                }
            })
            .body(|body| {
                body.rows(h, loaded.preview.len(), |mut row| {
                    let r = &loaded.preview[row.index()];
                    for i in 0..loaded.columns.len() {
                        row.col(|ui| match r.values.get(i) {
                            Some(c) if !c.is_null() => {
                                ui.label(c.display().chars().take(120).collect::<String>());
                            }
                            _ => {
                                ui.label(RichText::new("NULL").italics().color(theme::muted(ui)));
                            }
                        });
                    }
                });
            });
    });
}

fn report_ui(ui: &mut egui::Ui, report: &[(String, Result<ImportReport, String>)]) {
    egui::ScrollArea::vertical().id_salt("imp_report").max_height(130.0).auto_shrink([false, true]).show(ui, |ui| {
        for (table, r) in report {
            match r {
                Err(e) => {
                    ui.colored_label(theme::danger(), format!("{table}: {e}"));
                }
                Ok(r) => {
                    let state = if r.cancelled {
                        tr(" (stopped)")
                    } else if r.rolled_back {
                        tr(" (rolled back)")
                    } else if r.aborted {
                        tr(" (stopped at the first error)")
                    } else {
                        ""
                    };
                    let colour = if r.ok() { theme::success() } else { theme::warning() };
                    let created = if r.created { tr("created, ") } else { "" };
                    ui.colored_label(
                        colour,
                        tr!(
                            "{table}: {created}{rows_read} rows read, {rows_affected} affected, {rows_failed} failed{state} {note}",
                            table = table,
                            created = created,
                            rows_read = r.rows_read,
                            rows_affected = r.rows_affected,
                            rows_failed = r.rows_failed,
                            state = state,
                            note = r.note
                        ),
                    );
                    for e in &r.errors {
                        ui.colored_label(theme::danger(), tr!("    line {line}: {message}", line = e.line, message = e.message));
                    }
                }
            }
        }
    });
}

impl TabView for ImportTab {
    fn title(&self) -> String {
        match &self.preset {
            Some(t) => tr!("Import · {t}", t = t),
            None => tr!("Import · {database}", database = if self.database.is_empty() { &self.server.name } else { &self.database }),
        }
    }
    fn icon(&self) -> crate::icons::Icon {
        crate::icons::Icon::DbImport
    }
    fn busy(&mut self) -> bool {
        self.run.as_mut().is_some_and(|r| r.task.working())
    }
    fn server(&self) -> Option<Uuid> {
        Some(self.server.id)
    }
    fn dirty(&self) -> bool {
        self.run.is_some()
    }

    fn ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        let egui_ctx = ui.ctx().clone();
        self.update(&egui_ctx, ctx);
        if self.refresh {
            self.refresh = false;
            ctx.push(Action::Refresh { server: self.server.id, database: Some(self.database.clone()) });
        }
        if self.run.is_some() || self.loading.is_some() {
            egui_ctx.request_repaint_after(std::time::Duration::from_millis(200));
        }
        let busy = self.run.is_some();
        egui::Panel::top(egui::Id::unique("imp_top")).show(ui, |ui| {
            ui.add_enabled_ui(!busy, |ui| {
                self.target_ui(ui, ctx);
                self.source_ui(ui, ctx);
            });
            if let Some(e) = &self.error {
                ui.colored_label(theme::danger(), e);
            }
            ui.add_space(2.0);
        });
        egui::Panel::bottom(egui::Id::unique("imp_bottom")).show(ui, |ui| self.bottom_ui(ui, ctx));
        if self.items.len() > 1 {
            egui::Panel::left(egui::Id::unique("imp_items")).resizable(true).default_size(190.0).show(ui, |ui| self.items_ui(ui));
        }
        egui::CentralPanel::default().show(ui, |ui| {
            ui.add_enabled_ui(!busy, |ui| self.item_ui(ui, ctx));
        });

        if self.ask {
            let mut decision = None;
            let response = egui::Modal::new(egui::Id::unique("imp_confirm")).show(&egui_ctx, |ui| {
                ui.set_max_width(460.0);
                ui.heading(tr("Run the import?"));
                ui.label(self.warning());
                ui.horizontal(|ui| {
                    if ui.button(RichText::new(tr("Import")).color(theme::danger())).clicked() {
                        decision = Some(true);
                    }
                    if ui.button(tr("Cancel")).clicked() {
                        decision = Some(false);
                    }
                });
            });
            if response.should_close() {
                decision.get_or_insert(false);
            }
            if let Some(go) = decision {
                self.ask = false;
                if go {
                    self.start(&egui_ctx, ctx);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlvanta_core::db::ddl::{IndexDef, IndexPart};
    use sqlvanta_core::io::import::NewColumn;

    #[test]
    fn one_item_per_file_or_sheet() {
        let none = |_: &Path| Vec::new();
        let items = file_items(&[PathBuf::from("a/cities.csv")], none, Some("towns"));
        assert_eq!((items[0].target.as_str(), items.len()), ("towns", 1));
        let two = |_: &Path| vec!["One".to_string(), "Two".to_string()];
        let items = file_items(&[PathBuf::from("book.xlsx")], two, Some("towns"));
        assert_eq!(items.iter().map(|i| i.target.as_str()).collect::<Vec<_>>(), ["One", "Two"]);
    }

    #[test]
    fn renames_and_skips_follow_into_indexes() {
        let column = |n: &str| NewColumn { name: n.into(), ..Default::default() };
        let index = |c: &str| IndexDef {
            name: format!("ix_{c}"),
            parts: vec![IndexPart { column: c.into(), ..Default::default() }],
            ..Default::default()
        };
        let mut design = NewTable { columns: vec![column("a2"), column("b")], ..Default::default() };
        design.indexes = vec![index("a"), index("b")];
        let source = ["a".to_string(), "b".to_string()];
        let (t, map) = design_for(&design, &source, &[Some("a2".into()), None]);
        assert_eq!(t.columns.len(), 1);
        assert_eq!(map, [(0, "a2".to_string())]);
        assert_eq!(t.indexes.len(), 1);
        assert_eq!(t.indexes[0].parts[0].column, "a2");
    }

    #[test]
    fn a_file_becomes_a_new_table_and_refills_it() {
        use sqlvanta_core::engine::Session;
        use sqlvanta_core::profile::{ConnectionProfile, EngineKind};
        let dir = tempfile_dir();
        let csv = dir.join("towns.csv");
        std::fs::write(&csv, "id,town\n1,Pune\n2,Kochi\n").unwrap();
        let db = dir.join("t.db");
        let _ = std::fs::remove_file(&db);
        let profile = ConnectionProfile { engine: EngineKind::Sqlite, host: db.display().to_string(), ..Default::default() };
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let target = Arc::new(Session::connect(profile, None).await.unwrap());
            let spec = SourceSpec::File { path: csv.clone(), opts: FileOptions::default() };
            let mut item = file_item(&csv.display().to_string(), "", "towns".into());
            item.existing = Existing::Truncate;
            for exists in [false, true] {
                let plan = Plan {
                    target: target.clone(),
                    database: "main".into(),
                    jobs: vec![(item.clone(), spec.clone(), exists)],
                    options: ImportOptions::default(),
                    action: SourceAction::Keep,
                };
                let zero = ImportProgress { rows_read: 0, rows_affected: 0, rows_failed: 0 };
                let progress = Arc::new(Mutex::new((0, 0, String::new(), zero)));
                let out = run_all(plan, CancelToken::new(), progress, egui::Context::default()).await;
                let report = out[0].1.as_ref().unwrap();
                assert!(report.ok(), "{report:?}");
                assert_eq!((report.created, report.rows_affected), (!exists, 2));
            }
            // Every column skipped is an error, not a silent match by name.
            item.mapping = vec![None, None];
            let cancel = CancelToken::new();
            let plan =
                Plan { target, database: "main".into(), jobs: Vec::new(), options: ImportOptions::default(), action: SourceAction::Keep };
            let r = run_one(&plan, &item, &spec, true, &cancel, &mut |_| {}, &mut Vec::new()).await;
            assert_eq!(r.unwrap_err(), "No column is mapped");
        });
        let _ = std::fs::remove_dir_all(dir);
    }

    fn tempfile_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("sqlvanta-import-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_saved_setup_holds_no_connection_string() {
        let text = serde_json::to_string(&Setup::default()).unwrap();
        assert!(!text.contains("connect\"") && !text.contains("password"));
    }
}
