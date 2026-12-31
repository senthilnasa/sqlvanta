//! SQL query tab: editor on top; numbered tabs below with the results,
//! profiler, messages, table data, info and history.

mod assist;
mod dialogs;
mod profile;
mod txn;

use crate::i18n::{mark, tr};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use egui::{Key, Modifiers, RichText};
use sqlvanta_core::complete::routine_params_sql;
use sqlvanta_core::complete::{complete, SchemaCatalog, SuggestionKind};
use sqlvanta_core::config::StartTab;
use sqlvanta_core::db::data::RowChange;
use sqlvanta_core::db::query::ProfileSection;
use sqlvanta_core::db::{CancelToken, Cell, ExecOptions, ResultSet, StatementOutcome};
use sqlvanta_core::engine::Connection;
use sqlvanta_core::engine::Dialect;
use sqlvanta_core::profile::EngineKind;
use sqlvanta_core::snippets::{self, SnippetStore};
use sqlvanta_core::sql::classify::{is_batch_read_only, is_read_only};
use sqlvanta_core::sql::encoding::{decode, encode, Encoding};
use sqlvanta_core::sql::format::{format_sql_with, FormatStyle};
use sqlvanta_core::sql::text::{one_line, table_use_problem, tsql_outer};
use sqlvanta_core::sql::txn::{implicit_commit, TxnState};
use sqlvanta_core::sql::{classify, classify_for, StatementKind};
use sqlvanta_core::store::{HistoryEntry, Recent, SavedTab};
use tokio::sync::Mutex;
use uuid::Uuid;

use super::info::InfoPane;
use super::table::{copy_menu, footer_strip, next_view, toggle_chart, TableTab};
use super::{self as tabs};
use super::{Action, AppCtx, Cmd, ServerHandle, TabStatus, TabView};
use crate::export::{ExportJob, ExportSource};
use crate::icons::Icon;
use crate::plan_view::{profile_html, profile_ui, Profile};
use crate::runtime::{self, Task};
use crate::theme;
use crate::widgets::data::{self, DataAct, DataOpts, DataView, Paging, ViewMode};
use crate::widgets::editor::{self, CompletionItem, Completions, EditorOptions, EditorState};
use crate::widgets::grid::GridEdits;
use crate::widgets::highlight;
use crate::widgets::strip::{strip, StripEvent, StripTab};
pub use txn::transaction_menu;

type SharedConn = Arc<Mutex<Option<Connection>>>;

struct RunResult {
    outcomes: Vec<StatementOutcome>,
    database: Option<String>,
    reconnected: bool,
    elapsed: Duration,
    /// The connection dropped and its state is gone.
    lost: bool,
    profile: Option<Profile>,
}

#[derive(PartialEq, Clone, Copy)]
enum Bottom {
    Result(usize),
    Profiler,
    Messages,
    TableData,
    Info,
    History,
}

/// Which messages are listed.
#[derive(PartialEq, Clone, Copy)]
enum MessageFilter {
    All,
    WithResults,
    WithoutResults,
    Errors,
    Warnings,
    Success,
}

