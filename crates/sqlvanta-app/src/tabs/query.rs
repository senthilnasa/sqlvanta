//! SQL query tab: editor on top; numbered tabs below with the results,
//! profiler, messages, table data, info and history.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use egui::{Key, Modifiers, RichText};
use sqlvanta_core::complete::{complete, SchemaCatalog, SuggestionKind};
use sqlvanta_core::config::StartTab;
use sqlvanta_core::db::data::RowChange;
use sqlvanta_core::db::{CancelToken, ExecOptions, ResultSet, StatementOutcome};
use sqlvanta_core::engine::Connection;
use sqlvanta_core::engine::Dialect;
use sqlvanta_core::profile::EngineKind;
use sqlvanta_core::snippets::{self, SnippetStore};
use sqlvanta_core::sql::{classify, split_statements, StatementKind};
use sqlvanta_core::store::{HistoryEntry, Recent, SavedTab};
use tokio::sync::Mutex;
use uuid::Uuid;

use super::info::InfoPane;
use super::table::{copy_menu, footer_strip, next_view, TableTab};
use super::{Action, AppCtx, Cmd, ServerHandle, TabStatus, TabView};
use crate::export::{ExportJob, ExportSource};
use crate::icons::Icon;
use crate::runtime::{self, Task};
use crate::theme;
use crate::widgets::data::{self, DataAct, DataOpts, DataView, Paging};
use crate::widgets::editor::{self, CompletionItem, Completions, EditorState};
use crate::widgets::strip::{strip, StripEvent, StripTab};

type SharedConn = Arc<Mutex<Option<Connection>>>;

struct RunResult {
    outcomes: Vec<StatementOutcome>,
    database: Option<String>,
    reconnected: bool,
    elapsed: Duration,
}

#[derive(PartialEq, Clone, Copy)]
enum Bottom {
    Result(usize),
    Plan,
    Messages,
    TableData,
    Info,
    History,
}

/// Which messages are listed.
#[derive(PartialEq, Clone, Copy)]
enum MessageFilter {
    All,
    Errors,
    Warnings,
    Success,
}

/// A table some result columns come from, with all of its key columns found.
struct Source {
    schema: String,
    table: String,
    keys: Vec<String>,
}

/// One result set on screen.
struct ResultItem {
    stmt: usize,
    sql: String,
    rs: Arc<ResultSet>,
    view: DataView,
    sources: Vec<Source>,
    source: Option<usize>,
    paging: Paging,
    page_task: Task<Result<ResultSet, String>>,
    save_task: Task<Result<String, String>>,
}

impl ResultItem {
    fn new(stmt: usize, sql: String, rs: ResultSet, rows: u64) -> Self {
        Self {
            stmt,
            sources: sources_of(&rs),
            sql,
            rs: Arc::new(rs),
            view: DataView::default(),
            source: None,
            paging: Paging { limit: true, first: 0, rows },
            page_task: Task::idle(),
            save_task: Task::idle(),
        }
    }

    /// Table column behind each result column of the chosen source.
    fn names(&self) -> Vec<Option<String>> {
        let src = self.source.and_then(|i| self.sources.get(i));
        self.rs
            .columns
            .iter()
            .map(|c| src.filter(|s| s.table == c.org_table && s.schema == c.schema && !c.org_name.is_empty()).map(|_| c.org_name.clone()))
            .collect()
    }

    fn changes(&self) -> Vec<RowChange> {
        let Some(s) = self.source.and_then(|i| self.sources.get(i)) else { return Vec::new() };
        data::build_changes(&self.rs, &self.view.edits, &self.names(), &s.keys, false)
    }
}

fn sources_of(rs: &ResultSet) -> Vec<Source> {
    let mut out: Vec<Source> = Vec::new();
    for c in rs.columns.iter().filter(|c| c.primary_key && !c.org_table.is_empty() && !c.org_name.is_empty()) {
        match out.iter_mut().find(|s| s.table == c.org_table && s.schema == c.schema) {
            Some(s) if !s.keys.contains(&c.org_name) => s.keys.push(c.org_name.clone()),
            Some(_) => {}
            None => out.push(Source { schema: c.schema.clone(), table: c.org_table.clone(), keys: vec![c.org_name.clone()] }),
        }
    }
    out
}

/// `sql` with a page appended, when it is a plain SELECT without its own
/// LIMIT; `None` when paging it is not safe.
pub fn paged_sql(sql: &str, p: Paging, dialect: Dialect) -> Option<String> {
    let body = sql.trim().trim_end_matches(';').trim_end();
    if matches!(dialect, Dialect::SqlServer) {
        return None;
    }
    let words: Vec<String> =
        body.split(|c: char| !c.is_alphanumeric() && c != '_').filter(|w| !w.is_empty()).map(|w| w.to_ascii_uppercase()).collect();
    let bad = ["LIMIT", "INTO", "FOR", "PROCEDURE", "FETCH", "OFFSET", "LOCK"];
    if words.first().map(String::as_str) != Some("SELECT") || words.iter().any(|w| bad.contains(&w.as_str())) {
        return None;
    }
    Some(if p.limit { format!("{body}\nLIMIT {} OFFSET {}", p.rows, p.first) } else { body.to_string() })
}

pub struct QueryTab {
    id: Uuid,
    server: ServerHandle,
    title: String,
    pub sql: String,
    editor: EditorState,
    conn: SharedConn,
    conn_id: Arc<std::sync::atomic::AtomicU64>,
    pub database: Option<String>,
    databases: Vec<String>,
    db_task: Task<Vec<String>>,
    run: Task<RunResult>,
    cancel: CancelToken,
    started: Option<Instant>,
    outcomes: Vec<StatementOutcome>,
    results: Vec<ResultItem>,
    /// Make the next result editable (Execute and edit).
    edit_next: bool,
    /// The session holds state a reconnect would lose (transaction, SET...).
    stateful: bool,
    messages: MessageFilter,
    table: Option<TableTab>,
    info: InfoPane,
    preview: Option<String>,
    focus_results: bool,
    bottom: Bottom,
    plan: Option<Result<ResultSet, String>>,
    plan_json: Option<String>,
    plan_task: Task<(Result<ResultSet, String>, Option<String>)>,
    file: Option<PathBuf>,
    saved_sql: String,
    confirm: Option<(String, Vec<String>)>,
    history_filter: String,
    split: f32,
    catalog: Arc<std::sync::Mutex<SchemaCatalog>>,
    catalog_task: Task<()>,
    catalog_loaded: Arc<std::sync::Mutex<std::collections::BTreeSet<String>>>,
    catalog_names_added: bool,
    snippet_entries: Option<Arc<Vec<SnippetEntry>>>,
    last_elapsed: Option<Duration>,
    /// Set on the first frame, for work started outside drawing.
    egui: Option<egui::Context>,
    /// The preferred lower tab has been applied.
    started_tab: bool,
    last_ping: Instant,
    ping: Task<()>,
}

impl QueryTab {
    pub fn new(server: ServerHandle, database: Option<String>, sql: String, n: usize) -> Self {
        Self {
            id: Uuid::new_v4(),
            title: format!("Query {n}"),
            server,
            saved_sql: sql.clone(),
            sql,
            editor: EditorState::default(),
            conn: Arc::new(Mutex::new(None)),
            conn_id: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            database,
            databases: Vec::new(),
            db_task: Task::idle(),
            run: Task::idle(),
            cancel: CancelToken::new(),
            started: None,
            outcomes: Vec::new(),
            results: Vec::new(),
            edit_next: false,
            stateful: false,
            messages: MessageFilter::All,
            table: None,
            info: InfoPane::default(),
            preview: None,
            focus_results: false,
            bottom: Bottom::Messages,
            plan: None,
            plan_json: None,
            plan_task: Task::idle(),
            file: None,
            confirm: None,
            history_filter: String::new(),
            split: 0.45,
            catalog: Arc::default(),
            catalog_task: Task::idle(),
            catalog_loaded: Arc::default(),
            catalog_names_added: false,
            snippet_entries: None,
            last_elapsed: None,
            egui: None,
            started_tab: false,
            last_ping: Instant::now(),
            ping: Task::idle(),
        }
    }

