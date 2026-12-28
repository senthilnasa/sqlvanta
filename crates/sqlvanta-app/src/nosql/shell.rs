//! The query tab of MongoDB: mongosh-like statements with their results.

use crate::i18n::tr;
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use egui::{Key, Modifiers, RichText};
use sqlvanta_core::assist::{mongo_explainable, read_mongo_plan};
use sqlvanta_core::engine::Session;
use sqlvanta_core::mongo::shell::{self, Action as Statement};
use sqlvanta_core::mongo::{data, doc, Document, MongoSession};
use sqlvanta_core::store::{HistoryEntry, SavedTab};

use super::pane::ScriptPane;
use super::view::DocsView;
use super::{confirm, mongo_task, Ask};
use crate::icons::Icon;
use crate::plan_view::{self, PlanNode};
use crate::runtime::{self, Task};
use crate::tabs::assist::{Host, Panel};
use crate::tabs::{self, AppCtx, Cmd, ServerHandle, TabStatus, TabView};
use crate::theme;
use crate::widgets::editor::{CompletionItem, Completions};
use crate::widgets::strip::{strip, StripEvent, StripTab};

/// Documents shown of one result, unless the statement limits itself.
const RESULT_LIMIT: usize = 1000;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Lower {
    Result,
    Plan,
    Messages,
    History,
}

#[derive(Default)]
struct Report {
    messages: Vec<(bool, String)>,
    /// The statement that failed, and why.
    failed: Option<(String, String)>,
    /// A statement that changes something was run.
    wrote: bool,
    documents: Option<Vec<Document>>,
    truncated: bool,
    plan: Option<Document>,
    database: String,
    took: Duration,
}

pub struct ShellTab {
    server: ServerHandle,
    database: String,
    pane: ScriptPane,
    split: f32,
    lower: Lower,
    run: Task<Report>,
    started: Option<Instant>,
    tag: String,
    docs: DocsView,
    truncated: bool,
    plan: Option<PlanNode>,
    messages: Vec<(bool, String)>,
    took: Option<Duration>,
    history_filter: String,
    ask: Option<Ask<Vec<(usize, String)>>>,
    collections: HashMap<String, Arc<Vec<String>>>,
    loading: Task<Result<(String, Vec<String>), String>>,
    assist: Panel,
    failed: Option<(String, String)>,
}

impl ShellTab {
    pub fn new(server: ServerHandle, database: Option<String>, text: String, number: usize) -> Self {
        Self::with_pane(server, database, ScriptPane::new(tr!("Query {number}", number = number), text))
    }

    pub fn restore(server: ServerHandle, saved: SavedTab, _number: usize) -> Self {
        let database = saved.database.clone();
        let talk = saved.talk.clone();
        let mut tab = Self::with_pane(server, database, ScriptPane::restore(saved));
        tab.assist.restore(talk);
        tab
    }

    fn with_pane(server: ServerHandle, database: Option<String>, pane: ScriptPane) -> Self {
        let database = database.filter(|d| !d.is_empty()).unwrap_or_else(|| "test".into());
        Self {
            server,
            database,
            pane,
            split: 0.45,
            lower: Lower::Result,
            run: Task::idle(),
            started: None,
            tag: format!("sqlvanta-{}", uuid::Uuid::new_v4()),
            docs: DocsView::default(),
            truncated: false,
            plan: None,
            messages: Vec::new(),
            took: None,
            history_filter: String::new(),
            ask: None,
            collections: HashMap::new(),
            loading: Task::idle(),
            assist: Panel::default(),
            failed: None,
        }
    }