impl MessageFilter {
    const ALL: [(Self, &'static str); 6] = [
        (Self::All, mark("All")),
        (Self::WithResults, mark("With results")),
        (Self::WithoutResults, mark("Without results")),
        (Self::Errors, mark("Errors")),
        (Self::Warnings, mark("Warnings")),
        (Self::Success, mark("Success")),
    ];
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
    /// Why a table of the result cannot be saved to.
    locked: Option<&'static str>,
    paging: Paging,
    /// The rows were fetched with a page or row limit chosen in the grid.
    paged: bool,
    page_task: Task<Result<ResultSet, String>>,
    save_task: Task<Result<String, String>>,
}

impl ResultItem {
    fn new(stmt: usize, sql: String, rs: ResultSet, rows: u64, dialect: Dialect) -> Self {
        let (sources, locked) = sources_of(&rs, &sql, dialect);
        Self {
            stmt,
            sources,
            locked,
            sql,
            rs: Arc::new(rs),
            view: DataView::default(),
            source: None,
            paging: Paging { limit: true, first: 0, rows },
            paged: false,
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

/// Tables of the result that can be saved to, and why others cannot. A table
/// joined to itself is left out: a value could belong to either row.
fn sources_of(rs: &ResultSet, sql: &str, dialect: Dialect) -> (Vec<Source>, Option<&'static str>) {
    let problem = |s: &Source| {
        let mut aliases = rs.columns.iter().filter(|c| c.org_table == s.table && c.schema == s.schema).map(|c| &c.table);
        match dialect {
            // MySQL names the alias of every column.
            Dialect::MySql => aliases.next().is_some_and(|first| aliases.any(|a| a != first)).then_some(TWO_ALIASES),
            // SQLite leaves it empty when it cannot be known.
            Dialect::Sqlite if aliases.any(|a| a.is_empty()) => Some(THROUGH_VIEW),
            Dialect::Sqlite | Dialect::Postgres => table_use_problem(sql, &s.table),
            // The engine has checked this itself.
            Dialect::SqlServer | Dialect::Oracle => None,
        }
    };
    let mut out: Vec<Source> = Vec::new();
    for c in rs.columns.iter().filter(|c| c.primary_key && !c.org_table.is_empty() && !c.org_name.is_empty()) {
        match out.iter_mut().find(|s| s.table == c.org_table && s.schema == c.schema) {
            Some(s) if !s.keys.contains(&c.org_name) => s.keys.push(c.org_name.clone()),
            Some(_) => {}
            None => out.push(Source { schema: c.schema.clone(), table: c.org_table.clone(), keys: vec![c.org_name.clone()] }),
        }
    }
    let mut locked = None;
    out.retain(|s| {
        let why = problem(s);
        locked = locked.or(why);
        why.is_none()
    });
    (out, locked)
}

const TWO_ALIASES: &str = mark("Read only: the query uses the table more than once, so a value could belong to either row.");
const THROUGH_VIEW: &str = mark("Read only: the query reads a view, so the row a value belongs to is not known.");

/// Why a SQL Server query cannot be paged.
const NO_PAGING: &str =
    mark("SQL Server can page a query only when it is a single SELECT with its own ORDER BY and without TOP, OFFSET, FOR or OPTION.");

/// Where a SQL Server batch that is one query ends, and whether it has an
/// ORDER BY of its own; `None` for anything else.
fn single_tsql_query(sql: &str) -> Option<(usize, bool)> {
    let w = tsql_outer(sql);
    let end = w.iter().position(|w| w.0 == ";").unwrap_or(w.len());
    // Nothing but `;` may follow the first statement.
    if w[end..].iter().any(|w| w.0 != ";") || !matches!(w.first()?.0.as_str(), "SELECT" | "WITH") {
        return None;
    }
    let count = |any: &[&str]| w.iter().filter(|w| any.contains(&w.0.as_str())).count();
    // Statements need no `;` between them.
    let others = ["DECLARE", "SET", "PRINT", "IF", "WHILE", "BEGIN", "EXEC", "EXECUTE", "USE", "WAITFOR", "RAISERROR", "THROW"];
    if count(&["SELECT"]) != 1 + count(&["UNION", "EXCEPT", "INTERSECT"]) || count(&others) > 0 || !is_batch_read_only(sql) {
        return None;
    }
    let ordered = w.windows(2).any(|w| w[0].0 == "ORDER" && w[1].0 == "BY");
    Some((w.get(end).map_or(sql.len(), |w| w.1), ordered))
}

/// Whether running `sql` again only reads, and gives the same result set.
fn rerunnable(sql: &str, dialect: Dialect) -> bool {
    match dialect {
        Dialect::SqlServer => single_tsql_query(sql).is_some(),
        _ => classify_for(sql, dialect).0 == StatementKind::Query && is_read_only(sql, dialect),
    }
}

/// The SQL and row limit that fetch a result again, with page `p`; `None` when
/// that is not possible. `shown` is the paging in use and `paged` whether the
/// rows on screen were fetched with it.
fn reload_query(sql: &str, shown: Paging, paged: bool, p: Paging, dialect: Dialect, result_limit: usize) -> Option<(String, usize)> {
    // A refresh of rows as the query gave them keeps the limit of that run.
    if !paged && p == shown {
        return rerunnable(sql, dialect).then(|| (sql.to_string(), result_limit));
    }
    let limit = if p.limit { p.rows as usize } else { 0 };
    if let Some(s) = paged_sql(sql, p, dialect) {
        return Some((s, limit));
    }
    let first_page = p.limit && p.first == 0 && shown.first == 0;
    (first_page && dialect != Dialect::SqlServer && rerunnable(sql, dialect)).then(|| (sql.to_string(), limit))
}

/// Show saved edits in the rows, for a result that cannot be fetched again.
fn apply_edits(rs: &mut ResultSet, edits: &GridEdits) {
    for (&(row, col), value) in &edits.changed {
        if let Some(cell) = rs.rows.get_mut(row).and_then(|r| r.get_mut(col)) {
            *cell = value.clone();
        }
    }
    for &row in edits.deleted.iter().rev() {
        if row < rs.rows.len() {
            rs.rows.remove(row);
            rs.total_rows = rs.total_rows.saturating_sub(1);
        }
    }
    for new in &edits.new_rows {
        rs.rows.push(new.iter().map(|c| c.clone().unwrap_or(Cell::Null)).collect());
        rs.total_rows += 1;
    }
}

/// `sql` with a page appended, when it is a plain SELECT without its own
/// LIMIT; `None` when paging it is not safe.
pub fn paged_sql(sql: &str, p: Paging, dialect: Dialect) -> Option<String> {
    let body = sql.trim().trim_end_matches(';').trim_end();
    if dialect == Dialect::SqlServer {
        let (end, ordered) = single_tsql_query(sql)?;
        let w = tsql_outer(sql);
        let bad = ["TOP", "OFFSET", "FETCH", "FOR", "OPTION"];
        if !ordered || w.iter().any(|w| bad.contains(&w.0.as_str())) {
            return None;
        }
        let body = sql[..end].trim();
        return Some(if p.limit { format!("{body}\nOFFSET {} ROWS FETCH NEXT {} ROWS ONLY", p.first, p.rows) } else { body.to_string() });
    }
    let words: Vec<String> =
        body.split(|c: char| !c.is_alphanumeric() && c != '_').filter(|w| !w.is_empty()).map(|w| w.to_ascii_uppercase()).collect();
    let bad = ["LIMIT", "INTO", "FOR", "PROCEDURE", "FETCH", "OFFSET", "LOCK"];
    if words.first().map(String::as_str) != Some("SELECT") || words.iter().any(|w| bad.contains(&w.as_str())) {
        return None;
    }
    if p.limit && dialect == Dialect::Oracle {
        return Some(format!("{body}\nOFFSET {} ROWS FETCH NEXT {} ROWS ONLY", p.first, p.rows));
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
    /// Views of earlier runs by result number, so that charts stay set up.
    charts: Vec<DataView>,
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
    profile: Option<Profile>,
    profile_task: Task<Profile>,
    /// Profile every single SELECT; `None` follows the settings.
    profile_auto: Option<bool>,
    file: Option<PathBuf>,
    encoding: Encoding,
    saved_sql: String,
    /// Statements waiting for confirmation: the script, what destroys data and
    /// what would commit the open transaction.
    confirm: Option<(String, Vec<String>, Vec<String>)>,
    txn: TxnState,
    txn_task: Task<txn::TxnRun>,
    /// Name being typed for a new savepoint.
    savepoint: Option<String>,
    templates: Option<dialogs::TemplatePicker>,
    favorite: Option<dialogs::Favorite>,
    msg_search: String,
    routines: Arc<std::sync::Mutex<BTreeMap<String, String>>>,
    history_filter: String,
    /// "Clear history" waits for a yes.
    confirm_clear_history: bool,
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
    assist: crate::tabs::assist::Panel,
}

impl QueryTab {
    pub fn new(server: ServerHandle, database: Option<String>, sql: String, n: usize) -> Self {
        let words = highlight::KEYWORDS.iter().map(|w| (*w, "keyword")).chain(highlight::FUNCTIONS.iter().map(|w| (*w, "function")));
        let mut editor = EditorState::default();
        editor.words = Arc::new(words.collect());
        Self {
            id: Uuid::new_v4(),
            title: tr!("Query {n}", n = n),
            server,
            saved_sql: sql.clone(),
            sql,
            editor,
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
            charts: Vec::new(),
            edit_next: false,
            stateful: false,
            messages: MessageFilter::All,
            table: None,
            info: InfoPane::default(),
            preview: None,
            focus_results: false,
            bottom: Bottom::Messages,
            profile: None,
            profile_task: Task::idle(),
            profile_auto: None,
            file: None,
            encoding: Encoding::default(),
            confirm: None,
            txn: TxnState::default(),
            txn_task: Task::idle(),
            savepoint: None,
            templates: None,
            favorite: None,
            msg_search: String::new(),
            routines: Arc::default(),
            history_filter: String::new(),
            confirm_clear_history: false,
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
            assist: Default::default(),
        }
    }

    /// Take the keyboard when first shown, with the cursor after the text.
    pub fn ready(mut self) -> Self {
        self.editor.set_cursor(self.sql.len());
        self
    }

    pub fn with_file(mut self, path: PathBuf, bytes: &[u8]) -> Self {
        let (sql, encoding) = decode(bytes);
        self.encoding = encoding;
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
        tab.assist.restore(saved.talk);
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
            if let Some(st) = self.server.session.dialect().statement_at(&self.sql, self.editor.cursor) {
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
            ctx.toasts.warn(tr("Save or cancel your changes in the result grid first."));
            return;
        }
        let (sql, offset) = self.target_sql(current);
        if sql.trim().is_empty() {
            return;
        }
        let dialect = self.server.session.dialect();
        let statements = dialect.split_statements(&sql);
        let mut dangers: Vec<String> = Vec::new();
        if ctx.settings.confirm_destructive {
            dangers = statements
                .iter()
                .filter_map(|s| classify_for(&s.sql, dialect).1.map(|d| format!("{} — {}", first_line(&s.sql), d.reason)))
                .collect();
        }
        let risks = self.txn.commit_risks(statements.iter().map(|s| s.sql.as_str()), self.server.session.dialect());
        let commits: Vec<String> = risks.into_iter().map(first_line).collect();
        if !dangers.is_empty() || !commits.is_empty() {
            self.confirm = Some((sql, dangers, commits));
            return;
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
        let dialect = session.dialect();
        let first = dialect.split_statements(&sql).first().map(|s| classify_for(&s.sql, dialect).0);
        let safe_retry = !self.stateful && first == Some(StatementKind::Query);
        let auto = self.profile_auto.unwrap_or(ctx.settings.query_profiler);
        let profiled = auto.then(|| profile::single_select(&sql, dialect)).flatten();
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
                            lost: false,
                            profile: None,
                        }
                    }
                }
            }
            let c = guard.as_mut().unwrap();
            c.describe_results(true);
            let start = match &profiled {
                Some(_) => profile::before_run(c).await,
                None => None,
            };
            let mut outcomes = c.execute_script(&sql, &opts, &cancel, |_, _| {}).await;
            // Retry once on a dropped connection, but only when that cannot
            // repeat a change or silently lose a transaction or settings.
            let lost = outcomes
                .first()
                .map(|o| o.error.as_deref().map(|e| e.contains("connection was lost") || e.contains("Not connected")).unwrap_or(false));
            let dropped = lost == Some(true) && !safe_retry;
            if lost == Some(true) && !safe_retry {
                *guard = None;
                if let Some(o) = outcomes.first_mut() {
                    let e = o.error.get_or_insert_default();
                    e.push_str(tr(" Nothing was run again, because the session may have had an open transaction or settings. Check your data, then run it once more."));
                }
            } else if lost == Some(true) {
                if let Ok(mut fresh) = session.dedicated(timeout).await {
                    if let Some(d) = &db {
                        let _ = fresh.use_database(d).await;
                    }
                    conn_id.store(fresh.id(), std::sync::atomic::Ordering::SeqCst);
                    fresh.describe_results(true);
                    outcomes = fresh.execute_script(&sql, &opts, &cancel, |_, _| {}).await;
                    *guard = Some(fresh);
                    reconnected = true;
                } else {
                    *guard = None;
                }
            }
            let elapsed = t0.elapsed();
            // Right after the statement, before anything else uses the session.
            let profile = match (profiled, guard.as_mut()) {
                (Some(q), Some(c)) if !reconnected && outcomes.iter().all(|o| o.ok()) => Some(profile::after_run(c, &q, start).await),
                _ => None,
            };
            for o in &mut outcomes {
                o.start += offset;
                o.end += offset;
            }
            let database = match guard.as_mut() {
                Some(c) => c.current_database().await.ok().flatten().or(db),
                None => db,
            };
            RunResult { outcomes, database, reconnected, elapsed, lost: dropped, profile }
        });
    }

