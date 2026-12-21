//! SQL query tab: editor, execution, results, messages, plan and history.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use egui::{Key, Modifiers, RichText};
use sqlvanta_core::db::{CancelToken, ExecOptions, ResultSet, StatementOutcome};
use sqlvanta_core::engine::Connection;
use sqlvanta_core::sql::{classify, split_statements};
use sqlvanta_core::store::HistoryEntry;
use tokio::sync::Mutex;
use uuid::Uuid;

use super::{Action, AppCtx, ServerHandle, TabView};
use crate::runtime::{self, Task};
use crate::theme;
use crate::widgets::editor::{self, Completions, EditorState};
use crate::widgets::grid::{self, GridOptions, GridState};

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
    Messages,
    Plan,
    History,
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
    grids: Vec<GridState>,
    bottom: Bottom,
    plan: Option<Result<ResultSet, String>>,
    plan_json: Option<String>,
    plan_task: Task<(Result<ResultSet, String>, Option<String>)>,
    file: Option<PathBuf>,
    saved_sql: String,
    confirm: Option<(String, Vec<String>)>,
    history_filter: String,
    split: f32,
    catalog: Arc<std::sync::Mutex<Vec<(String, Vec<String>)>>>,
    catalog_task: Task<()>,
    catalog_db: Option<String>,
    last_elapsed: Option<Duration>,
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
            grids: Vec::new(),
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
            catalog_db: None,
            last_elapsed: None,
        }
    }

    pub fn with_file(mut self, path: PathBuf, sql: String) -> Self {
        self.title = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| self.title.clone());
        self.sql = sql.clone();
        self.saved_sql = sql;
        self.file = Some(path);
        self
    }

    fn running(&self) -> bool {
        self.run.is_running()
    }

    fn result_sets(&self) -> Vec<(usize, &ResultSet)> {
        let mut v = Vec::new();
        for (i, o) in self.outcomes.iter().enumerate() {
            for rs in &o.result_sets {
                v.push((i, rs));
            }
        }
        v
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
            // Retry once on a dropped connection when nothing ran.
            let lost = outcomes.first().map(|o| {
                o.error.as_deref().map(|e| e.contains("connection was lost") || e.contains("Not connected")).unwrap_or(false)
            });
            if lost == Some(true) {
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
            RunResult {
                outcomes,
                database,
                reconnected,
                elapsed: t0.elapsed(),
            }
        });
    }

    fn finish_run(&mut self, ctx: &mut AppCtx, r: RunResult) {
        self.started = None;
        self.last_elapsed = Some(r.elapsed);
        if r.reconnected {
            ctx.toasts.warn("The connection was lost and has been re-established.");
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
        let ddl = r.outcomes.iter().any(|o| {
            o.ok() && matches!(classify(&o.sql).0, sqlvanta_core::sql::StatementKind::Ddl)
        });
        if ddl {
            ctx.push(Action::Refresh {
                server: self.server.id,
                database: self.database.clone(),
            });
        }
        if let Some(err) = r.outcomes.iter().find(|o| !o.ok()) {
            self.editor.error_range = Some(err.start..err.end);
            self.editor.set_cursor(err.start);
        }
        self.outcomes = r.outcomes;
        self.grids = self.result_sets().iter().map(|_| GridState::default()).collect();
        let has_error = self.outcomes.iter().any(|o| !o.ok());
        self.bottom = if !has_error && !self.grids.is_empty() { Bottom::Result(0) } else { Bottom::Messages };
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
        let sql = sql.trim().trim_end_matches(';').to_string();
        if sql.is_empty() {
            return;
        }
        let session = self.server.session.clone();
        let db = self.database.clone();
        self.bottom = Bottom::Plan;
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

    fn load_catalog(&mut self, egui_ctx: &egui::Context) {
        let Some(db) = self.database.clone() else { return };
        if self.catalog_db.as_deref() == Some(db.as_str()) || self.catalog_task.is_running() {
            return;
        }
        self.catalog_db = Some(db.clone());
        let session = self.server.session.clone();
        let target = self.catalog.clone();
        self.catalog_task = runtime::spawn(egui_ctx, async move {
            if let Ok(mut c) = session.conn().await {
                if let Ok(cols) = c.all_columns(&db).await {
                    let list: Vec<(String, Vec<String>)> = cols
                        .into_iter()
                        .map(|(t, cs)| (t, cs.into_iter().map(|c| c.name).collect()))
                        .collect();
                    *target.lock().unwrap() = list;
                }
            }
        });
    }

    fn completions(&self, text: &str, cursor: usize) -> Completions {
        complete_basic(text, cursor, &self.catalog.lock().unwrap(), self.server.session.dialect())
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

/// Keyword / table / column completion used until a richer catalog is
/// available. Context: after FROM/JOIN/INTO/UPDATE → tables; after `x.` →
/// columns of table or alias x; otherwise everything.
pub fn complete_basic(
    text: &str,
    cursor: usize,
    catalog: &[(String, Vec<String>)],
    dialect: sqlvanta_core::engine::Dialect,
) -> Completions {
    use crate::widgets::editor::CompletionItem;
    let cursor = cursor.min(text.len());
    let before = &text[..cursor];
    let word_start = before
        .char_indices()
        .rev()
        .take_while(|(_, c)| c.is_alphanumeric() || *c == '_')
        .last()
        .map(|(i, _)| i)
        .unwrap_or(cursor);
    let prefix = before[word_start..].to_lowercase();
    let mut items = Vec::new();
    let quote = |n: &str| {
        if n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') && !n.chars().next().map(|c| c.is_ascii_digit()).unwrap_or(true) {
            n.to_string()
        } else {
            dialect.quote_ident(n)
        }
    };
    let pre = before[..word_start].trim_end();
    if let Some(qual) = pre.strip_suffix('.').map(|p| {
        p.rsplit(|c: char| !(c.is_alphanumeric() || c == '_' || c == '`' || c == '"'))
            .next()
            .unwrap_or("")
            .trim_matches(|c| c == '`' || c == '"')
            .to_string()
    }) {
        // Resolve alias: "<table> [AS] qual"
        let lower = text.to_lowercase();
        let mut table = qual.clone();
        for (t, _) in catalog {
            let tl = t.to_lowercase();
            for pat in [format!("{tl} as {}", qual.to_lowercase()), format!("{tl} {}", qual.to_lowercase())] {
                if lower.contains(&pat) {
                    table = t.clone();
                }
            }
        }
        if let Some((_, cols)) = catalog.iter().find(|(t, _)| t.eq_ignore_ascii_case(&table)) {
            for c in cols.iter().filter(|c| c.to_lowercase().starts_with(&prefix)) {
                items.push(CompletionItem { label: c.clone(), insert: quote(c), detail: table.clone(), kind: "column" });
            }
        }
        return Completions { replace_start: word_start, items };
    }
    let last_kw = pre
        .rsplit(|c: char| c.is_whitespace() || c == ',' || c == '(')
        .find(|w| !w.is_empty())
        .unwrap_or("")
        .to_ascii_uppercase();
    let want_tables = matches!(last_kw.as_str(), "FROM" | "JOIN" | "INTO" | "UPDATE" | "TABLE" | "DESCRIBE" | "DESC");
    for (t, _) in catalog {
        if t.to_lowercase().starts_with(&prefix) {
            items.push(CompletionItem { label: t.clone(), insert: quote(t), detail: String::new(), kind: "table" });
        }
    }
    if !want_tables {
        let lower = text.to_lowercase();
        for (t, cols) in catalog {
            if !lower.contains(&t.to_lowercase()) {
                continue;
            }
            for c in cols.iter().filter(|c| c.to_lowercase().starts_with(&prefix)) {
                items.push(CompletionItem { label: c.clone(), insert: quote(c), detail: t.clone(), kind: "column" });
            }
        }
        for k in crate::widgets::highlight::KEYWORDS.iter().chain(crate::widgets::highlight::FUNCTIONS) {
            if k.to_lowercase().starts_with(&prefix) && !prefix.is_empty() {
                items.push(CompletionItem { label: k.to_string(), insert: k.to_string(), detail: String::new(), kind: "keyword" });
            }
        }
    }
    items.truncate(200);
    Completions { replace_start: word_start, items }
}

impl TabView for QueryTab {
    fn title(&self) -> String {
        if self.dirty() {
            format!("{} •", self.title)
        } else {
            self.title.clone()
        }
    }
    fn icon(&self) -> &'static str {
        "🖹"
    }
    fn server(&self) -> Option<Uuid> {
        Some(self.server.id)
    }
    fn dirty(&self) -> bool {
        self.file.is_some() && self.sql != self.saved_sql
    }

    fn ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        let egui_ctx = ui.ctx().clone();
        if let Some(r) = self.run.take() {
            self.finish_run(ctx, r);
        }
        if let Some((t, j)) = self.plan_task.take() {
            self.plan = Some(t);
            self.plan_json = j;
        }
        let _ = self.catalog_task.take();
        if let Some(dbs) = self.db_task.take() {
            self.databases = dbs;
        }
        if self.databases.is_empty() && !self.db_task.is_running() {
            let session = self.server.session.clone();
            self.db_task = runtime::spawn(&egui_ctx, async move {
                match session.conn().await {
                    Ok(mut c) => c.list_databases().await.map(|v| v.into_iter().map(|d| d.name).collect()).unwrap_or_default(),
                    Err(_) => Vec::new(),
                }
            });
        }
        self.load_catalog(&egui_ctx);

        // Shortcuts (only when this tab is visible).
        let (run_cur, run_all, format, explain, save, stop) = ui.input_mut(|i| {
            (
                i.consume_key(Modifiers::COMMAND, Key::Enter) || i.consume_key(Modifiers::NONE, Key::F9),
                i.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::Enter) || i.consume_key(Modifiers::NONE, Key::F5),
                i.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::F),
                i.consume_key(Modifiers::COMMAND, Key::E),
                i.consume_key(Modifiers::COMMAND, Key::S),
                self.run.is_running() && i.consume_key(Modifiers::NONE, Key::Escape),
            )
        });
        if run_cur {
            self.request_run(ctx, &egui_ctx, true);
        }
        if run_all {
            self.request_run(ctx, &egui_ctx, false);
        }
        if format {
            self.sql = sqlvanta_core::sql::format_sql(&self.sql);
        }
        if explain {
            self.explain(&egui_ctx);
        }
        if save {
            self.save(ctx, false);
        }
        if stop {
            self.cancel_run();
        }

        // Toolbar.
        ui.horizontal(|ui| {
            let running = self.running();
            if ui
                .add_enabled(!running, egui::Button::new(RichText::new("▶ Run").color(theme::SUCCESS)))
                .on_hover_text("Run the statement at the cursor or the selection (Ctrl+Enter / F9)")
                .clicked()
            {
                self.request_run(ctx, &egui_ctx, true);
            }
            if ui
                .add_enabled(!running, egui::Button::new("⏩ Run all"))
                .on_hover_text("Run the whole script (Ctrl+Shift+Enter / F5)")
                .clicked()
            {
                self.request_run(ctx, &egui_ctx, false);
            }
            if ui
                .add_enabled(running, egui::Button::new(RichText::new("⏹ Stop").color(theme::DANGER)))
                .on_hover_text("Cancel the running statement (Esc)")
                .clicked()
            {
                self.cancel_run();
            }
            ui.separator();
            if ui.button("✨ Format").on_hover_text("Ctrl+Shift+F").clicked() {
                self.sql = sqlvanta_core::sql::format_sql(&self.sql);
            }
            if ui.button("📊 Explain").on_hover_text("Execution plan (Ctrl+E)").clicked() {
                self.explain(&egui_ctx);
            }
            if ui.button("🕘 History").clicked() {
                self.bottom = Bottom::History;
            }
            ui.separator();
            if ui.button("📂").on_hover_text("Open .sql file").clicked() {
                if let Some(p) = rfd::FileDialog::new().add_filter("SQL", &["sql", "txt"]).pick_file() {
                    match std::fs::read_to_string(&p) {
                        Ok(s) => {
                            self.sql = s.clone();
                            self.saved_sql = s;
                            self.title = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                            self.file = Some(p);
                        }
                        Err(e) => ctx.toasts.error(format!("Cannot open file: {e}")),
                    }
                }
            }
            if ui.button("💾").on_hover_text("Save (Ctrl+S)").clicked() {
                self.save(ctx, false);
            }
            ui.separator();
            ui.label("Database:");
            let current = self.database.clone().unwrap_or_else(|| "(none)".into());
            let mut chosen = None;
            egui::ComboBox::from_id_salt(("db", self.id))
                .selected_text(current)
                .width(180.0)
                .show_ui(ui, |ui| {
                    for d in &self.databases {
                        if ui.selectable_label(self.database.as_deref() == Some(d), d).clicked() {
                            chosen = Some(d.clone());
                        }
                    }
                });
            if let Some(d) = chosen {
                self.database = Some(d.clone());
                self.catalog_db = None;
                let conn = self.conn.clone();
                runtime::detach(async move {
                    if let Some(c) = conn.lock().await.as_mut() {
                        let _ = c.use_database(&d).await;
                    }
                });
            }
            if running {
                if let Some(t) = self.started {
                    ui.spinner();
                    ui.label(format!("{:.1}s", t.elapsed().as_secs_f32()));
                    egui_ctx.request_repaint_after(Duration::from_millis(100));
                }
            } else if let Some(e) = self.last_elapsed {
                ui.label(RichText::new(format!("Last run: {:.1} ms", e.as_secs_f64() * 1000.0)).color(theme::muted(ui)));
            }
            if self.server.session.profile().read_only {
                ui.label(RichText::new("READ-ONLY").color(theme::WARNING).strong());
            }
        });
        ui.separator();

        // Editor (top) and results (bottom) with a draggable splitter.
        let avail = ui.available_height();
        let editor_h = (avail * self.split).clamp(80.0, avail - 80.0);
        let font = ctx.settings.font_size;
        let dark = ctx.dark;
        let lines = ctx.settings.show_line_numbers;
        let id = egui::Id::unique(self.id).with("editor");
        let mut sql = std::mem::take(&mut self.sql);
        let catalog = self.catalog.clone();
        let dialect = self.server.session.dialect();
        ui.allocate_ui(egui::vec2(ui.available_width(), editor_h), |ui| {
            egui::Frame::new()
                .fill(ui.visuals().extreme_bg_color)
                .inner_margin(4.0)
                .show(ui, |ui| {
                    ui.set_min_height(editor_h - 8.0);
                    let mut provider = |t: &str, c: usize| complete_basic(t, c, &catalog.lock().unwrap(), dialect);
                    editor::code_editor(ui, id, &mut sql, &mut self.editor, font, lines, dark, &mut provider);
                });
        });
        self.sql = sql;
        let _ = self.completions("", 0);

        // Splitter handle.
        let (rect, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 6.0), egui::Sense::drag());
        if resp.dragged() {
            self.split = ((editor_h + resp.drag_delta().y) / avail).clamp(0.15, 0.85);
        }
        if resp.hovered() || resp.dragged() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeVertical);
        }
        ui.painter().hline(rect.x_range(), rect.center().y, ui.visuals().widgets.noninteractive.bg_stroke);

        // Bottom tabs.
        let sets: Vec<String> = self
            .result_sets()
            .iter()
            .enumerate()
            .map(|(i, (_, rs))| format!("Result {} ({}{})", i + 1, rs.total_rows, if rs.truncated { "+" } else { "" }))
            .collect();
        ui.horizontal(|ui| {
            for (i, label) in sets.iter().enumerate() {
                ui.selectable_value(&mut self.bottom, Bottom::Result(i), label);
            }
            let errors = self.outcomes.iter().filter(|o| !o.ok()).count();
            let msg = if errors > 0 { format!("Messages ({errors} error)") } else { "Messages".into() };
            ui.selectable_value(&mut self.bottom, Bottom::Messages, RichText::new(msg).color(if errors > 0 { theme::DANGER } else { ui.visuals().text_color() }));
            ui.selectable_value(&mut self.bottom, Bottom::Plan, "Plan");
            ui.selectable_value(&mut self.bottom, Bottom::History, "History");
            if let Bottom::Result(i) = self.bottom {
                if let Some((_, rs)) = self.result_sets().get(i) {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let rs = (*rs).clone();
                        crate::export::export_menu(ui, ctx, &rs, "query_result");
                        if rs.truncated {
                            ui.label(RichText::new(format!("showing first {} rows (row limit)", rs.rows.len())).color(theme::WARNING));
                        }
                    });
                }
            }
        });

        match self.bottom {
            Bottom::Result(i) => {
                let sets = self.result_sets().into_iter().map(|(_, r)| r.clone()).collect::<Vec<_>>();
                if let (Some(rs), Some(g)) = (sets.get(i), self.grids.get_mut(i)) {
                    grid::result_grid(
                        ui,
                        egui::Id::unique(self.id).with(("grid", i)),
                        rs,
                        g,
                        None,
                        &GridOptions {
                            editable: false,
                            font_size: font,
                            server_sort: None,
                        },
                    );
                }
            }
            Bottom::Messages => {
                egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                    if self.outcomes.is_empty() {
                        ui.label(RichText::new("Run a statement to see results here.  Ctrl+Enter runs the statement under the cursor.").color(theme::muted(ui)));
                    }
                    let mut jump = None;
                    for o in &self.outcomes {
                        ui.horizontal_wrapped(|ui| {
                            let (icon, color) = if o.ok() { ("✔", theme::SUCCESS) } else { ("✖", theme::DANGER) };
                            ui.label(RichText::new(icon).color(color));
                            if ui.link(RichText::new(format!("Line {}", o.line)).small()).clicked() {
                                jump = Some(o.start);
                            }
                            ui.label(RichText::new(first_line(&o.sql)).monospace());
                        });
                        ui.indent(("msg", o.start), |ui| {
                            let text = o.summary();
                            ui.label(RichText::new(text).color(if o.ok() { theme::muted(ui) } else { theme::DANGER }));
                            if !o.info.is_empty() {
                                ui.label(RichText::new(&o.info).small().color(theme::muted(ui)));
                            }
                        });
                    }
                    if let Some(j) = jump {
                        self.editor.set_cursor(j);
                    }
                });
            }
            Bottom::Plan => {
                if self.plan_task.is_running() {
                    ui.spinner();
                }
                match &self.plan {
                    None => {
                        ui.label(RichText::new("Press Explain (Ctrl+E) to see how the server will execute the statement at the cursor.").color(theme::muted(ui)));
                    }
                    Some(Err(e)) => {
                        ui.colored_label(theme::DANGER, e);
                    }
                    Some(Ok(rs)) => {
                        let rs = rs.clone();
                        let json = self.plan_json.clone();
                        crate::plan_view::plan_ui(ui, egui::Id::unique(self.id).with("plan"), &rs, json.as_deref(), font);
                    }
                }
            }
            Bottom::History => {
                ui.horizontal(|ui| {
                    ui.label("🔍");
                    ui.text_edit_singleline(&mut self.history_filter);
                    if ui.button("Clear history").clicked() {
                        let _ = ctx.history.clear();
                    }
                });
                let mut insert = None;
                egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                    for e in ctx.history.search(&self.history_filter).take(500) {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(if e.ok { "✔" } else { "✖" }).color(if e.ok { theme::SUCCESS } else { theme::DANGER }));
                            ui.label(RichText::new(e.at.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M:%S").to_string()).small().color(theme::muted(ui)));
                            ui.label(RichText::new(format!("{} · {} ms", e.connection, e.duration_ms)).small().color(theme::muted(ui)));
                            if ui.add(egui::Label::new(RichText::new(first_line(&e.sql)).monospace()).sense(egui::Sense::click())).on_hover_text(&e.sql).double_clicked() {
                                insert = Some(e.sql.clone());
                            }
                        });
                    }
                });
                if let Some(s) = insert {
                    if !self.sql.ends_with('\n') && !self.sql.is_empty() {
                        self.sql.push('\n');
                    }
                    self.sql.push_str(&s);
                    self.sql.push_str(";\n");
                }
            }
        }

        // Destructive statement confirmation.
        if let Some((sql, dangers)) = self.confirm.clone() {
            let mut decision = None;
            egui::Modal::new(egui::Id::unique(self.id).with("confirm")).show(&egui_ctx, |ui| {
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
                    self.start_run(ctx, &egui_ctx, sql, offset);
                }
                Some(false) => self.confirm = None,
                None => {}
            }
        }
    }
}