    pub fn with_file(mut self, path: PathBuf, sql: String) -> Self {
        self.title = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| self.title.clone());
        self.sql = sql.clone();
        self.saved_sql = sql;
        self.file = Some(path);
        self
    }

    /// A tab of a saved session. A file keeps its saved text from disk, so
    /// unsaved changes stay marked.
    pub fn restore(server: ServerHandle, saved: SavedTab, n: usize) -> Self {
        let mut tab = Self::new(server, saved.database, saved.sql, n);
        tab.saved_sql = saved.file.as_ref().and_then(|p| std::fs::read_to_string(p).ok()).unwrap_or_default();
        tab.file = saved.file;
        if !saved.title.is_empty() {
            tab.title = saved.title;
        }
        tab
    }

    fn running(&self) -> bool {
        self.run.is_running()
    }

    /// Text to run: selection, else the statement at the cursor (`current`),
    /// else everything.
    fn target_sql(&self, current: bool) -> (String, usize) {
        if let Some(sel) = &self.editor.selection {
            if let Some(s) = self.sql.get(sel.clone()) {
                if !s.trim().is_empty() {
                    return (s.to_string(), sel.start);
                }
            }
        }
        if current {
            if let Some(st) = sqlvanta_core::sql::splitter::statement_at(&self.sql, self.editor.cursor) {
                return (st.sql.clone(), st.start);
            }
        }
        (self.sql.clone(), 0)
    }

    fn request_run(&mut self, ctx: &mut AppCtx, egui_ctx: &egui::Context, current: bool) {
        if self.running() {
            return;
        }
        if self.results.iter().any(|r| r.view.dirty()) {
            ctx.toasts.warn("Save or cancel your changes in the result grid first.");
            return;
        }
        let (sql, offset) = self.target_sql(current);
        if sql.trim().is_empty() {
            return;
        }
        if ctx.settings.confirm_destructive {
            let dangers: Vec<String> = split_statements(&sql)
                .iter()
                .filter_map(|s| classify(&s.sql).1.map(|d| format!("{} — {}", first_line(&s.sql), d.reason)))
                .collect();
            if !dangers.is_empty() {
                self.confirm = Some((sql, dangers));
                let _ = offset;
                return;
            }
        }
        self.start_run(ctx, egui_ctx, sql, offset);
    }

    fn start_run(&mut self, ctx: &mut AppCtx, egui_ctx: &egui::Context, sql: String, offset: usize) {
        let session = self.server.session.clone();
        let conn = self.conn.clone();
        let conn_id = self.conn_id.clone();
        let db = self.database.clone();
        let opts = ExecOptions {
            row_limit: ctx.settings.result_row_limit,
            stop_on_error: ctx.settings.stop_on_error,
            read_only: session.profile().read_only,
        };
        let timeout = ctx.settings.query_timeout_secs;
        self.cancel.reset();
        let cancel = self.cancel.clone();
        self.started = Some(Instant::now());
        self.editor.error_range = None;
        let first = split_statements(&sql).first().map(|s| classify(&s.sql).0);
        let safe_retry = !self.stateful && first == Some(StatementKind::Query);
        self.run = runtime::spawn(egui_ctx, async move {
            let t0 = Instant::now();
            let mut guard = conn.lock().await;
            let mut reconnected = false;
            if guard.is_none() {
                match session.dedicated(timeout).await {
                    Ok(mut c) => {
                        if let Some(d) = &db {
                            let _ = c.use_database(d).await;
                        }
                        conn_id.store(c.id(), std::sync::atomic::Ordering::SeqCst);
                        *guard = Some(c);
                    }
                    Err(e) => {
                        return RunResult {
                            outcomes: vec![error_outcome(&sql, &e.to_string())],
                            database: db,
                            reconnected,
                            elapsed: t0.elapsed(),
                        }
                    }
                }
            }
            let c = guard.as_mut().unwrap();
            let mut outcomes = c.execute_script(&sql, &opts, &cancel, |_, _| {}).await;
            // Retry once on a dropped connection, but only when that cannot
            // repeat a change or silently lose a transaction or settings.
            let lost = outcomes
                .first()
                .map(|o| o.error.as_deref().map(|e| e.contains("connection was lost") || e.contains("Not connected")).unwrap_or(false));
            if lost == Some(true) && !safe_retry {
                *guard = None;
                if let Some(o) = outcomes.first_mut() {
                    let e = o.error.get_or_insert_default();
                    e.push_str(" Nothing was run again, because the session may have had an open transaction or settings. Check your data, then run it once more.");
                }
            } else if lost == Some(true) {
                if let Ok(mut fresh) = session.dedicated(timeout).await {
                    if let Some(d) = &db {
                        let _ = fresh.use_database(d).await;
                    }
                    conn_id.store(fresh.id(), std::sync::atomic::Ordering::SeqCst);
                    outcomes = fresh.execute_script(&sql, &opts, &cancel, |_, _| {}).await;
                    *guard = Some(fresh);
                    reconnected = true;
                } else {
                    *guard = None;
                }
            }
            for o in &mut outcomes {
                o.start += offset;
                o.end += offset;
            }
            let database = match guard.as_mut() {
                Some(c) => c.current_database().await.ok().flatten().or(db),
                None => db,
            };
            RunResult { outcomes, database, reconnected, elapsed: t0.elapsed() }
        });
    }

    fn finish_run(&mut self, ctx: &mut AppCtx, r: RunResult) {
        self.started = None;
        self.last_elapsed = Some(r.elapsed);
        if r.reconnected {
            ctx.toasts.warn("The connection was lost and has been re-established.");
            self.stateful = false;
        }
        if r.database != self.database {
            self.database = r.database.clone();
        }
        let conn_name = self.server.name.clone();
        for o in &r.outcomes {
            let rows = if o.result_sets.is_empty() { o.affected_rows } else { o.result_sets.iter().map(|s| s.total_rows).sum() };
            let _ = ctx.history.push(HistoryEntry {
                at: chrono::Utc::now(),
                connection: conn_name.clone(),
                database: self.database.clone().unwrap_or_default(),
                sql: o.sql.clone(),
                duration_ms: o.duration.as_millis() as u64,
                ok: o.ok(),
                rows,
            });
        }
        let ddl = r.outcomes.iter().any(|o| o.ok() && matches!(classify(&o.sql).0, StatementKind::Ddl));
        if ddl {
            self.refresh_catalog();
            ctx.push(Action::Refresh { server: self.server.id, database: self.database.clone() });
        }
        if let Some(err) = r.outcomes.iter().find(|o| !o.ok()) {
            self.editor.error_range = Some(err.start..err.end);
            self.editor.set_cursor(err.start);
        }
        self.stateful |= r.outcomes.iter().any(|o| {
            let up = o.sql.trim_start().to_ascii_uppercase();
            classify(&o.sql).0 == StatementKind::Transaction || up.starts_with("SET ") || up.contains("TEMPORARY")
        });
        self.outcomes = r.outcomes;
        let rows = ctx.settings.page_size as u64;
        self.results.clear();
        for (i, o) in self.outcomes.iter_mut().enumerate() {
            for rs in std::mem::take(&mut o.result_sets) {
                let mut it = ResultItem::new(i, o.sql.clone(), rs, rows);
                if std::mem::take(&mut self.edit_next) {
                    it.source = (!it.sources.is_empty()).then_some(0);
                    if it.source.is_none() {
                        ctx.toasts.warn("This result cannot be edited: it needs a table's primary key columns.");
                    }
                }
                self.results.push(it);
            }
        }
        self.edit_next = false;
        if ctx.settings.auto_profile {
            let last = self.outcomes.iter().rev().find(|o| o.ok() && classify(&o.sql).0 == StatementKind::Query);
            if let (Some(sql), Some(egui)) = (last.map(|o| o.sql.clone()), &self.egui) {
                let egui = egui.clone();
                self.explain_sql(&egui, sql);
            }
        }
        let has_error = self.outcomes.iter().any(|o| !o.ok());
        self.bottom = if !has_error && !self.results.is_empty() { Bottom::Result(0) } else { Bottom::Messages };
        self.started_tab = true;
        self.focus_results = !ctx.settings.keep_editor_focus && matches!(self.bottom, Bottom::Result(_));
    }

    fn cancel_run(&mut self) {
        self.cancel.cancel();
        let id = self.conn_id.load(std::sync::atomic::Ordering::SeqCst);
        let session = self.server.session.clone();
        if id > 0 {
            runtime::detach(async move {
                if let Err(e) = session.cancel(id).await {
                    tracing::warn!("cancel failed: {e}");
                }
            });
        }
    }

    fn explain(&mut self, egui_ctx: &egui::Context) {
        let (sql, _) = self.target_sql(true);
        self.bottom = Bottom::Plan;
        self.explain_sql(egui_ctx, sql);
    }

    /// Fill the Profiler tab with the plan of `sql`.
    fn explain_sql(&mut self, egui_ctx: &egui::Context, sql: String) {
        let sql = sql.trim().trim_end_matches(';').to_string();
        if sql.is_empty() {
            return;
        }
        let session = self.server.session.clone();
        let db = self.database.clone();
        self.plan = None;
        self.plan_task = runtime::spawn(egui_ctx, async move {
            let mut c = match session.conn().await {
                Ok(c) => c,
                Err(e) => return (Err(e.to_string()), None),
            };
            if let Some(d) = &db {
                let _ = c.use_database(d).await;
            }
            let table = c.explain(&sql).await.map_err(|e| e.to_string());
            let json = c.explain_json(&sql).await.ok();
            (table, json)
        });
    }

    /// Load the schema of the current database and of any database the SQL
    /// refers to, one at a time, in the background.
    fn load_catalog(&mut self, egui_ctx: &egui::Context) {
        if self.catalog_task.is_running() {
            return;
        }
        if !self.databases.is_empty() && !self.catalog_names_added {
            self.catalog_names_added = true;
            let mut cat = self.catalog.lock().unwrap();
            for d in &self.databases {
                cat.add_database(d);
            }
        }
        let mut wanted: Vec<String> = Vec::new();
        if let Some(d) = &self.database {
            wanted.push(d.clone());
        }
        for d in referenced_databases(&self.sql, &self.databases) {
            if !wanted.contains(&d) {
                wanted.push(d);
            }
        }
        let next = {
            let loaded = self.catalog_loaded.lock().unwrap();
            wanted.into_iter().find(|d| !loaded.contains(d))
        };
        let Some(db) = next else { return };
        self.catalog_loaded.lock().unwrap().insert(db.clone());
        let session = self.server.session.clone();
        let target = self.catalog.clone();
        self.catalog_task = runtime::spawn(egui_ctx, async move {
            if let Ok(mut c) = session.conn().await {
                let objects = c.list_objects(&db).await;
                let columns = c.all_columns(&db).await.unwrap_or_default();
                if let Ok(objects) = objects {
                    target.lock().unwrap().add_objects(&db, &objects, &columns);
                }
            }
        });
    }

    /// Forget the cached schema so it is reloaded (after DDL or on demand).
    fn refresh_catalog(&mut self) {
        self.catalog_loaded.lock().unwrap().clear();
        let mut cat = self.catalog.lock().unwrap();
        *cat = SchemaCatalog::new();
        self.catalog_names_added = false;
    }

    fn save(&mut self, ctx: &mut AppCtx, save_as: bool) {
        let path = if save_as || self.file.is_none() {
            rfd::FileDialog::new()
                .add_filter("SQL", &["sql"])
                .set_file_name(format!("{}.sql", self.title.trim_end_matches(".sql")))
                .save_file()
        } else {
            self.file.clone()
        };
        if let Some(p) = path {
            match std::fs::write(&p, &self.sql) {
                Ok(()) => {
                    self.title = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    Recent::add(ctx.data_dir, false, &p);
                    self.file = Some(p);
                    self.saved_sql = self.sql.clone();
                    ctx.toasts.success("Saved");
                }
                Err(e) => ctx.toasts.error(format!("Cannot save: {e}")),
            }
        }
    }
}