    /// The statements to run with their line numbers: the selection, the one
    /// at the cursor, or all of them.
    fn statements(&self, all: bool) -> Vec<(usize, String)> {
        let text = &self.pane.text;
        let line = |at: usize| text[..at].matches('\n').count() + 1;
        let (base, chosen) = match self.pane.editor.selection.clone().filter(|r| r.end <= text.len() && !r.is_empty()) {
            Some(r) => (r.start, &text[r]),
            None if all => (0, text.as_str()),
            None => {
                return shell::statement_at(text, self.pane.editor.cursor.min(text.len()))
                    .map(|r| vec![(line(r.start), text[r].to_string())])
                    .unwrap_or_default();
            }
        };
        shell::split(chosen).into_iter().map(|r| (line(base + r.start), chosen[r].to_string())).collect()
    }

    fn request(&mut self, egui: &egui::Context, all: bool) {
        if self.run.is_running() {
            return;
        }
        let statements = self.statements(all);
        let dangers: Vec<String> = statements
            .iter()
            .filter_map(|(_, s)| match shell::parse(s).ok()?.action {
                Statement::Run { command, .. } => shell::danger(&command),
                _ => None,
            })
            .collect();
        if dangers.is_empty() || self.server.session.profile().read_only {
            self.start(egui, statements);
        } else {
            let message = dangers.join("\n");
            self.ask = Some(Ask::new(tr("Confirm destructive statements"), message, tr("Run anyway"), statements));
        }
    }

    fn start(&mut self, egui: &egui::Context, statements: Vec<(usize, String)>) {
        if statements.is_empty() {
            return;
        }
        self.assist.fix = None;
        self.started = Some(Instant::now());
        let session = self.server.session.clone();
        let (database, tag, name) = (self.database.clone(), self.tag.clone(), self.server.name.clone());
        self.run = runtime::spawn(egui, execute(session, database, tag, name, statements));
    }

    fn explain(&mut self, egui: &egui::Context) {
        if self.run.is_running() {
            return;
        }
        let Some((line, text)) = self.statements(false).into_iter().next() else { return };
        self.started = Some(Instant::now());
        let session = self.server.session.clone();
        let database = self.database.clone();
        self.run = runtime::spawn(egui, async move {
            let started = Instant::now();
            let mut report = Report { database: database.clone(), ..Default::default() };
            let result = async {
                let m = session.as_mongo().ok_or_else(|| tr("Not a MongoDB connection").to_string())?;
                let s = shell::parse(&text).map_err(|e| e.to_string())?;
                let Statement::Run { command, .. } = s.action else { return Err(tr("Only queries can be explained").to_string()) };
                let db = s.database.unwrap_or(database);
                m.explain(&db, command, "executionStats").await.map_err(|e| e.to_string())
            }
            .await;
            match result {
                Ok(d) => report.plan = Some(d),
                Err(e) => report.messages.push((false, tr!("Line {line}: {e}", line = line, e = e))),
            }
            report.took = started.elapsed();
            report
        });
    }

    fn cancel(&mut self, egui: &egui::Context) {
        if self.run.is_running() {
            let tag = self.tag.clone();
            let _ = mongo_task!(egui, self.server.session, |m| m.cancel(&tag));
        }
    }

    fn poll(&mut self, egui: &egui::Context) {
        if let Some(r) = self.run.take() {
            self.started = None;
            self.took = Some(r.took);
            if self.database != r.database {
                self.database = r.database;
            }
            let failed = r.messages.iter().any(|m| !m.0);
            self.messages = r.messages;
            self.truncated = r.truncated;
            self.failed = r.failed;
            if r.wrote {
                self.assist.forget_schema();
            }
            if let Some(p) = r.plan {
                self.plan = Some(plan_node(&data::plan(&p)));
                self.lower = Lower::Plan;
            } else if let Some(d) = r.documents {
                self.docs.set(d);
                self.lower = if failed { Lower::Messages } else { Lower::Result };
            } else {
                self.docs.set(Vec::new());
                self.lower = Lower::Messages;
            }
            // Statements may have added or dropped collections.
            self.collections.clear();
        }
        if let Some(Ok((db, names))) = self.loading.take() {
            self.collections.insert(db, Arc::new(names));
        }
        if !self.collections.contains_key(&self.database) && !self.loading.is_running() {
            let db = self.database.clone();
            self.loading = mongo_task!(egui, self.server.session, |m| async {
                m.collections(&db).await.map(|l| (db.clone(), l.into_iter().map(|c| c.name).collect()))
            });
        }
    }