    fn finish_run(&mut self, ctx: &mut AppCtx, r: RunResult) {
        self.started = None;
        self.last_elapsed = Some(r.elapsed);
        if r.reconnected {
            ctx.toasts.warn(tr("The connection was lost and has been re-established."));
            self.session_lost(tr("Reconnected after the connection was lost"));
        }
        if r.database != self.database {
            self.database = r.database.clone();
        }
        let conn_name = self.server.name.clone();
        tabs::drain_log(ctx.history);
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
        let dialect = self.server.session.dialect();
        for o in &r.outcomes {
            if self.txn.open && implicit_commit(&o.sql, dialect) {
                let database = self.database.clone().unwrap_or_default();
                tabs::log_note(&self.server.name, &database, tr("The open transaction was committed implicitly"));
            }
            self.txn.apply(&o.sql, dialect, o.error.as_deref());
            if o.ok() && txn::releases(&o.sql) {
                // The server has closed the session.
                let conn = self.conn.clone();
                runtime::detach(async move { *conn.lock().await = None });
                self.session_lost(tr("Disconnected by RELEASE; the next statement connects again"));
            }
        }
        if r.lost {
            self.session_lost(tr("The connection was lost"));
        }
        if let Some(p) = r.profile {
            self.profile = Some(p);
        }
        self.outcomes = r.outcomes;
        self.assist.fix = None;
        let rows = ctx.settings.page_size as u64;
        for (i, r) in self.results.drain(..).enumerate() {
            match self.charts.get_mut(i) {
                Some(kept) => *kept = r.view,
                None => self.charts.push(r.view),
            }
        }
        for (i, o) in self.outcomes.iter_mut().enumerate() {
            for rs in std::mem::take(&mut o.result_sets) {
                let mut it = ResultItem::new(i, o.sql.clone(), rs, rows, dialect);
                if std::mem::take(&mut self.edit_next) {
                    it.source = (!it.sources.is_empty()).then_some(0);
                    if it.source.is_none() {
                        ctx.toasts
                            .warn(tr(it.locked.unwrap_or(mark("This result cannot be edited: it needs a table's primary key columns."))));
                    }
                }
                if let Some(kept) = self.charts.get_mut(self.results.len()) {
                    it.view.carry_chart(std::mem::take(kept));
                }
                self.results.push(it);
            }
        }
        self.edit_next = false;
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

    /// Fill the Profiler tab for the current statement. `run` executes a
    /// single SELECT to measure it; other statements are only explained.
    fn explain(&mut self, egui_ctx: &egui::Context, run: bool) {
        let (sql, _) = self.target_sql(true);
        let sql = sql.trim().trim_end_matches(';').to_string();
        if sql.is_empty() || self.profile_task.is_running() || self.running() {
            return;
        }
        let run = run && profile::single_select(&sql, self.server.session.dialect()).is_some();
        let session = self.server.session.clone();
        let (conn, db) = (self.conn.clone(), self.database.clone());
        let opts = ExecOptions { row_limit: 1, stop_on_error: true, read_only: session.profile().read_only };
        self.bottom = Bottom::Profiler;
        self.profile = None;
        self.profile_task = runtime::spawn(egui_ctx, async move {
            // The tab's session sees its temporary tables and uncommitted rows.
            let mut guard = conn.lock().await;
            if let Some(c) = guard.as_mut() {
                return profile::profile(c, &sql, run, &opts).await;
            }
            drop(guard);
            match session.dedicated(0).await {
                Ok(mut c) => {
                    if let Some(d) = &db {
                        let _ = c.use_database(d).await;
                    }
                    profile::profile(&mut c, &sql, run, &opts).await
                }
                Err(e) => Profile { sql, sections: vec![ProfileSection::note(tr("Profiler"), e.to_string())], json: None },
            }
        });
    }

    fn profiler_ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        let egui = ui.ctx().clone();
        let mut save = false;
        ui.horizontal(|ui| {
            let idle = !self.profile_task.is_running() && !self.running();
            let tip = tr("Explains the statement at the cursor. A single SELECT is also run again to measure it.");
            if ui.add_enabled(idle, egui::Button::new(tr("Profile current query"))).on_hover_text(tip).clicked() {
                self.explain(&egui, true);
            }
            let mut auto = self.profile_auto.unwrap_or(ctx.settings.query_profiler);
            if ui.checkbox(&mut auto, tr("Profile every single SELECT")).changed() {
                self.profile_auto = Some(auto);
            }
            save = ui.add_enabled(self.profile.is_some(), egui::Button::new(tr("Save to file…"))).clicked();
            if self.profile_task.is_running() {
                ui.spinner();
            }
        });
        ui.separator();
        match &self.profile {
            Some(p) => save |= profile_ui(ui, egui::Id::unique(self.id).with("profile"), p, ctx.settings.font_size),
            None => {
                let t = tr("Shows how the server executes a statement: the plan, the optimizer's rewrite, timings and status counters.");
                ui.label(RichText::new(t).color(theme::muted(ui)));
            }
        }
        if let (true, Some(p)) = (save, &self.profile) {
            let file = rfd::FileDialog::new().add_filter("HTML", &["html"]).set_file_name("profile.html").save_file();
            if let Some(f) = file {
                match std::fs::write(f, profile_html(p)) {
                    Ok(()) => ctx.toasts.success(tr("Profiler saved")),
                    Err(e) => ctx.toasts.error(tr!("Cannot save: {e}", e = e)),
                }
            }
        }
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
        let routines = self.routines.clone();
        let params = routine_params_sql(session.dialect(), &db);
        self.catalog_task = runtime::spawn(egui_ctx, async move {
            if let Ok(mut c) = session.conn().await {
                let objects = c.list_objects(&db).await;
                let columns = c.all_columns(&db).await.unwrap_or_default();
                if let Ok(objects) = objects {
                    target.lock().unwrap().add_objects(&db, &objects, &columns);
                }
                if let Some(sql) = params {
                    let opts = ExecOptions { row_limit: 0, stop_on_error: true, read_only: false };
                    let out = c.execute_script(&sql, &opts, &CancelToken::new(), |_, _| {}).await;
                    let mut found: BTreeMap<String, Vec<String>> = BTreeMap::new();
                    for row in out.iter().flat_map(|o| &o.result_sets).flat_map(|r| &r.rows) {
                        if let [name, param] = row.as_slice() {
                            found.entry(name.display().to_lowercase()).or_default().extend(param.as_text());
                        }
                    }
                    routines.lock().unwrap().extend(found.into_iter().map(|(n, p)| (n, p.join(", "))));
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
        self.routines.lock().unwrap().clear();
        self.editor.routines = Arc::default();
        self.assist.forget_schema();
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
            let (bytes, encoding) = match encode(&self.sql, self.encoding) {
                Some(b) => (b, self.encoding),
                None => {
                    ctx.toasts.warn(tr("The text has characters ANSI cannot hold, so it was saved as UTF-8."));
                    (self.sql.clone().into_bytes(), Encoding::Utf8)
                }
            };
            match std::fs::write(&p, bytes) {
                Ok(()) => {
                    self.encoding = encoding;
                    self.title = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    Recent::add(ctx.data_dir, false, &p);
                    self.file = Some(p);
                    self.saved_sql = self.sql.clone();
                    ctx.toasts.success(tr("Saved"));
                }
                Err(e) => ctx.toasts.error(tr!("Cannot save: {e}", e = e)),
            }
        }
    }
}

/// Files above this size make the editor slow.
const LARGE_FILE: usize = 2_000_000;

/// Bytes of an SQL file, with a warning when it is very large.
pub fn read_sql_file(path: &std::path::Path, toasts: &mut crate::toast::Toasts) -> Option<Vec<u8>> {
    match std::fs::read(path) {
        Ok(b) => {
            if b.len() > LARGE_FILE {
                let mb = b.len() as f64 / 1_000_000.0;
                toasts.warn(tr!(
                    "This file is large ({mb} MB): the editor will be slow. To run a dump, use Restore.",
                    mb = format!("{:.0}", mb)
                ));
            }
            Some(b)
        }
        Err(e) => {
            toasts.error(tr!("Cannot open {path}: {e}", path = path.display(), e = e));
            None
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
        warning_list: vec![],
        transfer: Duration::ZERO,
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
        let Some(bytes) = read_sql_file(&p, ctx.toasts) else { return };
        let (t, encoding) = decode(&bytes);
        if insert {
            self.editor.insert(&mut self.sql, &t);
        } else {
            self.editor.bookmarks.clear();
            self.sql = t.clone();
            self.saved_sql = t;
            self.encoding = encoding;
            self.title = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            Recent::add(ctx.data_dir, false, &p);
            self.file = Some(p);
        }
    }

    fn format_current(&mut self, style: &FormatStyle) {
        if let Some(st) = self.server.session.dialect().statement_at(&self.sql, self.editor.cursor) {
            let end = (st.start + st.sql.len()).min(self.sql.len());
            if let Some(old) = self.sql.get(st.start..end) {
                let new = format_sql_with(old, style).trim_end().trim_end_matches(';').to_string();
                self.sql.replace_range(st.start..end, &new);
                self.editor.set_cursor(st.start + new.len());
            }
        }
    }

    /// Lower tabs in strip order.
    fn lower_tabs(&self) -> Vec<(Bottom, Icon, String)> {
        let mut v: Vec<(Bottom, Icon, String)> = Vec::new();
        for i in 0..self.results.len().max(1) {
            let name = if self.results.len() > 1 { tr!("Result {i}", i = i + 1) } else { tr("Result").into() };
            v.push((Bottom::Result(i), Icon::Grid, name));
        }
        let errors = self.outcomes.iter().filter(|o| !o.ok()).count();
        v.push((Bottom::Profiler, Icon::Chart, tr("Profiler").into()));
        v.push((
            Bottom::Messages,
            Icon::Message,
            if errors > 0 { tr!("Messages ({errors} error)", errors = errors) } else { tr("Messages").into() },
        ));
        v.push((Bottom::TableData, Icon::Table, tr("Table Data").into()));
        v.push((Bottom::Info, Icon::Info, tr("Info").into()));
        v.push((Bottom::History, Icon::Clock, tr("History").into()));
        v
    }

    fn reload_result(&mut self, i: usize, p: Paging, ctx: &mut AppCtx, egui: &egui::Context) {
        let Some(it) = self.results.get_mut(i) else { return };
        if it.view.dirty() {
            ctx.toasts.warn(tr("Save or cancel your changes first."));
            return;
        }
        let dialect = self.server.session.dialect();
        let Some((sql, limit)) = reload_query(&it.sql, it.paging, it.paged, p, dialect, ctx.settings.result_row_limit) else {
            ctx.toasts.warn(match dialect {
                Dialect::SqlServer => tr("This result cannot be fetched again here. Run the query again."),
                _ => tr("Only plain SELECT statements without their own LIMIT can be paged."),
            });
            return;
        };
        // Anything but the same view of the run's own rows is a page.
        it.paged |= p != it.paging;
        it.paging = p;
        let conn = self.conn.clone();
        let opts = ExecOptions { row_limit: limit, stop_on_error: true, read_only: self.server.session.profile().read_only };
        self.cancel.reset();
        let cancel = self.cancel.clone();
        it.page_task = runtime::spawn(egui, async move {
            let mut g = conn.lock().await;
            let c = g.as_mut().ok_or(tr("The connection was closed. Run the query again."))?;
            let out = c.execute_script(&sql, &opts, &cancel, |_, _| {}).await;
            let o = out.into_iter().next().ok_or(tr("No result"))?;
            match o.error {
                Some(e) => Err(e),
                None => o.result_sets.into_iter().next().ok_or_else(|| tr("No result").to_string()),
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
        it.view.saving(true);
        let db = if src.schema.is_empty() { self.database.clone().unwrap_or_default() } else { src.schema.clone() };
        let (t, conn) = (src.table.clone(), self.conn.clone());
        let numeric: Vec<String> = it.rs.columns.iter().filter(|c| c.numeric).map(|c| c.org_name.clone()).collect();
        // Inside a transaction the save must not commit it.
        let nested = self.txn.open || !self.txn.autocommit;
        let server = self.server.name.clone();
        // Saved on the tab's own connection, so it sees the same data.
        it.save_task = runtime::spawn(egui, async move {
            let started = Instant::now();
            let mut g = conn.lock().await;
            let c = g.as_mut().ok_or(tr("The connection was closed. Run the query again."))?;
            let sql = c.preview_changes(&db, &t, &changes, false, &numeric);
            let r = if nested {
                c.apply_changes_nested(&db, &t, &changes, false).await
            } else {
                c.apply_changes(&db, &t, &changes, false).await
            };
            tabs::log_sql(&server, &db, &sql, r.is_ok(), started.elapsed());
            let r = r.map_err(|e| e.to_string())?;
            let pending = if nested { tr(" (not committed yet)") } else { "" };
            Ok(tr!(
                "Saved: {inserted} inserted, {updated} updated, {deleted} deleted{pending}",
                inserted = r.inserted,
                updated = r.updated,
                deleted = r.deleted,
                pending = pending
            ))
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

    /// Ctrl+F / F3 on the shown grid; false when no grid cell is current.
    fn grid_find(&mut self, next: bool) -> bool {
        let view = match self.bottom {
            Bottom::Result(i) => self.results.get_mut(i).map(|r| &mut r.view),
            Bottom::TableData => self.table.as_mut().map(|t| &mut t.data),
            _ => None,
        };
        view.filter(|v| v.grid.selected.is_some()).map(|v| v.find(next)).is_some()
    }

    fn result_ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx, i: usize) {
        let egui = ui.ctx().clone();
        if self.running() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(tr("Running…"));
                if ui.button(tr("Stop")).clicked() {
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
            let hint = tr!("Press {key} to run the statement at the cursor, Shift+{key} to run the whole script.", key = key);
            ui.label(RichText::new(hint).color(theme::muted(ui)));
            return;
        };
        if let Some(r) = it.page_task.take() {
            match r {
                // Typing went on after a save: fetched again when done.
                Ok(_) if it.view.stale && !it.view.idle() => {}
                Ok(rs) => {
                    it.rs = Arc::new(rs);
                    it.view.reset();
                }
                Err(e) => {
                    it.view.save_failed();
                    ctx.toasts.error(e);
                }
            }
        }
        if let Some(r) = it.save_task.take() {
            match r {
                Ok(m) => {
                    // With autocommit off the write opened a transaction.
                    self.txn.open |= !self.txn.autocommit;
                    ctx.toasts.success(m);
                    // Show what was saved: change the rows here, and fetch
                    // them again if possible.
                    let shown = it.view.saved(Arc::make_mut(&mut it.rs));
                    let edits = if shown { GridEdits::default() } else { std::mem::take(&mut it.view.edits) };
                    if reload_query(&it.sql, it.paging, it.paged, it.paging, dialect, ctx.settings.result_row_limit).is_none() {
                        if !shown {
                            apply_edits(Arc::make_mut(&mut it.rs), &edits);
                            it.view.reset();
                        }
                        it.view.stale = false;
                        ctx.toasts.warn(tr("The grid shows what you saved. Run the query again to see values the server generates."));
                    }
                }
                Err(e) => {
                    it.view.save_failed();
                    ctx.toasts.error(e);
                }
            }
        }
        let reload = it.view.stale && it.view.idle() && !it.page_task.is_running() && !it.save_task.is_running();
        it.view.session = Some(self.server.session.clone());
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
            locked: it.locked.filter(|_| !ro).map(tr),
            server: None,
            paging: Some(it.paging),
            paging_off: (dialect == Dialect::SqlServer && paged_sql(&it.sql, it.paging, dialect).is_none()).then_some(tr(NO_PAGING)),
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
            text = tr!("First {count} rows of {total_rows}. {text}", count = rs.rows.len(), total_rows = rs.total_rows, text = text);
        }
        footer_strip(ui, rect.with_min_y(rect.bottom() - footer), &text);
        ui.advance_cursor_after_rect(rect);
        let paging = it.paging;
        for a in acts {
            match a {
                DataAct::PickSource(s) => {
                    let it = &mut self.results[i];
                    if it.view.dirty() {
                        ctx.toasts.warn(tr("Save or cancel your changes first."));
                    } else {
                        it.source = s;
                        let target = s.and_then(|i| it.sources.get(i)).map(|s| (s.schema.clone(), s.table.clone()));
                        it.view.target = target;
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
                                Err(e) => format!("-- {}", sqlvanta_core::sql::comment_text(&e.to_string())),
                            }
                        }));
                    }
                }
                DataAct::Notice(Ok(m)) => ctx.toasts.success(m),
                DataAct::Notice(Err(e)) => ctx.toasts.error(e),
                DataAct::Filters(_) | DataAct::Sort(_) | DataAct::Stop => {}
            }
        }
        if reload && self.results[i].view.idle() {
            self.reload_result(i, paging, ctx, &egui);
        }
        if let Some(t) = &self.preview {
            let mut open = true;
            egui::Window::new(tr("Pending changes (SQL)"))
                .id(egui::Id::unique(self.id).with("pending-sql"))
                .open(&mut open)
                .default_size([600.0, 300.0])
                .show(ui.ctx(), |ui| {
                    egui::ScrollArea::both().show(ui, |ui| ui.add(egui::Label::new(RichText::new(t).monospace()).selectable(true)));
                });
            if !open {
                self.preview = None;
            }
        }
    }

    fn messages_ui(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            let current = MessageFilter::ALL.iter().find(|f| f.0 == self.messages).map_or(tr("All"), |f| tr(f.1));
            egui::ComboBox::from_id_salt((self.id, "msg-filter")).selected_text(current).width(130.0).show_ui(ui, |ui| {
                for (m, l) in MessageFilter::ALL {
                    ui.selectable_value(&mut self.messages, m, tr(l));
                }
            });
            let search_id = self.pane_search_id();
            let search = egui::TextEdit::singleline(&mut self.msg_search).hint_text(tr("Find in messages"));
            ui.add(search.id(search_id).desired_width(180.0));
            if !self.outcomes.is_empty() {
                let bad = self.outcomes.iter().filter(|o| !o.ok()).count();
                let warn: u64 = self.outcomes.iter().map(|o| o.warnings as u64).sum();
                let n = self.outcomes.len();
                ui.label(tr!(
                    "{n} queries executed, {good} success, {bad} errors, {warn} warnings",
                    n = n,
                    good = n - bad,
                    bad = bad,
                    warn = warn
                ));
            }
        });
        ui.separator();
        let mut jump = None;
        let mut fix = None;
        let needle = self.msg_search.to_lowercase();
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            if self.outcomes.is_empty() {
                ui.label(RichText::new(tr("Messages from the server appear here after you run a statement.")).color(theme::muted(ui)));
            }
            for (n, o) in self.outcomes.iter().enumerate() {
                let sets: Vec<&ResultItem> = self.results.iter().filter(|r| r.stmt == n).collect();
                let show = match self.messages {
                    MessageFilter::All => true,
                    MessageFilter::WithResults => !sets.is_empty(),
                    MessageFilter::WithoutResults => sets.is_empty(),
                    MessageFilter::Errors => !o.ok(),
                    MessageFilter::Warnings => o.warnings > 0,
                    MessageFilter::Success => o.ok(),
                };
                let found = needle.is_empty()
                    || [&o.sql, &o.info].into_iter().chain(&o.error).any(|t| t.to_lowercase().contains(&needle))
                    || o.warning_list.iter().any(|w| w.2.to_lowercase().contains(&needle));
                if !show || !found {
                    continue;
                }
                ui.push_id(n, |ui| {
                    ui.horizontal(|ui| {
                        if ui.link(tr!("Line {line}", line = o.line)).on_hover_text(tr("Go to this statement")).clicked() {
                            jump = Some(o.start);
                        }
                        ui.add(
                            egui::Label::new(RichText::new(tr!("Query: {first_line}", first_line = first_line(&o.sql))).monospace())
                                .selectable(true),
                        );
                    });
                    let text = |ui: &mut egui::Ui, t: RichText| ui.add(egui::Label::new(t.monospace()).selectable(true));
                    match &o.error {
                        Some(e) => {
                            let code = o.error_code.as_ref().map(|c| tr!("Error Code: {c}\n", c = c)).unwrap_or_default();
                            text(ui, RichText::new(format!("{code}{e}")).color(theme::danger()));
                            let tip = tr("Opens the assistant on this statement and error. Nothing is sent until you press Send.");
                            if ui.small_button(tr("Fix with AI")).on_hover_text(tip).clicked() {
                                fix = Some((o.sql.clone(), e.clone()));
                            }
                        }
                        None => {
                            let line = if sets.is_empty() {
                                trn!(
                                    "{affected_rows} row(s) affected",
                                    "{affected_rows} row(s) affected",
                                    o.affected_rows,
                                    affected_rows = o.affected_rows
                                )
                            } else {
                                {
                                    let n = sets.iter().map(|r| r.rs.total_rows).sum::<u64>();
                                    trn!("{n} row(s) returned", "{n} row(s) returned", n, n = n)
                                }
                            };
                            text(ui, RichText::new(line));
                            if o.warnings > 0 {
                                ui.colored_label(
                                    theme::warning(),
                                    trn!("{warnings} warning(s)", "{warnings} warning(s)", o.warnings, warnings = o.warnings),
                                );
                            }
                        }
                    }
                    for (level, code, message) in &o.warning_list {
                        text(ui, RichText::new(format!("{level} {code}: {message}")).color(theme::warning()));
                    }
                    if !o.info.is_empty() {
                        text(ui, RichText::new(&o.info).color(theme::muted(ui)));
                    }
                    let secs = |d: Duration| tr!("{as_secs_f64} sec", as_secs_f64 = format!("{:.3}", d.as_secs_f64()));
                    let t = tr!(
                        "Execution Time : {execution}\nTransfer Time  : {transfer}\nTotal Time     : {total}",
                        execution = secs(o.duration),
                        transfer = secs(o.transfer),
                        total = secs(o.duration + o.transfer)
                    );
                    text(ui, RichText::new(t).color(theme::muted(ui)));
                    ui.add_space(8.0);
                });
            }
        });
        if let Some(j) = jump {
            self.editor.set_cursor(j);
        }
        if let Some((sql, error)) = fix {
            self.assist.fix_error(sql, error);
        }
    }