fn first_line(s: &str) -> String {
    let l = s.lines().next().unwrap_or("");
    if l.chars().count() > 70 {
        format!("{}…", l.chars().take(70).collect::<String>())
    } else {
        l.to_string()
    }
}

fn error_outcome(sql: &str, err: &str) -> StatementOutcome {
    StatementOutcome {
        sql: first_line(sql),
        line: 1,
        start: 0,
        end: 0,
        duration: Duration::ZERO,
        result_sets: vec![],
        affected_rows: 0,
        last_insert_id: None,
        warnings: 0,
        info: String::new(),
        error: Some(err.to_string()),
        error_code: None,
    }
}

/// Database names referenced as `db.` qualifiers in `sql` (matched
/// case-insensitively against `databases`, returned with server casing).
pub fn referenced_databases(sql: &str, databases: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let bytes: Vec<char> = sql.chars().collect();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if c.is_alphanumeric() || c == '_' || c == '`' || c == '"' || c == '[' {
            let start = i;
            while i < bytes.len() && (bytes[i].is_alphanumeric() || bytes[i] == '_' || matches!(bytes[i], '`' | '"' | '[' | ']' | '$')) {
                i += 1;
            }
            if i < bytes.len() && bytes[i] == '.' {
                let word: String = bytes[start..i].iter().collect();
                let word = word.trim_matches(|c| matches!(c, '`' | '"' | '[' | ']')).to_string();
                if let Some(d) = databases.iter().find(|d| d.eq_ignore_ascii_case(&word)) {
                    if !out.contains(d) {
                        out.push(d.clone());
                    }
                }
            }
        } else {
            i += 1;
        }
    }
    out
}

/// Editor popup tag for a suggestion kind.
pub fn kind_tag(kind: SuggestionKind) -> &'static str {
    match kind {
        SuggestionKind::Keyword => "keyword",
        SuggestionKind::Database => "database",
        SuggestionKind::Table => "table",
        SuggestionKind::View => "view",
        SuggestionKind::Column => "column",
        SuggestionKind::Function => "function",
        SuggestionKind::Snippet => "snippet",
    }
}

/// A snippet usable for prefix completion: `(prefix, name, expanded sql)`.
pub type SnippetEntry = (String, String, String);

/// Snippets (applicable to `engine`) reduced to what completion needs.
pub fn snippet_entries(store: &SnippetStore, engine: EngineKind) -> Vec<SnippetEntry> {
    let empty = std::collections::BTreeMap::new();
    store
        .all(Some(engine))
        .into_iter()
        .filter(|s| !s.prefix.is_empty())
        .map(|s| (s.prefix.clone(), s.name.clone(), snippets::expand(&s.sql, &empty)))
        .collect()
}

/// Schema-aware completion merged with snippet prefixes, mapped to the
/// editor's types.
pub fn complete_sql(
    catalog: &SchemaCatalog,
    snippets: &[SnippetEntry],
    sql: &str,
    cursor: usize,
    db: Option<&str>,
    dialect: Dialect,
) -> Completions {
    let cursor = cursor.min(sql.len());
    let mut c = complete(catalog, sql, cursor, db, dialect);
    let start = c.replace_start.min(cursor);
    let word = &sql[start..cursor];
    let after_dot = sql[..start].trim_end().ends_with('.');
    let mut items: Vec<CompletionItem> = Vec::new();
    let mut tail: Vec<CompletionItem> = Vec::new();
    if !word.is_empty() && !after_dot {
        let w = word.to_lowercase();
        for (prefix, name, body) in snippets {
            let p = prefix.to_lowercase();
            if p.starts_with(&w) {
                let item = CompletionItem { label: prefix.clone(), insert: body.clone(), detail: name.clone(), kind: "snippet" };
                if p == w {
                    items.push(item);
                } else {
                    tail.push(item);
                }
            }
        }
    }
    items.extend(c.items.drain(..).map(|s| CompletionItem {
        label: s.label,
        insert: s.insert_text,
        detail: s.detail,
        kind: kind_tag(s.kind),
    }));
    items.extend(tail);
    items.truncate(sqlvanta_core::complete::MAX_SUGGESTIONS);
    Completions { replace_start: start, items }
}