    fn lower_ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        let mut tabs = vec![(Lower::Result, Icon::Grid, tr("Result"))];
        if self.plan.is_some() {
            tabs.push((Lower::Plan, Icon::Chart, tr("Plan")));
        }
        tabs.push((Lower::Messages, Icon::Message, tr("Messages")));
        tabs.push((Lower::History, Icon::Clock, tr("History")));
        let list: Vec<StripTab> = tabs
            .iter()
            .map(|(_, icon, l)| StripTab { icon: Some(*icon), label: l.to_string(), tip: String::new(), closable: false, color: None })
            .collect();
        let active = tabs.iter().position(|t| t.0 == self.lower).unwrap_or(0);
        let id = egui::Id::unique(("shell", self.pane.id));
        if let Some(StripEvent::Select(i)) = strip(ui, id.with("strip"), &list, active, false, theme::strip(ctx.dark), &mut |_, _| {}) {
            self.lower = tabs[i].0;
        }
        egui::Frame::new().inner_margin(egui::Margin::symmetric(6, 3)).show(ui, |ui| match self.lower {
            Lower::Result => {
                ui.horizontal_wrapped(|ui| {
                    self.docs.switch(ui);
                    ui.separator();
                    ui.label(trn!("{count} document", "{count} documents", self.docs.documents.len(), count = self.docs.documents.len()));
                    if self.truncated {
                        let more = tr!("only the first {limit}; add .skip() or .limit()", limit = RESULT_LIMIT);
                        ui.label(RichText::new(more).color(theme::warning()));
                    }
                    if ui.add_enabled(!self.docs.documents.is_empty(), egui::Button::new(tr("Export…")).small()).clicked() {
                        self.docs.export(ctx, "result");
                    }
                });
                self.docs.ui(ui, id.with("docs"), ctx);
            }
            Lower::Plan => {
                egui::ScrollArea::both().auto_shrink([false, false]).show(ui, |ui| {
                    if let Some(p) = &self.plan {
                        plan_view::tree_ui(ui, p);
                    }
                });
            }
            Lower::Messages => {
                let mut fix = false;
                egui::ScrollArea::both().auto_shrink([false, false]).show(ui, |ui| {
                    for (ok, m) in &self.messages {
                        let color = if *ok { ui.visuals().text_color() } else { theme::danger() };
                        ui.add(egui::Label::new(RichText::new(m).monospace().color(color)).wrap_mode(egui::TextWrapMode::Wrap));
                    }
                    if self.failed.is_some() {
                        let tip = tr("Opens the assistant on this statement and error. Nothing is sent until you press Send.");
                        fix = ui.small_button(tr("Fix with AI")).on_hover_text(tip).clicked();
                    }
                });
                if let (true, Some((statement, error))) = (fix, self.failed.clone()) {
                    self.assist.fix_error(statement, error);
                }
            }
            Lower::History => {
                if let Some(text) = history_ui(ui, ctx, &self.server.name, &mut self.history_filter) {
                    self.pane.editor.insert(&mut self.pane.text, &text);
                }
            }
        });
    }
}

impl Host for ShellTab {
    fn id(&self) -> egui::Id {
        egui::Id::unique(("shell-assist", self.pane.id))
    }

    fn session(&self) -> Arc<Session> {
        self.server.session.clone()
    }

    fn database(&self) -> Option<String> {
        Some(self.database.clone())
    }

    fn statement(&self) -> String {
        self.statements(false).into_iter().map(|s| s.1).collect::<Vec<_>>().join("\n")
    }

    fn last_error(&self) -> (String, String) {
        self.failed.clone().unwrap_or_default()
    }

    fn selection(&self) -> Option<bool> {
        Some(self.pane.editor.selection.as_ref().is_some_and(|s| !s.is_empty()))
    }