    /// Search box of the Messages or History pane.
    fn pane_search_id(&self) -> egui::Id {
        egui::Id::unique(self.id).with(("pane-search", self.bottom == Bottom::History))
    }

    fn history_ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        ui.horizontal(|ui| {
            crate::icons::show(ui, Icon::Search, 15.0);
            let search_id = self.pane_search_id();
            let search = egui::TextEdit::singleline(&mut self.history_filter).hint_text(tr("Search history"));
            ui.add(search.id(search_id).desired_width(260.0));
            if ui.button(tr("Clear history")).clicked() {
                self.confirm_clear_history = true;
            }
            ui.label(RichText::new(tr("Double-click to insert into the editor")).small().color(theme::muted(ui)));
        });
        self.clear_history_ui(ui.ctx(), ctx);
        let mut insert = None;
        let entries: Vec<&HistoryEntry> = ctx.history.search(&self.history_filter).take(2000).collect();
        let h = ui.text_style_height(&egui::TextStyle::Monospace) + 2.0;
        egui::ScrollArea::both().auto_shrink([false, false]).show_rows(ui, h, entries.len(), |ui, range| {
            for e in &entries[range] {
                ui.horizontal(|ui| {
                    let at = e.at.with_timezone(&chrono::Local).format("%Y-%m-%d %I:%M:%S %p");
                    let color = if e.ok { theme::muted(ui) } else { theme::danger() };
                    ui.label(RichText::new(format!("/*[{at}][{} ms]*/", e.duration_ms)).monospace().color(color));
                    let line = e.sql.split_whitespace().collect::<Vec<_>>().join(" ");
                    let mut line: String = line.chars().take(300).collect();
                    let note = line.starts_with("/*") && line.ends_with("*/");
                    if !note {
                        line.push(';');
                    }
                    let r = ui.add(
                        egui::Label::new(RichText::new(line).monospace()).sense(egui::Sense::click()).wrap_mode(egui::TextWrapMode::Extend),
                    );
                    let r = r.on_hover_text(format!("{}\n\n{}", e.connection, e.sql));
                    if r.double_clicked() {
                        insert = Some(e.sql.clone());
                    }
                    r.context_menu(|ui| {
                        if ui.button(tr("Insert into editor")).clicked() {
                            insert = Some(e.sql.clone());
                            ui.close();
                        }
                        if ui.button(tr("Copy")).clicked() {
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

    fn clear_history_ui(&mut self, egui_ctx: &egui::Context, ctx: &mut AppCtx) {
        if !self.confirm_clear_history {
            return;
        }
        let mut decision = None;
        egui::Modal::new(egui::Id::unique(self.id).with("clear-history")).show(egui_ctx, |ui| {
            ui.heading(tr("Clear history"));
            ui.label(tr("Delete the history of all connections? This cannot be undone."));
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if ui.button(RichText::new(tr("Clear history")).color(theme::danger())).clicked() {
                    decision = Some(true);
                }
                if ui.button(tr("Cancel")).clicked() || ui.input(|i| i.key_pressed(Key::Escape)) {
                    decision = Some(false);
                }
            });
        });
        if let Some(yes) = decision {
            self.confirm_clear_history = false;
            if yes {
                if let Err(e) = ctx.history.clear() {
                    ctx.toasts.error(tr!("Cannot clear the history: {e}", e = e));
                }
            }
        }
    }

    /// Table Data pane: follows the object browser unless edits are pending.
    fn table_ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        if let (Some(d), Some((t, v))) = (ctx.selection.database.clone(), ctx.selection.table.clone()) {
            let same = self.table.as_ref().is_some_and(|x| x.database == d && x.table == t);
            if !same {
                if self.table.as_ref().is_some_and(|x| x.dirty()) {
                    let old = self.table.as_ref().map(|x| x.table.clone()).unwrap_or_default();
                    ui.colored_label(
                        theme::warning(),
                        tr!("“{old}” has unsaved changes. Save or cancel them to open “{t}”.", old = old, t = t),
                    );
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
                ui.label(RichText::new(tr("Select a table in the object browser to see its data.")).color(theme::muted(ui)));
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
        add(ui, idle, Some(Icon::Run), tr("Execute query"), run_key(), Cmd::RunCurrent);
        add(ui, idle && sel, None, tr("Execute selected query"), &format!("Ctrl+{}", run_key()), Cmd::RunSelected);
        add(ui, idle, Some(Icon::RunAll), tr("Execute all queries"), &format!("Shift+{}", run_key()), Cmd::RunAll);
        add(ui, idle, Some(Icon::RunEdit), tr("Execute and edit result"), "F8", Cmd::RunEdit);
        add(ui, true, Some(Icon::Chart), tr("Explain query"), "", Cmd::Explain);
        add(ui, true, None, tr("Insert template…"), "Ctrl+Shift+T", Cmd::Template);
        add(ui, true, None, tr("Add to favorites…"), "Ctrl+Shift+F", Cmd::AddFavorite);
        ui.separator();
        let editor = self.editor.widget_id();
        for (label, key, req) in [
            (mark("Cut"), "Ctrl+X", egui::ViewportCommand::RequestCut),
            (mark("Copy"), "Ctrl+C", egui::ViewportCommand::RequestCopy),
            (mark("Paste"), "Ctrl+V", egui::ViewportCommand::RequestPaste),
        ] {
            if item(ui, sel || label == tr("Paste"), None, tr(label), key) {
                if let Some(id) = editor {
                    ui.ctx().memory_mut(|m| m.request_focus(id));
                }
                ui.ctx().send_viewport_cmd(req);
            }
        }
        if item(ui, true, None, tr("Select all"), "Ctrl+A") {
            self.editor.select(0..self.sql.len());
        }
        add(ui, true, None, tr("Copy as one line"), "Alt+C", Cmd::CopyOneLine);
        ui.separator();
        ui.menu_button(crate::icons::indented(tr("Format")), |ui| {
            add(ui, true, Some(Icon::Format), tr("Format current query"), "F12", Cmd::FormatCurrent);
            add(ui, sel, None, tr("Format selected query"), "Ctrl+F12", Cmd::FormatSelected);
            add(ui, true, None, tr("Format all queries"), "Shift+F12", Cmd::FormatAll);
            ui.separator();
            add(ui, sel, None, tr("Make selection upper case"), "Ctrl+Shift+U", Cmd::Upper);
            add(ui, sel, None, tr("Make selection lower case"), "Ctrl+Shift+L", Cmd::Lower);
            ui.separator();
            add(ui, true, None, tr("Comment lines"), "Ctrl+Shift+C", Cmd::Comment);
            add(ui, true, None, tr("Remove comment"), "Ctrl+Shift+R", Cmd::Uncomment);
        });
        ui.separator();
        add(ui, true, Some(Icon::Search), tr("Find…"), "Ctrl+F", Cmd::Find);
        add(ui, true, None, tr("Find next"), "F3", Cmd::FindNext);
        add(ui, true, None, tr("Find previous"), "Shift+F3", Cmd::FindPrevious);
        add(ui, true, None, tr("Replace…"), "Ctrl+H", Cmd::Replace);
        add(ui, true, None, tr("Go to line…"), "Ctrl+G", Cmd::Goto);
        add(ui, true, None, tr("Set or remove bookmark"), "Ctrl+F2", Cmd::ToggleBookmark);
        add(ui, true, None, tr("Next bookmark"), "Ctrl+F3", Cmd::NextBookmark);
        add(ui, true, None, tr("Previous bookmark"), "Ctrl+Shift+F3", Cmd::PreviousBookmark);
        add(ui, true, None, tr("Remove all bookmarks"), "Ctrl+Shift+F2", Cmd::ClearBookmarks);
        ui.separator();
        add(ui, true, None, tr("Insert from file…"), "", Cmd::InsertFile);
        add(ui, true, Some(Icon::Save), tr("Save"), "Ctrl+S", Cmd::Save);
        c
    }

    fn poll(&mut self, ctx: &mut AppCtx, egui_ctx: &egui::Context) {
        if let Some(r) = self.run.take() {
            self.finish_run(ctx, r);
        }
        if let Some(p) = self.profile_task.take() {
            self.profile = Some(p);
        }
        if let Some(r) = self.txn_task.take() {
            self.finish_txn(r, ctx);
        }
        if self.catalog_task.take().is_some() {
            self.editor.routines = Arc::new(self.routines.lock().unwrap().clone());
        }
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
        self.editor.opts = EditorOptions::from(ctx.settings);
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

impl QueryTab {
    fn edited(&self) -> bool {
        let text = if self.file.is_some() { self.sql != self.saved_sql } else { !self.sql.trim().is_empty() && self.sql != self.saved_sql };
        text || self.results.iter().any(|r| r.view.dirty()) || self.table.as_ref().is_some_and(|t| t.dirty())
    }
}

impl TabView for QueryTab {
    fn running(&self) -> bool {
        QueryTab::running(self)
    }

    fn title(&self) -> String {
        if self.edited() {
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
        // Closing also rolls an open transaction back.
        self.edited() || self.txn.open
    }
    fn transaction(&self) -> Option<(Dialect, TxnState)> {
        Some((self.server.session.dialect(), self.txn.clone()))
    }
    fn schema_changed(&mut self) {
        self.refresh_catalog();
    }
    fn database(&self) -> Option<String> {
        self.database.clone()
    }
    fn snapshot(&self) -> Option<SavedTab> {
        Some(SavedTab {
            title: self.title.clone(),
            sql: self.sql.clone(),
            file: self.file.clone(),
            database: self.database.clone(),
            talk: self.assist.saved(),
        })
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
            (true, Some(t)) => tr!("Running… {as_secs_f32} s", as_secs_f32 = format!("{:.1}", t.elapsed().as_secs_f32())),
            _ if self.outcomes.iter().any(|o| !o.ok()) => tr("Finished with errors").into(),
            _ if !self.outcomes.is_empty() => tr("Query executed").into(),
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
        // Find in the result grid when the keyboard is not in the editor.
        if matches!(cmd, Cmd::Find | Cmd::FindNext) && egui.memory(|m| m.focused().is_none()) && self.grid_find(*cmd == Cmd::FindNext) {
            return true;
        }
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
            Cmd::Explain => self.explain(egui, false),
            Cmd::FormatAll => *sql = format_sql_with(sql, &ctx.settings.format),
            Cmd::FormatSelected => self.editor.map_selection(sql, |s| format_sql_with(s, &ctx.settings.format)),
            Cmd::FormatCurrent => self.format_current(&ctx.settings.format),
            Cmd::Txn(c) => self.run_txn(c.clone(), ctx, egui),
            Cmd::CopyOneLine => {
                let text = one_line(&self.current_text());
                if !text.is_empty() {
                    egui.copy_text(text);
                    ctx.toasts.success(tr("Copied as one line"));
                }
            }
            Cmd::Template => self.templates = Some(Default::default()),
            Cmd::AddFavorite => self.add_favorite(ctx),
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
            // Away from the editor, Ctrl+F searches the pane on screen.
            Cmd::Find
                if matches!(self.bottom, Bottom::Messages | Bottom::History) && egui.memory(|m| m.focused()) != self.editor.widget_id() =>
            {
                let id = self.pane_search_id();
                egui.memory_mut(|m| m.request_focus(id));
            }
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
            Cmd::FindPrevious => self.editor.find_backwards(sql),
            Cmd::ToggleBookmark => self.editor.toggle_bookmark(sql),
            Cmd::NextBookmark => self.editor.jump_to_bookmark(sql, false),
            Cmd::PreviousBookmark => self.editor.jump_to_bookmark(sql, true),
            Cmd::ClearBookmarks => self.editor.bookmarks.clear(),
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
            Cmd::ShowChart => match self.bottom {
                Bottom::TableData => return self.table.as_mut().is_some_and(|t| t.command(cmd, ctx, egui)),
                bottom => {
                    let i = if let Bottom::Result(i) = bottom { i } else { 0 };
                    match self.results.get_mut(i) {
                        Some(r) => {
                            // From another pane this always shows the chart.
                            let here = bottom == Bottom::Result(i);
                            r.view.mode = if here { toggle_chart(r.view.mode) } else { ViewMode::Chart };
                            self.bottom = Bottom::Result(i);
                        }
                        None => ctx.toasts.warn(tr("Run a query that returns rows, then chart its result.")),
                    }
                }
            },
            Cmd::ReloadCompletion => self.refresh_catalog(),
            Cmd::Rename(t) => self.title = t.clone(),
            Cmd::ToggleAssistant => self.assist.toggle(),
            Cmd::ExplainTable(table) => self.assist.explain_table(table),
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
        let whole = ui.available_rect_before_wrap();
        let full = self.assistant_split(ui, whole, ctx);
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
        ui.advance_cursor_after_rect(whole);
        self.confirm_ui(ctx, &egui_ctx);
        self.savepoint_ui(ctx, &egui_ctx);
        self.template_ui(ctx, &egui_ctx);
        self.favorite_ui(ctx, &egui_ctx);
    }
}

impl QueryTab {
    fn editor_ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        let egui_ctx = ui.ctx().clone();
        let mut sql = std::mem::take(&mut self.sql);
        self.editor.bars(ui, &mut sql);
        let hint =
            tr!("Ctrl+Space lists tables, columns and functions, Ctrl+J keywords, Ctrl+Shift+Space parameters.  {key} runs the statement at the cursor.", key = run_key());
        egui::Frame::new().fill(theme::tree_bg(ctx.dark)).inner_margin(egui::Margin::symmetric(8, 2)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.add(egui::Label::new(RichText::new(crate::icons::keys(&hint)).small().color(theme::muted(ui))).truncate());
        });
        let id = egui::Id::unique(self.id).with("editor");
        let catalog = self.catalog.clone();
        let snippet_list = self.snippet_entries.clone().unwrap_or_default();
        let current_db = self.database.clone();
        let dialect = self.server.session.dialect();
        let out = egui::Frame::new().fill(ui.visuals().extreme_bg_color).inner_margin(4.0).show(ui, |ui| {
            ui.set_min_size(ui.available_size());
            let mut provider =
                |t: &str, c: usize| complete_sql(&catalog.lock().unwrap(), &snippet_list, t, c, current_db.as_deref(), dialect);
            let (size, lines) = (ctx.settings.font_size, ctx.settings.show_line_numbers);
            editor::code_editor(ui, id, &mut sql, &mut self.editor, size, lines, ctx.dark, &mut provider)
        });
        self.sql = sql;
        // An object name dragged from the tree lands at the cursor.
        // (Asking for the wrong payload type would discard it.)
        if egui::DragAndDrop::has_payload_of_type::<super::DraggedTable>(&egui_ctx) {
            if let Some(t) = out.inner.response.dnd_release_payload::<super::DraggedTable>() {
                let name = self.server.session.dialect().quote_ident(&t.table);
                self.editor.insert(&mut self.sql, &name);
            }
        } else if let Some(name) = out.inner.response.dnd_release_payload::<crate::explorer::DragName>() {
            self.editor.insert(&mut self.sql, &name.0);
        }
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
            |ui| match self.bottom {
                Bottom::Result(i) => self.result_ui(ui, ctx, i),
                Bottom::Messages => {
                    let mono = theme::font(theme::Area::Messages, ctx.settings.font_size);
                    ui.style_mut().text_styles.insert(egui::TextStyle::Monospace, mono);
                    self.messages_ui(ui)
                }
                Bottom::TableData => self.table_ui(ui, ctx),
                Bottom::Info => {
                    let s = self.server.clone();
                    self.info.ui(ui, ctx, &s);
                }
                Bottom::History => self.history_ui(ui, ctx),
                Bottom::Profiler => self.profiler_ui(ui, ctx),
            },
        );
    }

    /// Confirmation of destructive statements and of an implicit commit.
    fn confirm_ui(&mut self, ctx: &mut AppCtx, egui_ctx: &egui::Context) {
        let Some((sql, dangers, commits)) = self.confirm.clone() else { return };
        let mut decision = None;
        egui::Modal::new(egui::Id::unique(self.id).with("confirm")).show(egui_ctx, |ui| {
            ui.set_max_width(520.0);
            let title = if dangers.is_empty() { tr("⚠ This commits your transaction") } else { tr("⚠ Confirm destructive statements") };
            ui.heading(RichText::new(title).color(theme::warning()));
            let list = |ui: &mut egui::Ui, intro: &str, items: &[String]| {
                if !items.is_empty() {
                    ui.label(intro);
                    for d in items.iter().take(12) {
                        ui.label(RichText::new(format!("• {d}")).monospace());
                    }
                    if items.len() > 12 {
                        ui.label(tr!("… and {len} more", len = items.len() - 12));
                    }
                    ui.add_space(6.0);
                }
            };
            list(ui, tr("The script contains statements that can destroy data:"), &dangers);
            list(
                ui,
                tr("A transaction is open. The server commits it before these statements, so it can no longer be rolled back:"),
                &commits,
            );
            ui.horizontal(|ui| {
                if ui.button(RichText::new(tr("Run anyway")).color(theme::danger())).clicked() {
                    decision = Some(true);
                }
                if ui.button(tr("Cancel")).clicked() || ui.input(|i| i.key_pressed(Key::Escape)) {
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
    fn sql_server_pages_with_its_own_order_by() {
        let p = Paging { limit: true, first: 20, rows: 10 };
        let page = "\nOFFSET 20 ROWS FETCH NEXT 10 ROWS ONLY";
        for q in [
            "select * from #t order by a",
            "with c as (select top 3 * from t order by a) select * from c order by a",
            "select a from t union all select b from u order by 1",
        ] {
            assert_eq!(paged_sql(q, p, Dialect::SqlServer), Some(format!("{q}{page}")), "{q}");
        }
        assert_eq!(paged_sql("select a from t order by a; -- x", p, Dialect::SqlServer), Some(format!("select a from t order by a{page}")));
        for q in [
            "select * from t",
            "select *, row_number() over (order by a) from t",
            "select top 5 * from t order by a",
            "select * from t order by a offset 1 rows",
            "select * from t order by a for xml auto",
            "select * from t order by a option (recompile)",
            "select 1; select * from t order by a",
            "select 1 select * from t order by a",
            "update t set a = 1 select * from t order by a",
            "exec p",
        ] {
            assert!(paged_sql(q, p, Dialect::SqlServer).is_none(), "{q}");
        }
    }

    #[test]
    fn a_saved_result_is_fetched_again_with_the_limit_of_its_run() {
        let p = Paging { limit: true, first: 0, rows: 200 };
        for (sql, d) in [
            ("select * from t", Dialect::SqlServer),
            ("select * from t order by a", Dialect::SqlServer),
            ("select * from t limit 5", Dialect::MySql),
            ("select * from t", Dialect::MySql),
        ] {
            assert_eq!(reload_query(sql, p, false, p, d, 1000), Some((sql.to_string(), 1000)), "{sql}");
        }
        // A page chosen in the grid stays.
        assert_eq!(reload_query("select * from t", p, true, p, Dialect::MySql, 1000).unwrap().1, 200);
        // Never run again what could change data.
        for (sql, d) in [("select * from t; delete from u", Dialect::SqlServer), ("call p()", Dialect::MySql)] {
            assert!(reload_query(sql, p, false, p, d, 1000).is_none(), "{sql}");
        }
    }

    #[test]
    fn saved_edits_show_in_rows_that_cannot_be_fetched_again() {
        let text = |t: &str| Cell::Text(t.into());
        let mut rs = ResultSet { rows: vec![vec![text("1")], vec![text("2")]], total_rows: 2, ..Default::default() };
        let mut edits = GridEdits::default();
        edits.changed.insert((1, 0), text("3"));
        edits.deleted.insert(0);
        edits.new_rows.push(vec![None]);
        apply_edits(&mut rs, &edits);
        assert_eq!(rs.rows, vec![vec![text("3")], vec![Cell::Null]]);
        assert_eq!(rs.total_rows, 2);
    }

    #[test]
    fn a_table_joined_to_itself_is_not_editable() {
        let col = |alias: &str, name: &str| sqlvanta_core::db::ColumnMeta {
            name: name.into(),
            org_name: name.into(),
            table: alias.into(),
            org_table: "emp".into(),
            schema: "db".into(),
            type_name: String::new(),
            numeric: false,
            binary: false,
            primary_key: name == "id",
            not_null: false,
            auto_increment: false,
            unsigned: false,
        };
        let one = ResultSet { columns: vec![col("e", "id"), col("e", "name")], ..Default::default() };
        let two = ResultSet { columns: vec![col("e", "id"), col("m", "name")], ..Default::default() };
        assert_eq!(sources_of(&one, "", Dialect::MySql).0.len(), 1);
        assert!(sources_of(&two, "", Dialect::MySql).0.is_empty());
        // Without aliases the statement is read.
        let same = ResultSet { columns: vec![col("emp", "id"), col("emp", "name")], ..Default::default() };
        let join = "select e.id, m.name from emp e join emp m on m.id = e.mgr";
        for d in [Dialect::Postgres, Dialect::Sqlite] {
            assert_eq!(sources_of(&same, "select id, name from emp", d).0.len(), 1);
            let (sources, why) = sources_of(&same, join, d);
            assert!(sources.is_empty() && why.is_some());
        }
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