/// Toggle for `-- ` line comments.
fn comment(l: &str) -> String {
    format!("-- {l}")
}
fn uncomment(l: &str) -> String {
    let t = l.trim_start();
    let pad = &l[..l.len() - t.len()];
    match t.strip_prefix("--").or_else(|| t.strip_prefix('#')) {
        Some(r) => format!("{pad}{}", r.strip_prefix(' ').unwrap_or(r)),
        None => l.to_string(),
    }
}

impl QueryTab {
    fn set_database(&mut self, d: String) {
        if self.database.as_deref() == Some(&d) {
            return;
        }
        self.database = Some(d.clone());
        let conn = self.conn.clone();
        runtime::detach(async move {
            if let Some(c) = conn.lock().await.as_mut() {
                let _ = c.use_database(&d).await;
            }
        });
    }

    fn open_file(&mut self, ctx: &mut AppCtx, insert: bool) {
        let Some(p) = rfd::FileDialog::new().add_filter("SQL", &["sql", "txt"]).pick_file() else { return };
        match std::fs::read(&p).map(|b| String::from_utf8(b).unwrap_or_else(|e| e.into_bytes().iter().map(|b| *b as char).collect())) {
            Ok(t) if insert => self.editor.insert(&mut self.sql, &t),
            Ok(t) => {
                self.sql = t.clone();
                self.saved_sql = t;
                self.title = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                Recent::add(ctx.data_dir, false, &p);
                self.file = Some(p);
            }
            Err(e) => ctx.toasts.error(format!("Cannot open file: {e}")),
        }
    }

    fn format_current(&mut self) {
        if let Some(st) = sqlvanta_core::sql::splitter::statement_at(&self.sql, self.editor.cursor) {
            let end = (st.start + st.sql.len()).min(self.sql.len());
            if let Some(old) = self.sql.get(st.start..end) {
                let new = sqlvanta_core::sql::format_sql(old).trim_end().trim_end_matches(';').to_string();
                self.sql.replace_range(st.start..end, &new);
                self.editor.set_cursor(st.start + new.len());
            }
        }
    }

    /// Lower tabs in strip order.
    fn lower_tabs(&self) -> Vec<(Bottom, Icon, String)> {
        let mut v: Vec<(Bottom, Icon, String)> = Vec::new();
        for i in 0..self.results.len().max(1) {
            let name = if self.results.len() > 1 { format!("Result {}", i + 1) } else { "Result".into() };
            v.push((Bottom::Result(i), Icon::Grid, name));
        }
        let errors = self.outcomes.iter().filter(|o| !o.ok()).count();
        v.push((Bottom::Plan, Icon::Chart, "Profiler".into()));
        v.push((Bottom::Messages, Icon::Message, if errors > 0 { format!("Messages ({errors} error)") } else { "Messages".into() }));
        v.push((Bottom::TableData, Icon::Table, "Table Data".into()));
        v.push((Bottom::Info, Icon::Info, "Info".into()));
        v.push((Bottom::History, Icon::Clock, "History".into()));
        v
    }

    fn reload_result(&mut self, i: usize, p: Paging, ctx: &mut AppCtx, egui: &egui::Context) {
        let Some(it) = self.results.get_mut(i) else { return };
        if it.view.dirty() {
            ctx.toasts.warn("Save or cancel your changes first.");
            return;
        }
        let first_page = p.limit && p.first == 0 && it.paging.first == 0;
        let sql = match paged_sql(&it.sql, p, self.server.session.dialect()) {
            Some(s) => s,
            None if first_page && classify(&it.sql).0 == StatementKind::Query => it.sql.clone(),
            None => {
                ctx.toasts.warn("Only plain SELECT statements without their own LIMIT can be paged.");
                return;
            }
        };
        it.paging = p;
        let conn = self.conn.clone();
        let limit = if p.limit { p.rows as usize } else { 0 };
        let opts = ExecOptions { row_limit: limit, stop_on_error: true, read_only: self.server.session.profile().read_only };
        self.cancel.reset();
        let cancel = self.cancel.clone();
        it.page_task = runtime::spawn(egui, async move {
            let mut g = conn.lock().await;
            let c = g.as_mut().ok_or("The connection was closed. Run the query again.")?;
            let out = c.execute_script(&sql, &opts, &cancel, |_, _| {}).await;
            let o = out.into_iter().next().ok_or("No result")?;
            match o.error {
                Some(e) => Err(e),
                None => o.result_sets.into_iter().next().ok_or_else(|| "No result".to_string()),
            }
        });
    }

    fn save_result(&mut self, i: usize, egui: &egui::Context) {
        let Some(it) = self.results.get_mut(i) else { return };
        let changes = it.changes();
        let Some(src) = it.source.and_then(|i| it.sources.get(i)) else { return };
        if changes.is_empty() || it.save_task.is_running() {
            return;
        }
        let db = if src.schema.is_empty() { self.database.clone().unwrap_or_default() } else { src.schema.clone() };
        let (t, conn) = (src.table.clone(), self.conn.clone());
        // Saved on the tab's own connection, so it sees the same data.
        let session = self.server.session.clone();
        let stateful = self.stateful;
        it.save_task = runtime::spawn(egui, async move {
            let r = if stateful {
                let mut c = session.conn().await.map_err(|e| e.to_string())?;
                c.apply_changes(&db, &t, &changes, false).await
            } else {
                let mut g = conn.lock().await;
                g.as_mut().ok_or("The connection was closed.")?.apply_changes(&db, &t, &changes, false).await
            };
            let r = r.map_err(|e| e.to_string())?;
            Ok(format!("Saved: {} inserted, {} updated, {} deleted", r.inserted, r.updated, r.deleted))
        });
    }

    fn export_result(&mut self, i: usize, ctx: &mut AppCtx) {
        let Some(it) = self.results.get(i) else { return };
        let name = it.sources.first().map(|s| s.table.clone()).unwrap_or_else(|| "query_result".into());
        let source = if it.rs.truncated && classify(&it.sql).0 == StatementKind::Query {
            ExportSource::Query { session: self.server.session.clone(), database: self.database.clone(), sql: it.sql.clone() }
        } else {
            ExportSource::Rows
        };
        ctx.push(Action::Export(Box::new(ExportJob::new(source, Some(it.rs.clone()), &name, self.server.session.dialect()))));
    }