    fn insert(&mut self, code: &str) {
        self.pane.editor.insert_block(&mut self.pane.text, code);
    }

    fn replace(&mut self, code: &str) {
        self.pane.editor.insert(&mut self.pane.text, code);
    }

    fn busy(&self) -> bool {
        self.run.is_running()
    }

    fn explainable(&self, statement: &str) -> Option<String> {
        mongo_explainable(statement)
    }

    fn plan(&self, statement: String) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send>> {
        Box::pin(read_mongo_plan(self.server.session.clone(), self.database.clone(), statement))
    }
}

/// The history of this connection; returns what was double-clicked.
pub fn history_ui(ui: &mut egui::Ui, ctx: &mut AppCtx, connection: &str, filter: &mut String) -> Option<String> {
    ui.add(egui::TextEdit::singleline(filter).hint_text(tr("Search history (double-click inserts)")).desired_width(300.0));
    let entries: Vec<&HistoryEntry> = ctx.history.search(filter).filter(|e| e.connection == connection).take(2000).collect();
    let mut picked = None;
    let height = ui.text_style_height(&egui::TextStyle::Monospace) + 2.0;
    egui::ScrollArea::both().auto_shrink([false, false]).show_rows(ui, height, entries.len(), |ui, range| {
        for e in &entries[range] {
            ui.horizontal(|ui| {
                let at = e.at.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M:%S");
                let color = if e.ok { theme::muted(ui) } else { theme::danger() };
                ui.label(RichText::new(tr!("[{at}] {duration_ms} ms", at = at, duration_ms = e.duration_ms)).monospace().color(color));
                let line: String = e.sql.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(300).collect();
                let label = egui::Label::new(RichText::new(line).monospace()).sense(egui::Sense::click());
                let r = ui.add(label.wrap_mode(egui::TextWrapMode::Extend)).on_hover_text(&e.sql);
                if r.double_clicked() {
                    picked = Some(e.sql.clone());
                }
            });
        }
    });
    picked
}

fn plan_node(s: &data::PlanStep) -> PlanNode {
    PlanNode {
        label: s.title.clone(),
        detail: s.details.clone(),
        cost: None,
        rows: s.rows,
        warning: s.warning.clone(),
        children: s.children.iter().map(plan_node).collect(),
    }
}

async fn statement(m: &MongoSession, database: &mut String, tag: &str, text: &str, report: &mut Report) -> sqlvanta_core::Result<String> {
    let s = shell::parse(text)?;
    let db = s.database.clone().unwrap_or_else(|| database.clone());
    Ok(match s.action {
        Statement::Use(name) => {
            *database = name;
            tr!("Switched to database {database}", database = database)
        }
        Statement::Databases => {
            let list = m.databases().await?;
            report.documents = Some(list.into_iter().map(|d| doc! { "name": d.name, "sizeOnDisk": d.size }).collect());
            tr("Databases listed").to_string()
        }
        Statement::Run { command, cursor } => match s.explain {
            Some(verbosity) => {
                report.plan = Some(m.explain(&db, command, &verbosity).await?);
                tr("Explained").to_string()
            }
            None => {
                let reply = m.run(&db, command, cursor, RESULT_LIMIT, tag).await?;
                let n = reply.documents.len();
                report.truncated = reply.truncated;
                report.documents = Some(reply.documents);
                trn!("{n} document", "{n} documents", n, n = n)
            }
        },
    })
}