    fn result_ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx, i: usize) {
        let egui = ui.ctx().clone();
        if self.running() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Running…");
                if ui.button("Stop").clicked() {
                    self.cancel_run();
                }
            });
            return;
        }
        let dialect = self.server.session.dialect();
        let ro = self.server.session.profile().read_only;
        let Some(it) = self.results.get_mut(i) else {
            ui.add_space(8.0);
            let key = run_key();
            let hint = format!("Press {key} to run the statement at the cursor, Shift+{key} to run the whole script.");
            ui.label(RichText::new(hint).color(theme::muted(ui)));
            return;
        };
        if let Some(r) = it.page_task.take() {
            match r {
                Ok(rs) => {
                    it.rs = Arc::new(rs);
                    it.view.reset();
                }
                Err(e) => ctx.toasts.error(e),
            }
        }
        let mut reload = false;
        if let Some(r) = it.save_task.take() {
            match r {
                Ok(m) => {
                    ctx.toasts.success(m);
                    it.view.edits.clear();
                    reload = true;
                }
                Err(e) => ctx.toasts.error(e),
            }
        }
        let rs = it.rs.clone();
        let editable: Vec<bool> = it.names().iter().map(|n| n.is_some()).collect();
        let sources: Vec<String> =
            if ro { Vec::new() } else { it.sources.iter().map(|s| dialect.qualified(&s.schema, &s.table)).collect() };
        let opts = DataOpts {
            id: egui::Id::unique(self.id).with(("result", i)),
            font_size: ctx.settings.font_size,
            editable: &editable,
            sources: &sources,
            source: it.source,
            server: None,
            paging: Some(it.paging),
            total: None,
            busy: it.page_task.is_running() || it.save_task.is_running(),
        };
        let footer = 22.0;
        let rect = ui.available_rect_before_wrap();
        let mut body = ui.new_child(egui::UiBuilder::new().max_rect(rect.with_max_y(rect.bottom() - footer)));
        body.set_clip_rect(rect.with_max_y(rect.bottom() - footer).intersect(ui.clip_rect()));
        let acts = it.view.ui(&mut body, &rs, &opts, &mut |ui, g| copy_menu(ui, &rs, g, dialect));
        let mut text = it.sql.replace("    ", " ");
        if rs.truncated {
            text = format!("First {} rows of {}. {text}", rs.rows.len(), rs.total_rows);
        }
        footer_strip(ui, rect.with_min_y(rect.bottom() - footer), &text);
        ui.advance_cursor_after_rect(rect);
        let paging = it.paging;
        for a in acts {
            match a {
                DataAct::PickSource(s) => {
                    let it = &mut self.results[i];
                    if it.view.dirty() {
                        ctx.toasts.warn("Save or cancel your changes first.");
                    } else {
                        it.source = s;
                    }
                }
                DataAct::Save => self.save_result(i, &egui),
                DataAct::Refresh => self.reload_result(i, paging, ctx, &egui),
                DataAct::Page(p) => self.reload_result(i, p, ctx, &egui),
                DataAct::ExportAll => self.export_result(i, ctx),
                DataAct::PreviewSql => {
                    let it = &self.results[i];
                    if let Some(src) = it.source.and_then(|s| it.sources.get(s)) {
                        let numeric: Vec<String> = it.rs.columns.iter().filter(|c| c.numeric).map(|c| c.org_name.clone()).collect();
                        let (db, t, ch, s) = (src.schema.clone(), src.table.clone(), it.changes(), self.server.session.clone());
                        self.preview = Some(runtime::handle().block_on(async move {
                            match s.conn().await {
                                Ok(c) => c.preview_changes(&db, &t, &ch, false, &numeric),
                                Err(e) => format!("-- {e}"),
                            }
                        }));
                    }
                }
                DataAct::Filters(_) | DataAct::Sort(_) => {}
            }
        }
        if reload && paged_sql(&self.results[i].sql, paging, dialect).is_some() {
            self.reload_result(i, paging, ctx, &egui);
        }
        if let Some(t) = &self.preview {
            let mut open = true;
            egui::Window::new("Pending changes (SQL)").open(&mut open).default_size([600.0, 300.0]).show(ui.ctx(), |ui| {
                egui::ScrollArea::both().show(ui, |ui| ui.add(egui::Label::new(RichText::new(t).monospace()).selectable(true)));
            });
            if !open {
                self.preview = None;
            }
        }
    }

    fn messages_ui(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            egui::ComboBox::from_id_salt((self.id, "msg-filter"))
                .selected_text(match self.messages {
                    MessageFilter::All => "All",
                    MessageFilter::Errors => "Errors",
                    MessageFilter::Warnings => "Warnings",
                    MessageFilter::Success => "Success",
                })
                .show_ui(ui, |ui| {
                    for (m, l) in [
                        (MessageFilter::All, "All"),
                        (MessageFilter::Errors, "Errors"),
                        (MessageFilter::Warnings, "Warnings"),
                        (MessageFilter::Success, "Success"),
                    ] {
                        ui.selectable_value(&mut self.messages, m, l);
                    }
                });
            if !self.outcomes.is_empty() {
                let bad = self.outcomes.iter().filter(|o| !o.ok()).count();
                let warn: u64 = self.outcomes.iter().map(|o| o.warnings as u64).sum();
                let n = self.outcomes.len();
                ui.label(format!("{n} queries executed, {} success, {bad} errors, {warn} warnings", n - bad));
            }
        });
        ui.separator();
        let mut jump = None;
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            if self.outcomes.is_empty() {
                ui.label(RichText::new("Messages from the server appear here after you run a statement.").color(theme::muted(ui)));
            }
            for (n, o) in self.outcomes.iter().enumerate() {
                let show = match self.messages {
                    MessageFilter::All => true,
                    MessageFilter::Errors => !o.ok(),
                    MessageFilter::Warnings => o.warnings > 0,
                    MessageFilter::Success => o.ok(),
                };
                if !show {
                    continue;
                }
                ui.push_id(n, |ui| {
                    ui.horizontal(|ui| {
                        if ui.link(format!("Line {}", o.line)).on_hover_text("Go to this statement").clicked() {
                            jump = Some(o.start);
                        }
                        ui.add(egui::Label::new(RichText::new(format!("Query: {}", first_line(&o.sql))).monospace()).selectable(true));
                    });
                    match &o.error {
                        Some(e) => {
                            let code = o.error_code.as_ref().map(|c| format!("Error Code: {c}\n")).unwrap_or_default();
                            let t = RichText::new(format!("{code}{e}")).monospace().color(theme::DANGER);
                            ui.add(egui::Label::new(t).selectable(true));
                        }
                        None => {
                            let sets: Vec<&ResultItem> = self.results.iter().filter(|r| r.stmt == n).collect();
                            let line = if sets.is_empty() {
                                format!("{} row(s) affected", o.affected_rows)
                            } else {
                                format!("{} row(s) returned", sets.iter().map(|r| r.rs.total_rows).sum::<u64>())
                            };
                            ui.label(RichText::new(line).monospace());
                            if o.warnings > 0 {
                                ui.colored_label(theme::WARNING, format!("{} warning(s)", o.warnings));
                            }
                        }
                    }
                    if !o.info.is_empty() {
                        ui.label(RichText::new(&o.info).monospace().color(theme::muted(ui)));
                    }
                    let t = format!("Execution Time : {:.3} sec", o.duration.as_secs_f64());
                    ui.label(RichText::new(t).monospace().color(theme::muted(ui)));
                    ui.add_space(8.0);
                });
            }
        });
        if let Some(j) = jump {
            self.editor.set_cursor(j);
        }
    }

    fn history_ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        ui.horizontal(|ui| {
            crate::icons::show(ui, Icon::Search, 15.0);
            ui.add(egui::TextEdit::singleline(&mut self.history_filter).hint_text("Search history").desired_width(260.0));
            if ui.button("Clear history").clicked() {
                let _ = ctx.history.clear();
            }
            ui.label(RichText::new("Double-click to insert into the editor").small().color(theme::muted(ui)));
        });
        let mut insert = None;
        let entries: Vec<&HistoryEntry> = ctx.history.search(&self.history_filter).take(2000).collect();
        let h = ui.text_style_height(&egui::TextStyle::Monospace) + 2.0;
        egui::ScrollArea::both().auto_shrink([false, false]).show_rows(ui, h, entries.len(), |ui, range| {
            for e in &entries[range] {
                ui.horizontal(|ui| {
                    let at = e.at.with_timezone(&chrono::Local).format("%Y-%m-%d %I:%M:%S %p");
                    let color = if e.ok { theme::muted(ui) } else { theme::DANGER };
                    ui.label(RichText::new(format!("/*[{at}][{} ms]*/", e.duration_ms)).monospace().color(color));
                    let line = e.sql.split_whitespace().collect::<Vec<_>>().join(" ");
                    let line: String = line.chars().take(300).collect();
                    let r = ui.add(
                        egui::Label::new(RichText::new(format!("{line};")).monospace())
                            .sense(egui::Sense::click())
                            .wrap_mode(egui::TextWrapMode::Extend),
                    );
                    let r = r.on_hover_text(format!("{}\n\n{}", e.connection, e.sql));
                    if r.double_clicked() {
                        insert = Some(e.sql.clone());
                    }
                    r.context_menu(|ui| {
                        if ui.button("Insert into editor").clicked() {
                            insert = Some(e.sql.clone());
                            ui.close();
                        }
                        if ui.button("Copy").clicked() {
                            ui.ctx().copy_text(e.sql.clone());
                            ui.close();
                        }
                    });
                });
            }
        });
        if let Some(s) = insert {
            self.editor.insert(&mut self.sql, &format!("{s};\n"));
        }
    }

    /// Table Data pane: follows the object browser unless edits are pending.
    fn table_ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        if let (Some(d), Some((t, v))) = (ctx.selection.database.clone(), ctx.selection.table.clone()) {
            let same = self.table.as_ref().is_some_and(|x| x.database == d && x.table == t);
            if !same {
                if self.table.as_ref().is_some_and(|x| x.dirty()) {
                    let old = self.table.as_ref().map(|x| x.table.clone()).unwrap_or_default();
                    ui.colored_label(theme::WARNING, format!("“{old}” has unsaved changes. Save or cancel them to open “{t}”."));
                } else {
                    let tab = TableTab::new(self.server.clone(), d, t, v, ctx.settings.page_size);
                    self.table = Some(tab.paged(ctx.settings.auto_paging).embedded());
                }
            }
        }
        match &mut self.table {
            Some(t) => t.ui(ui, ctx),
            None => {
                ui.add_space(8.0);
                ui.label(RichText::new("Select a table in the object browser to see its data.").color(theme::muted(ui)));
            }
        }
    }

    fn editor_menu(&mut self, ui: &mut egui::Ui) -> Option<Cmd> {
        use crate::icons::menu_item as item;
        let sel = self.editor.selection.is_some();
        let mut c = None;
        let mut add = |ui: &mut egui::Ui, on: bool, icon: Option<Icon>, label: &str, key: &str, cmd: Cmd| {
            if item(ui, on, icon, label, key) {
                c = Some(cmd);
            }
        };
        let idle = !self.run.is_running();
        add(ui, idle, Some(Icon::Run), "Execute query", run_key(), Cmd::RunCurrent);
        add(ui, idle && sel, None, "Execute selected query", &format!("Ctrl+{}", run_key()), Cmd::RunSelected);
        add(ui, idle, Some(Icon::RunAll), "Execute all queries", &format!("Shift+{}", run_key()), Cmd::RunAll);
        add(ui, idle, Some(Icon::RunEdit), "Execute and edit result", "F8", Cmd::RunEdit);
        add(ui, true, Some(Icon::Chart), "Explain query", "", Cmd::Explain);
        ui.separator();
        let editor = self.editor.widget_id();
        for (label, key, req) in [
            ("Cut", "Ctrl+X", egui::ViewportCommand::RequestCut),
            ("Copy", "Ctrl+C", egui::ViewportCommand::RequestCopy),
            ("Paste", "Ctrl+V", egui::ViewportCommand::RequestPaste),
        ] {
            if item(ui, sel || label == "Paste", None, label, key) {
                if let Some(id) = editor {
                    ui.ctx().memory_mut(|m| m.request_focus(id));
                }
                ui.ctx().send_viewport_cmd(req);
            }
        }
        if item(ui, true, None, "Select all", "Ctrl+A") {
            self.editor.select(0..self.sql.len());
        }
        ui.separator();
        ui.menu_button("      Format", |ui| {
            add(ui, true, Some(Icon::Format), "Format current query", "F12", Cmd::FormatCurrent);
            add(ui, sel, None, "Format selected query", "Ctrl+F12", Cmd::FormatSelected);
            add(ui, true, None, "Format all queries", "Shift+F12", Cmd::FormatAll);
            ui.separator();
            add(ui, sel, None, "Make selection upper case", "Ctrl+Shift+U", Cmd::Upper);
            add(ui, sel, None, "Make selection lower case", "Ctrl+Shift+L", Cmd::Lower);
            ui.separator();
            add(ui, true, None, "Comment lines", "Ctrl+Shift+C", Cmd::Comment);
            add(ui, true, None, "Remove comment", "Ctrl+Shift+R", Cmd::Uncomment);
        });
        ui.separator();
        add(ui, true, Some(Icon::Search), "Find…", "Ctrl+F", Cmd::Find);
        add(ui, true, None, "Find next", "F3", Cmd::FindNext);
        add(ui, true, None, "Replace…", "Ctrl+H", Cmd::Replace);
        add(ui, true, None, "Go to line…", "Ctrl+G", Cmd::Goto);
        ui.separator();
        add(ui, true, None, "Insert from file…", "", Cmd::InsertFile);
        add(ui, true, Some(Icon::Save), "Save", "Ctrl+S", Cmd::Save);
        c
    }

    fn poll(&mut self, ctx: &mut AppCtx, egui_ctx: &egui::Context) {
        if let Some(r) = self.run.take() {
            self.finish_run(ctx, r);
        }
        if let Some((t, j)) = self.plan_task.take() {
            self.plan = Some(t);
            self.plan_json = j;
        }
        let _ = self.catalog_task.take();
        if !std::mem::replace(&mut self.started_tab, true) {
            self.bottom = match ctx.settings.start_tab {
                StartTab::Messages => Bottom::Messages,
                StartTab::TableData => Bottom::TableData,
                StartTab::Info => Bottom::Info,
                StartTab::History => Bottom::History,
            };
        }
        if let Some(mut dbs) = self.db_task.take() {
            dbs.retain(|d| self.server.session.profile().shows_database(d));
            self.databases = dbs;
        }
        if self.databases.is_empty() && !self.db_task.is_running() {
            let session = self.server.session.clone();
            self.db_task = runtime::spawn(egui_ctx, async move {
                match session.conn().await {
                    Ok(mut c) => c.list_databases().await.map(|v| v.into_iter().map(|d| d.name).collect()).unwrap_or_default(),
                    Err(_) => Vec::new(),
                }
            });
        }
        if self.snippet_entries.is_none() {
            let entries = SnippetStore::load(ctx.data_dir).map(|st| snippet_entries(&st, self.server.session.kind())).unwrap_or_default();
            self.snippet_entries = Some(Arc::new(entries));
        }
        self.load_catalog(egui_ctx);
    }
}

impl TabView for QueryTab {
    fn title(&self) -> String {
        if self.dirty() {
            format!("{} •", self.title)
        } else {
            self.title.clone()
        }
    }
    fn tip(&self) -> String {
        self.file.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| self.title.clone())
    }
    fn icon(&self) -> Icon {
        Icon::NewQuery
    }
    fn server(&self) -> Option<Uuid> {
        Some(self.server.id)
    }
    fn dirty(&self) -> bool {
        let edited =
            if self.file.is_some() { self.sql != self.saved_sql } else { !self.sql.trim().is_empty() && self.sql != self.saved_sql };
        edited || self.results.iter().any(|r| r.view.dirty()) || self.table.as_ref().is_some_and(|t| t.dirty())
    }
    fn database(&self) -> Option<String> {
        self.database.clone()
    }
    fn snapshot(&self) -> Option<SavedTab> {
        Some(SavedTab { title: self.title.clone(), sql: self.sql.clone(), file: self.file.clone(), database: self.database.clone() })
    }
    fn busy(&mut self) -> bool {
        self.run.working()
    }
    fn unsaved_data(&self) -> bool {
        self.results.iter().any(|r| r.view.dirty()) || self.table.as_ref().is_some_and(|t| t.dirty())
    }
    fn keep_alive(&mut self, egui: &egui::Context) {
        let every = self.server.session.profile().keepalive_secs;
        let idle = !self.run.is_running() && !self.ping.working();
        if every == 0 || !idle || self.last_ping.elapsed() < Duration::from_secs(every) {
            return;
        }
        self.last_ping = Instant::now();
        let conn = self.conn.clone();
        self.ping = runtime::spawn(egui, async move {
            // A connection in use needs no ping.
            if let Ok(mut g) = conn.try_lock() {
                if let Some(Err(e)) = match g.as_mut() {
                    Some(c) => Some(c.ping().await),
                    None => None,
                } {
                    tracing::warn!("keep-alive failed: {e}");
                }
            }
        });
    }

    fn status(&self) -> TabStatus {
        let running = self.running();
        let shown = match self.bottom {
            Bottom::Result(i) => self.results.get(i).map(|r| r.rs.rows.len() as u64),
            Bottom::TableData => self.table.as_ref().and_then(|t| t.status().rows),
            _ => None,
        };
        let message = match (running, self.started) {
            (true, Some(t)) => format!("Running… {:.1} s", t.elapsed().as_secs_f32()),
            _ if self.outcomes.iter().any(|o| !o.ok()) => "Finished with errors".into(),
            _ if !self.outcomes.is_empty() => "Query executed".into(),
            _ => String::new(),
        };
        TabStatus {
            message,
            exec: (!self.outcomes.is_empty()).then(|| self.outcomes.iter().map(|o| o.duration).sum()),
            total: self.last_elapsed,
            rows: shown,
            line_col: Some(self.editor.line_col(&self.sql)),
        }
    }

    fn command(&mut self, cmd: &Cmd, ctx: &mut AppCtx, egui: &egui::Context) -> bool {
        self.started_tab |= matches!(cmd, Cmd::ShowTable { .. } | Cmd::ShowInfo | Cmd::ShowHistory | Cmd::LowerTab(_));
        let sql = &mut self.sql;
        match cmd {
            Cmd::RunCurrent => self.request_run(ctx, egui, true),
            Cmd::RunSelected => {
                if self.editor.selection.is_some() {
                    self.request_run(ctx, egui, false);
                }
            }
            Cmd::RunAll => {
                self.editor.selection = None;
                self.request_run(ctx, egui, false);
            }
            Cmd::RunEdit => {
                self.edit_next = true;
                self.request_run(ctx, egui, true);
            }
            Cmd::Stop => self.cancel_run(),
            Cmd::Explain => self.explain(egui),
            Cmd::FormatAll => *sql = sqlvanta_core::sql::format_sql(sql),
            Cmd::FormatSelected => self.editor.map_selection(sql, sqlvanta_core::sql::format_sql),
            Cmd::FormatCurrent => self.format_current(),
            Cmd::Save => match self.bottom {
                // Ctrl+S saves the grid being edited, else the file.
                Bottom::Result(i) if self.results.get(i).is_some_and(|r| r.view.dirty()) => self.save_result(i, egui),
                Bottom::TableData if self.table.as_ref().is_some_and(|t| t.dirty()) => {
                    return self.table.as_mut().unwrap().command(cmd, ctx, egui)
                }
                _ => self.save(ctx, false),
            },
            Cmd::SaveAs => self.save(ctx, true),
            Cmd::OpenHere => self.open_file(ctx, false),
            Cmd::InsertFile => self.open_file(ctx, true),
            Cmd::Upper => self.editor.map_selection(sql, |s| s.to_uppercase()),
            Cmd::Lower => self.editor.map_selection(sql, |s| s.to_lowercase()),
            Cmd::Comment => self.editor.map_lines(sql, comment),
            Cmd::Uncomment => self.editor.map_lines(sql, uncomment),
            Cmd::Find | Cmd::Replace => {
                let mut f = self.editor.find.take().unwrap_or_default();
                if let Some(s) = self.editor.selection.clone().and_then(|r| sql.get(r)).filter(|s| !s.contains('\n')) {
                    f.needle = s.to_string();
                }
                f.replace = *cmd == Cmd::Replace;
                f.focus = true;
                self.editor.find = Some(f);
            }
            Cmd::FindNext => self.editor.find_from_cursor(sql),
            Cmd::Goto => self.editor.goto = Some(String::new()),
            Cmd::Insert(s) => self.editor.insert(sql, s),
            Cmd::FocusEditor => self.editor.focus(egui),
            Cmd::FocusResults => self.focus_results = true,
            Cmd::LowerTab(n) => {
                let tabs = self.lower_tabs();
                let i = if *n == 9 { tabs.len() - 1 } else { n - 1 };
                if let Some(t) = tabs.get(i) {
                    self.bottom = t.0;
                }
            }
            Cmd::ShowTable { .. } => self.bottom = Bottom::TableData,
            Cmd::ShowInfo => self.bottom = Bottom::Info,
            Cmd::ShowHistory => self.bottom = Bottom::History,
            Cmd::NextView | Cmd::RefreshData | Cmd::ExportResult => match (self.bottom, cmd) {
                (Bottom::Result(i), Cmd::NextView) if i < self.results.len() => {
                    let v = &mut self.results[i].view;
                    v.mode = next_view(v.mode);
                }
                (Bottom::Result(i), Cmd::ExportResult) => self.export_result(i, ctx),
                (Bottom::Result(i), _) if i < self.results.len() => self.reload_result(i, self.results[i].paging, ctx, egui),
                (Bottom::TableData, _) => {
                    if let Some(t) = &mut self.table {
                        t.command(cmd, ctx, egui);
                    }
                }
                _ => {}
            },
            Cmd::ReloadCompletion => self.refresh_catalog(),
            Cmd::Rename(t) => self.title = t.clone(),
            Cmd::SetDatabase(d) => self.set_database(d.clone()),
        }
        true
    }

    fn ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        let egui_ctx = ui.ctx().clone();
        self.egui.get_or_insert_with(|| egui_ctx.clone());
        self.poll(ctx, &egui_ctx);
        if self.running() {
            egui_ctx.request_repaint_after(Duration::from_millis(100));
            if ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
                self.cancel_run();
            }
        }
        ui.spacing_mut().item_spacing.y = 0.0;

        // Editor (top) and results (bottom) with a draggable splitter.
        let full = ui.available_rect_before_wrap();
        let (show_editor, show_lower) = (ctx.panes.editor, ctx.panes.results || !ctx.panes.editor);
        let editor_h = match (show_editor, show_lower) {
            (true, true) => (full.height() * self.split).clamp(60.0, (full.height() - 80.0).max(60.0)),
            (true, false) => full.height(),
            _ => 0.0,
        };
        let lower_h = full.height() - editor_h - if show_editor && show_lower { 5.0 } else { 0.0 };
        let on_top = ctx.settings.results_on_top;
        let editor_top = if on_top { full.bottom() - editor_h } else { full.top() };
        if show_editor {
            let rect = full.with_min_y(editor_top).with_max_y(editor_top + editor_h);
            let mut top = ui.new_child(egui::UiBuilder::new().max_rect(rect));
            top.set_clip_rect(rect.intersect(ui.clip_rect()));
            self.editor_ui(&mut top, ctx);
        }
        if show_lower {
            if show_editor {
                let y = if on_top { editor_top - 5.0 } else { full.top() + editor_h };
                let bar = egui::Rect::from_min_size(egui::pos2(full.left(), y), egui::vec2(full.width(), 5.0));
                let r = ui.interact(bar, egui::Id::unique(self.id).with("split"), egui::Sense::drag());
                if r.dragged() {
                    let dy = if on_top { -r.drag_delta().y } else { r.drag_delta().y };
                    self.split = ((editor_h + dy) / full.height()).clamp(0.1, 0.9);
                }
                if r.hovered() || r.dragged() {
                    egui_ctx.set_cursor_icon(egui::CursorIcon::ResizeVertical);
                }
            }
            let rect = if on_top { full.with_max_y(full.top() + lower_h) } else { full.with_min_y(full.bottom() - lower_h) };
            let mut low = ui.new_child(egui::UiBuilder::new().max_rect(rect));
            low.set_clip_rect(rect.intersect(ui.clip_rect()));
            self.lower_ui(&mut low, ctx);
        }
        ui.advance_cursor_after_rect(full);
        self.confirm_ui(ctx, &egui_ctx);
    }
}