async fn execute(session: Arc<Session>, mut database: String, tag: String, name: String, statements: Vec<(usize, String)>) -> Report {
    let started = Instant::now();
    let mut report = Report::default();
    let Some(m) = session.as_mongo() else { return report };
    for (line, text) in statements {
        let one = Instant::now();
        let result = statement(m, &mut database, &tag, &text, &mut report).await;
        report.wrote |=
            matches!(shell::parse(&text), Ok(s) if matches!(&s.action, Statement::Run { command, .. } if shell::is_write(command)));
        let took = one.elapsed();
        tabs::log_sql(&name, &database, &text, result.is_ok(), took);
        match result {
            Ok(message) => report
                .messages
                .push((true, tr!("Line {line}: {message}  ({ms} ms)", line = line, message = message, ms = took.as_millis()))),
            Err(e) => {
                report.messages.push((false, tr!("Line {line}: {e}", line = line, e = e)));
                report.failed = Some((text, e.to_string()));
                break;
            }
        }
    }
    report.database = database;
    report.took = started.elapsed();
    report
}

/// Methods after a dot, collections and calls after `db.`.
fn complete(collections: &[String], text: &str, cursor: usize) -> Completions {
    let before = &text[..cursor.min(text.len())];
    let start = before
        .rfind(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
        .map_or(0, |i| i + before[i..].chars().next().map_or(1, char::len_utf8));
    let (head, word) = before.split_at(start);
    let item = |label: &str, insert: String, kind| CompletionItem { label: label.to_string(), insert, detail: String::new(), kind };
    let mut items = Vec::new();
    if head.ends_with("db.") {
        items.extend(collections.iter().map(|c| item(c, c.clone(), "table")));
        items.extend(shell::DB_METHODS.iter().map(|m| item(m, m.to_string(), "function")));
    } else if head.ends_with('.') {
        items.extend(shell::METHODS.iter().map(|m| item(m, m.to_string(), "function")));
    } else if word.starts_with('$') {
        const OPERATORS: &[&str] = &[
            "$and",
            "$or",
            "$not",
            "$nor",
            "$eq",
            "$ne",
            "$gt",
            "$gte",
            "$lt",
            "$lte",
            "$in",
            "$nin",
            "$exists",
            "$type",
            "$regex",
            "$expr",
            "$elemMatch",
            "$size",
            "$all",
            "$set",
            "$unset",
            "$inc",
            "$push",
            "$pull",
            "$addToSet",
            "$match",
            "$group",
            "$sort",
            "$limit",
            "$skip",
            "$project",
            "$lookup",
            "$unwind",
            "$count",
            "$sum",
            "$avg",
            "$min",
            "$max",
            "$first",
            "$last",
            "$addFields",
            "$facet",
            "$out",
            "$merge",
        ];
        items.extend(OPERATORS.iter().map(|o| item(o, o.to_string(), "keyword")));
    }
    items.retain(|i| i.label.to_lowercase().starts_with(&word.to_lowercase()));
    Completions { replace_start: start, items }
}

impl TabView for ShellTab {
    fn running(&self) -> bool {
        self.run.is_running()
    }

    fn title(&self) -> String {
        self.pane.shown_title()
    }

    fn icon(&self) -> Icon {
        Icon::NewQuery
    }

    fn tip(&self) -> String {
        tr!("{title} — database {database}", title = self.pane.shown_title(), database = self.database)
    }

    fn server(&self) -> Option<uuid::Uuid> {
        Some(self.server.id)
    }

    fn database(&self) -> Option<String> {
        Some(self.database.clone())
    }

    fn dirty(&self) -> bool {
        self.pane.dirty()
    }

    fn snapshot(&self) -> Option<SavedTab> {
        let mut saved = self.pane.snapshot(Some(self.database.clone()));
        saved.talk = self.assist.saved();
        Some(saved)
    }

    fn busy(&mut self) -> bool {
        self.run.working()
    }

    fn status(&self) -> TabStatus {
        TabStatus {
            message: match self.started {
                Some(t) => tr!("Running… {as_secs_f64} s", as_secs_f64 = format!("{:.1}", t.elapsed().as_secs_f64())),
                None => String::new(),
            },
            exec: self.took,
            total: None,
            rows: Some(self.docs.documents.len() as u64),
            line_col: Some(self.pane.editor.line_col(&self.pane.text)),
        }
    }

    fn command(&mut self, cmd: &Cmd, ctx: &mut AppCtx, egui: &egui::Context) -> bool {
        match cmd {
            Cmd::RunCurrent => self.request(egui, false),
            Cmd::RunSelected => {
                if self.pane.selected().is_some() {
                    self.request(egui, false);
                }
            }
            Cmd::RunAll => {
                self.pane.editor.selection = None;
                self.request(egui, true);
            }
            Cmd::Stop => self.cancel(egui),
            Cmd::Explain => self.explain(egui),
            Cmd::ExportResult => self.docs.export(ctx, "result"),
            Cmd::NextView => self.docs.next_mode(),
            Cmd::ShowChart => {
                self.docs.mode = super::view::Mode::Chart;
                self.lower = Lower::Result;
            }
            Cmd::ShowHistory => self.lower = Lower::History,
            Cmd::SetDatabase(d) => self.database = d.clone(),
            Cmd::ToggleAssistant => self.assist.toggle(),
            Cmd::ExplainTable(collection) => self.assist.explain_table(collection),
            other => return self.pane.command(other, ctx, egui, "//", "js"),
        }
        true
    }

    fn ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        let egui = ui.ctx().clone();
        self.poll(&egui);
        if self.run.is_running() {
            egui.request_repaint_after(Duration::from_millis(100));
            if ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
                self.cancel(&egui);
            }
        }
        ui.spacing_mut().item_spacing.y = 0.0;
        let whole = ui.available_rect_before_wrap();
        let mut panel = std::mem::take(&mut self.assist);
        let full = panel.split(self, ui, whole, ctx);
        self.assist = panel;
        let (show_editor, show_lower) = (ctx.panes.editor, ctx.panes.results || !ctx.panes.editor);
        let editor_h = match (show_editor, show_lower) {
            (true, true) => (full.height() * self.split).clamp(60.0, (full.height() - 80.0).max(60.0)),
            (true, false) => full.height(),
            _ => 0.0,
        };
        if show_editor {
            let rect = full.with_max_y(full.top() + editor_h);
            let mut top = ui.new_child(egui::UiBuilder::new().max_rect(rect));
            top.set_clip_rect(rect.intersect(ui.clip_rect()));
            egui::Frame::new().fill(theme::tree_bg(ctx.dark)).inner_margin(egui::Margin::symmetric(8, 2)).show(&mut top, |ui| {
                ui.set_width(ui.available_width());
                let hint = tr!("Database {database}.  mongosh-like statements: db.collection.find({…}), aggregate, show collections, use name. No JavaScript.", database = self.database);
                ui.add(egui::Label::new(RichText::new(hint).small().color(theme::muted(ui))).truncate());
            });
            let collections = self.collections.get(&self.database).cloned().unwrap_or_default();
            let mut provider = |t: &str, c: usize| complete(&collections, t, c);
            self.pane.ui(&mut top, ctx, &mut provider);
        }
        if show_lower {
            let top = full.top() + editor_h;
            if show_editor {
                let bar = egui::Rect::from_min_size(egui::pos2(full.left(), top), egui::vec2(full.width(), 5.0));
                let r = ui.interact(bar, egui::Id::unique(("shell-split", self.pane.id)), egui::Sense::drag());
                if r.dragged() {
                    self.split = ((editor_h + r.drag_delta().y) / full.height()).clamp(0.1, 0.9);
                }
                if r.hovered() || r.dragged() {
                    egui.set_cursor_icon(egui::CursorIcon::ResizeVertical);
                }
            }
            let rect = full.with_min_y(top + if show_editor { 5.0 } else { 0.0 });
            let mut low = ui.new_child(egui::UiBuilder::new().max_rect(rect));
            low.set_clip_rect(rect.intersect(ui.clip_rect()));
            self.lower_ui(&mut low, ctx);
        }
        ui.advance_cursor_after_rect(whole);
        let id = egui::Id::unique(("shell-ask", self.pane.id));
        if let Some(statements) = confirm(&egui, id, &mut self.ask) {
            self.start(&egui, statements);
        }
    }
}