impl QueryTab {
    fn editor_ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        let egui_ctx = ui.ctx().clone();
        let mut sql = std::mem::take(&mut self.sql);
        self.editor.bars(ui, &mut sql);
        let run = if ctx.settings.execute_f5 { "F5" } else { "F9" };
        let hint =
            format!("Autocomplete: Tab moves on, Ctrl+Space lists tables, columns and functions.  {run} runs the statement at the cursor.");
        egui::Frame::new().fill(theme::tree_bg(ctx.dark)).inner_margin(egui::Margin::symmetric(8, 2)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.add(egui::Label::new(RichText::new(hint).small().color(theme::muted(ui))).truncate());
        });
        let id = egui::Id::unique(self.id).with("editor");
        let catalog = self.catalog.clone();
        let snippet_list = self.snippet_entries.clone().unwrap_or_default();
        let current_db = self.database.clone();
        let dialect = self.server.session.dialect();
        let out = egui::Frame::new().fill(ui.visuals().extreme_bg_color).inner_margin(4.0).show(ui, |ui| {
            ui.set_min_size(ui.available_size());
            let on = ctx.settings.autocomplete;
            let mut provider = |t: &str, c: usize| {
                if on {
                    complete_sql(&catalog.lock().unwrap(), &snippet_list, t, c, current_db.as_deref(), dialect)
                } else {
                    Completions { replace_start: c, items: Vec::new() }
                }
            };
            let (size, lines) = (ctx.settings.font_size, ctx.settings.show_line_numbers);
            editor::code_editor(ui, id, &mut sql, &mut self.editor, size, lines, ctx.dark, &mut provider)
        });
        self.sql = sql;
        let mut cmd = None;
        out.inner.response.context_menu(|ui| cmd = self.editor_menu(ui));
        if let Some(c) = cmd {
            self.command(&c, ctx, &egui_ctx);
        }
    }

    fn lower_ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        let tabs = self.lower_tabs();
        let list: Vec<StripTab> = tabs
            .iter()
            .enumerate()
            .map(|(i, (_, icon, l))| StripTab {
                icon: Some(*icon),
                label: format!("{} {l}", i + 1),
                tip: String::new(),
                closable: false,
                color: None,
            })
            .collect();
        let active = tabs.iter().position(|t| t.0 == self.bottom).unwrap_or(0);
        let id = egui::Id::unique(self.id).with("lower-strip");
        if let Some(StripEvent::Select(i)) = strip(ui, id, &list, active, false, theme::strip(ctx.dark), &mut |_, _| {}) {
            let opened = tabs[i].0 == Bottom::TableData && self.bottom != Bottom::TableData;
            self.bottom = tabs[i].0;
            if let Some(t) = self.table.as_mut().filter(|t| opened && ctx.settings.refresh_table_on_focus && !t.dirty()) {
                let egui = ui.ctx().clone();
                t.command(&Cmd::RefreshData, ctx, &egui);
            }
        }
        ui.spacing_mut().item_spacing.y = 3.0;
        if std::mem::take(&mut self.focus_results) {
            ui.memory_mut(|m| {
                if let Some(f) = m.focused() {
                    m.surrender_focus(f);
                }
            });
            if let Bottom::Result(i) = self.bottom {
                if let Some(r) = self.results.get_mut(i).filter(|r| !r.rs.rows.is_empty() && r.view.grid.selected.is_none()) {
                    r.view.grid.select_row(0);
                }
            }
        }
        egui::Frame::new().fill(ui.visuals().panel_fill).inner_margin(egui::Margin { left: 4, right: 4, top: 3, bottom: 0 }).show(
            ui,
            |ui| {
                let font = ctx.settings.font_size;
                match self.bottom {
                    Bottom::Result(i) => self.result_ui(ui, ctx, i),
                    Bottom::Messages => {
                        let mono = theme::font(theme::Area::Messages, font);
                        ui.style_mut().text_styles.insert(egui::TextStyle::Monospace, mono);
                        self.messages_ui(ui)
                    }
                    Bottom::TableData => self.table_ui(ui, ctx),
                    Bottom::Info => {
                        let s = self.server.clone();
                        self.info.ui(ui, ctx, &s);
                    }
                    Bottom::History => self.history_ui(ui, ctx),
                    Bottom::Plan => {
                        ui.horizontal(|ui| {
                            if ui.button("Explain current query").clicked() {
                                let c = ui.ctx().clone();
                                self.explain(&c);
                            }
                            if self.plan_task.is_running() {
                                ui.spinner();
                            }
                        });
                        match &self.plan {
                            None => {
                                let t = "Shows how the server will execute the statement at the cursor.";
                                ui.label(RichText::new(t).color(theme::muted(ui)));
                            }
                            Some(Err(e)) => {
                                ui.colored_label(theme::DANGER, e);
                            }
                            Some(Ok(rs)) => {
                                let id = egui::Id::unique(self.id).with("plan");
                                crate::plan_view::plan_ui(ui, id, rs, self.plan_json.as_deref(), font);
                            }
                        }
                    }
                }
            },
        );
    }

    /// Destructive statement confirmation.
    fn confirm_ui(&mut self, ctx: &mut AppCtx, egui_ctx: &egui::Context) {
        let Some((sql, dangers)) = self.confirm.clone() else { return };
        let mut decision = None;
        egui::Modal::new(egui::Id::unique(self.id).with("confirm")).show(egui_ctx, |ui| {
            ui.set_max_width(520.0);
            ui.heading(RichText::new("⚠ Confirm destructive statements").color(theme::WARNING));
            ui.label("The script contains statements that can destroy data:");
            for d in &dangers {
                ui.label(RichText::new(format!("• {d}")).monospace());
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if ui.button(RichText::new("Run anyway").color(theme::DANGER)).clicked() {
                    decision = Some(true);
                }
                if ui.button("Cancel").clicked() {
                    decision = Some(false);
                }
            });
        });
        match decision {
            Some(true) => {
                self.confirm = None;
                let offset = self.sql.find(&sql).unwrap_or(0);
                self.start_run(ctx, egui_ctx, sql, offset);
            }
            Some(false) => {
                self.confirm = None;
                self.edit_next = false;
            }
            None => {}
        }
    }
}

/// The key that executes, as chosen in the preferences.
fn run_key() -> &'static str {
    if theme::execute_f5() {
        "F5"
    } else {
        "F9"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlvanta_core::complete::ColumnSummary;

    fn catalog() -> SchemaCatalog {
        let mut c = SchemaCatalog::new();
        c.add_table(
            "shop",
            "users",
            vec![
                ColumnSummary { name: "id".into(), data_type: "int".into() },
                ColumnSummary { name: "email".into(), data_type: "text".into() },
            ],
        );
        c
    }

    #[test]
    fn paging_only_touches_plain_selects() {
        let p = Paging { limit: true, first: 20, rows: 10 };
        assert_eq!(paged_sql("select * from t;", p, Dialect::MySql).unwrap(), "select * from t\nLIMIT 10 OFFSET 20");
        for q in ["select 1 limit 5", "select a into @x from t", "update t set a=1", "select * from t for update", "show tables"] {
            assert!(paged_sql(q, p, Dialect::MySql).is_none(), "{q}");
        }
        assert!(paged_sql("select 1", p, Dialect::SqlServer).is_none());
        assert_eq!(paged_sql("select 1", Paging { limit: false, ..p }, Dialect::Sqlite).unwrap(), "select 1");
    }

    #[test]
    fn comments_round_trip() {
        assert_eq!(uncomment(&comment("  a")), "  a");
        assert_eq!(uncomment("  # x"), "  x");
        assert_eq!(uncomment("x"), "x");
    }

    #[test]
    fn referenced_dbs() {
        let dbs = vec!["shop".to_string(), "Other".to_string()];
        let r = referenced_databases("select * from `other`.t join SHOP.users u", &dbs);
        assert_eq!(r, vec!["Other".to_string(), "shop".to_string()]);
        assert!(referenced_databases("select a.b from t", &dbs).is_empty());
    }

    #[test]
    fn maps_columns() {
        let sql = "select em from users";
        let c = complete_sql(&catalog(), &[], sql, 9, Some("shop"), Dialect::MySql);
        assert!(c.items.iter().any(|i| i.label == "email" && i.kind == "column"), "{:?}", c.items);
        assert_eq!(c.replace_start, 7);
    }

    #[test]
    fn merges_snippets() {
        let snips = vec![("tsize".to_string(), "Table sizes".to_string(), "SELECT 1".to_string())];
        let c = complete_sql(&catalog(), &snips, "tsize", 5, Some("shop"), Dialect::MySql);
        assert_eq!(c.items[0].kind, "snippet");
        assert_eq!(c.items[0].insert, "SELECT 1");
        let c = complete_sql(&catalog(), &snips, "select * from users u where u.ts", 31, Some("shop"), Dialect::MySql);
        assert!(c.items.iter().all(|i| i.kind != "snippet"));
    }
}
