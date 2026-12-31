//! The assistant panel beside an editor: a conversation about the statements
//! of an SQL query tab, a MongoDB query tab or a Redis console. Nothing is
//! sent before the user presses Send, what will be sent can be read first,
//! and nothing an answer holds is ever run.

use crate::i18n::tr;
use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use egui::{Key, KeyboardShortcut, Modifiers, RichText};
use sqlvanta_core::assist::{
    self, compose, read_indexes, read_outline, read_rows, Action, AssistConfig, AssistError, CancellationToken, Finish, Fit, Inputs,
    Language, Materials, Prepared, ProviderKind, Redactor, Schema, ServerInfo, Turn,
};
use sqlvanta_core::engine::Session;

use sqlvanta_core::store::SavedTurn;

use crate::icons::Icon;
use crate::runtime::{self, Task};
use crate::tabs::{self, AppCtx};
use crate::theme;

/// The plan is asked for once the statement has stayed the same this long.
const SETTLE: Duration = Duration::from_millis(600);
/// The most of a conversation kept with its tab across restarts.
const KEPT_TURNS: usize = 20;
const KEPT_BYTES: usize = 200_000;

struct Said {
    /// What the user asked for, as shown.
    asked: String,
    turn: Turn,
    /// How it ended, when not simply done; true = an error.
    note: Option<(String, bool)>,
}

struct Streaming {
    text: Arc<std::sync::Mutex<String>>,
    task: Task<Result<Finish, AssistError>>,
    cancel: CancellationToken,
    /// Something the user should know about how the request was handled.
    notice: Arc<std::sync::Mutex<String>>,
}

type Loaded<T> = Option<(String, Result<T, String>)>;
/// Index descriptions by table.
type Indexes = Vec<(String, Vec<String>)>;

/// What the panel needs of the tab it belongs to.
pub trait Host {
    /// Unique to the tab.
    fn id(&self) -> egui::Id;
    fn session(&self) -> Arc<Session>;
    /// The database requests are about; a number for Redis.
    fn database(&self) -> Option<String>;
    /// The statement a request is about: the selected or current one.
    fn statement(&self) -> String;
    /// The statement that failed last, and its error.
    fn last_error(&self) -> (String, String);
    /// Whether text is selected; `None` when answers cannot replace it.
    fn selection(&self) -> Option<bool>;
    /// Put the code of an answer into the editor. It is not run.
    fn insert(&mut self, code: &str);
    fn replace(&mut self, _code: &str) {}
    /// Whether the tab is running something.
    fn busy(&self) -> bool;
    /// `statement` as the server can be asked for its plan, which must not
    /// run it.
    fn explainable(&self, _statement: &str) -> Option<String> {
        None
    }
    fn plan(&self, _statement: String) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send>> {
        Box::pin(async { Err(tr("There is no plan here").into()) })
    }
}

/// The words that differ between the kinds of connection.
struct Words {
    /// What the described entries are.
    entries: &'static str,
    names: &'static str,
    reading: &'static str,
    copied: &'static str,
    include: &'static str,
    target: &'static str,
    failed: &'static str,
    plan: &'static str,
    ask: &'static str,
    write: &'static str,
    sampled: &'static str,
}

fn words(language: Language) -> Words {
    match language {
        Language::Sql => Words {
            entries: tr("Tables"),
            names: tr("Table names"),
            reading: tr("Reading table and column names…"),
            copied: tr("SQL in answers is only ever copied into the editor; you run it yourself."),
            include: tr("Include the selected or current statement"),
            target: tr("The selected statement, or the one at the cursor."),
            failed: tr("The statement that failed in the last run, with the server's error message."),
            plan: tr("The statement at the cursor, with the server's execution plan (EXPLAIN; it is not run)."),
            ask: tr("Ask about your SQL or database"),
            write: tr("Describe the query, e.g. the ten newest orders with their customer"),
            sampled: tr("⚠ Sample rows of your tables are sent."),
        },
        Language::Mongo => Words {
            entries: tr("Collections"),
            names: tr("Collection names"),
            reading: tr("Reading collection and field names…"),
            copied: tr("Statements in answers are only ever copied into the editor; you run them yourself."),
            include: tr("Include the selected or current statement"),
            target: tr("The selected statement, or the one at the cursor."),
            failed: tr("The statement that failed in the last run, with the server's error message."),
            plan: tr("The statement at the cursor, with the server's query plan (explain; it is not run)."),
            ask: tr("Ask about your data or a query"),
            write: tr("Describe the query, e.g. the ten newest orders over 100"),
            sampled: tr("⚠ Sample documents of your collections are sent."),
        },
        Language::Redis => Words {
            entries: tr("Key patterns"),
            names: tr("Key names"),
            reading: tr("Reading key names…"),
            copied: tr("Commands in answers are only ever copied into the console; you run them yourself."),
            include: tr("Include the typed commands, or the last ones run"),
            target: tr("The commands typed in the console, or the last ones run."),
            failed: tr("The command that failed in the last run, with the server's error message."),
            plan: tr("The commands typed in the console, or the last ones run."),
            ask: tr("Ask about your keys or commands"),
            write: tr("Describe it, e.g. make one session live an hour longer"),
            sampled: tr("⚠ Names and values of a few keys are sent."),
        },
    }
}

fn language_of(host: &dyn Host) -> Language {
    Language::of(host.session().kind())
}

#[derive(Default)]
pub struct Panel {
    pub open: bool,
    width: f32,
    action: Action,
    input: String,
    /// Send the statement at the cursor with a question.
    without_sql: bool,
    table: String,
    talk: Vec<Said>,
    stream: Option<Streaming>,
    /// Table and column names, by database.
    schema: Loaded<Arc<Schema>>,
    schema_task: Task<(String, Result<Arc<Schema>, String>)>,
    /// Sample rows by table, of the database named in the schema.
    samples: BTreeMap<String, String>,
    samples_task: Task<(String, Vec<(String, String)>)>,
    indexes_task: Task<(String, Indexes)>,
    /// Tables the user picked to be described, and the filter of that list.
    picked: Vec<String>,
    filter: String,
    /// The execution plan, by database and statement.
    plan: Loaded<String>,
    plan_task: Task<(String, Result<String, String>)>,
    plan_wanted: Option<(String, Instant)>,
    /// What the compatible server and model are, by address and model.
    server: Option<(String, ServerInfo)>,
    server_task: Task<(String, ServerInfo)>,
    /// The request as it would be sent, and what it was made of.
    prepared: Option<(u64, Result<Prepared, String>)>,
    focus_input: bool,
    /// The failed statement "Fix error" is about, when it was picked in
    /// Messages; otherwise the first that failed.
    pub fix: Option<(String, String)>,
    /// The request of the last answer, for Retry and Regenerate.
    last: Option<Sent>,
}

/// A request that was sent, and what allowed it.
struct Sent {
    prepared: Prepared,
    /// What was typed, to give back when the request fails.
    typed: String,
    /// Sharing of schema and of sample rows at the time.
    shared: (bool, bool),
}

impl Drop for Panel {
    fn drop(&mut self) {
        if let Some(s) = &self.stream {
            s.cancel.cancel();
        }
    }
}

impl Panel {
    /// The names or the structure changed: read them again when next needed.
    pub fn forget_schema(&mut self) {
        self.schema = None;
        self.samples.clear();
        self.plan = None;
        self.prepared = None;
    }

    /// The conversation as kept with the tab: the latest exchanges, within
    /// bounds. It never holds the key.
    pub fn saved(&self) -> Vec<SavedTurn> {
        let mut size = 0;
        let mut out: Vec<SavedTurn> = self
            .talk
            .iter()
            .rev()
            .take(KEPT_TURNS)
            .take_while(|s| {
                size += s.asked.len() + s.turn.sent.len() + s.turn.answer.len();
                size <= KEPT_BYTES
            })
            .map(|s| SavedTurn {
                asked: s.asked.clone(),
                sent: s.turn.sent.clone(),
                answer: s.turn.answer.clone(),
                note: s.note.as_ref().map(|n| n.0.clone()).unwrap_or_default(),
                failed: s.note.as_ref().is_some_and(|n| n.1),
            })
            .collect();
        out.reverse();
        out
    }

    pub fn restore(&mut self, saved: Vec<SavedTurn>) {
        self.talk = saved
            .into_iter()
            .map(|t| Said {
                asked: t.asked,
                turn: Turn { sent: t.sent, answer: t.answer },
                note: (!t.note.is_empty()).then_some((t.note, t.failed)),
            })
            .collect();
    }

    fn stop(&mut self) {
        if let Some(s) = &self.stream {
            s.cancel.cancel();
        }
    }

    fn clear(&mut self) {
        self.stop();
        self.stream = None;
        self.talk.clear();
        self.prepared = None;
        self.last = None;
    }

    pub fn toggle(&mut self) {
        self.open = !self.open;
        self.focus_input = self.open;
    }

    /// Open the panel to fix this failed statement. Nothing is sent yet.
    pub fn fix_error(&mut self, statement: String, error: String) {
        self.fix = Some((statement, error));
        self.action = Action::Fix;
        self.open = true;
        self.focus_input = true;
    }

    /// Open the panel to explain a table or collection. Nothing is sent yet.
    pub fn explain_table(&mut self, table: &str) {
        self.table = table.to_string();
        self.action = Action::Table;
        self.open = true;
        self.focus_input = true;
    }

    /// Move what has arrived into the conversation.
    fn poll(&mut self) {
        if let Some(s) = &mut self.stream {
            let done = s.task.take();
            if let Some(said) = self.talk.last_mut() {
                said.turn.answer = s.text.lock().unwrap().clone();
                if let Some(result) = &done {
                    // The question is not lost with a failed request.
                    if let (Err(e), Some(sent)) = (result, &self.last) {
                        if *e != AssistError::Cancelled && self.input.is_empty() {
                            self.input.clone_from(&sent.typed);
                        }
                    }
                    said.note = match result {
                        Ok(Finish::Complete) if said.turn.answer.trim().is_empty() => Some((tr("The answer was empty.").into(), true)),
                        Ok(Finish::Complete) => None,
                        Ok(Finish::Truncated) => Some((tr("The answer reached the length limit and is cut off.").into(), true)),
                        Ok(Finish::Refused) => Some((tr("The model declined to answer. Do not rely on a partial answer.").into(), true)),
                        Err(AssistError::Cancelled) => Some((tr("Stopped.").into(), false)),
                        Err(e) => Some((e.to_string(), true)),
                    };
                    // A declined answer is not sent back with the next request.
                    if matches!(result, Ok(Finish::Refused)) {
                        said.turn.sent.clear();
                    }
                    let notice = s.notice.lock().unwrap().clone();
                    if !notice.is_empty() {
                        let note = said.note.take().map_or(notice.clone(), |(n, _)| format!("{n} {notice}"));
                        said.note = Some((note, true));
                    }
                }
            }
            if done.is_some() {
                self.stream = None;
            }
        }
        if let Some(found) = self.server_task.take() {
            self.server = Some(found);
            self.prepared = None;
        }
        if let Some((db, r)) = self.schema_task.take() {
            self.samples.clear();
            self.schema = Some((db, r));
            self.prepared = None;
        }
        if let Some((db, rows)) = self.samples_task.take() {
            // Rows of a database that is no longer the current one are dropped.
            if self.schema.as_ref().is_some_and(|s| s.0 == db) {
                self.samples.extend(rows);
            }
            self.prepared = None;
        }
        if let Some((db, found)) = self.indexes_task.take() {
            if let Some((of, Ok(schema))) = &mut self.schema {
                if *of == db {
                    let tables = &mut Arc::make_mut(schema).tables;
                    for (name, indexes) in found {
                        if let Some(t) = tables.iter_mut().find(|t| t.name == name) {
                            t.indexes = Some(indexes);
                        }
                    }
                }
            }
            self.prepared = None;
        }
        if let Some(p) = self.plan_task.take() {
            self.plan = Some(p);
            self.prepared = None;
        }
    }
}

/// Whether the server is asked about itself before anything is sent.
fn asks_first(config: &AssistConfig) -> bool {
    config.provider == ProviderKind::OpenAiCompatible && config.is_local()
}

/// What a probe's answer belongs to.
fn server_key(config: &AssistConfig) -> String {
    let endpoint = config.endpoint();
    format!("{}\n{}", endpoint.url, endpoint.model)
}

/// A part of an answer.
#[derive(Debug, PartialEq)]
enum Piece {
    Text(String),
    /// Language, code, and whether its closing fence has arrived.
    Code(String, String, bool),
}

fn pieces(answer: &str) -> Vec<Piece> {
    let mut out = Vec::new();
    let mut buf: Vec<&str> = Vec::new();
    let mut lang: Option<String> = None;
    for line in answer.lines() {
        match (line.trim_start().strip_prefix("```"), &lang) {
            (Some(l), None) => {
                let text = buf.join("\n").trim().to_string();
                if !text.is_empty() {
                    out.push(Piece::Text(text));
                }
                buf.clear();
                lang = Some(l.trim().to_ascii_lowercase());
            }
            (Some(rest), Some(_)) if rest.trim().is_empty() => {
                out.push(Piece::Code(lang.take().unwrap_or_default(), buf.join("\n"), true));
                buf.clear();
            }
            _ => buf.push(line),
        }
    }
    match lang {
        Some(l) => out.push(Piece::Code(l, buf.join("\n"), false)),
        None => {
            let text = buf.join("\n").trim().to_string();
            if !text.is_empty() {
                out.push(Piece::Text(text));
            }
        }
    }
    out
}

/// Whether a block of an answer is code for the editor.
fn is_code(language: Language, lang: &str) -> bool {
    match language {
        Language::Sql => {
            matches!(lang, "" | "sql" | "mysql" | "mariadb" | "postgres" | "postgresql" | "tsql" | "mssql" | "sqlite" | "plsql")
        }
        Language::Mongo => matches!(lang, "" | "js" | "javascript" | "mongo" | "mongodb" | "mongosh"),
        Language::Redis => matches!(lang, "" | "redis" | "redis-cli" | "sh" | "shell" | "bash" | "text" | "plaintext"),
    }
}

/// What a button under a code block asks for.
enum Use {
    Insert(String),
    Replace(String),
}

fn answer_ui(ui: &mut egui::Ui, answer: &str, language: Language, selection: Option<bool>) -> Option<Use> {
    let mut out = None;
    for piece in pieces(answer) {
        match piece {
            Piece::Text(t) => {
                ui.add(egui::Label::new(t).wrap().selectable(true));
            }
            Piece::Code(lang, code, closed) => {
                egui::Frame::new()
                    .fill(ui.visuals().extreme_bg_color)
                    .stroke(ui.visuals().widgets.noninteractive.bg_stroke)
                    .inner_margin(6.0)
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.add(egui::Label::new(RichText::new(&code).monospace()).wrap().selectable(true));
                        let ours = is_code(language, &lang);
                        if let (true, true, Err(why)) = (ours, closed, assist::runnable(language, &code)) {
                            let text = tr!("SQLvanta cannot run this as written. {why}", why = why);
                            ui.add(egui::Label::new(RichText::new(text).small().color(theme::warning())).wrap());
                        }
                        ui.horizontal(|ui| {
                            if ours {
                                let tip = tr("Puts it in the editor at the cursor. It is not run.");
                                if ui.add_enabled(closed, egui::Button::new(tr("Insert")).small()).on_hover_text(tip).clicked() {
                                    out = Some(Use::Insert(assist::tidy(language, &code)));
                                }
                                if let Some(selected) = selection {
                                    let tip = tr("Replaces the text selected in the editor. It is not run.");
                                    let b = egui::Button::new(tr("Replace selection")).small();
                                    if ui.add_enabled(closed && selected, b).on_hover_text(tip).clicked() {
                                        out = Some(Use::Replace(assist::tidy(language, &code)));
                                    }
                                }
                            }
                            if ui.add(egui::Button::new(tr("Copy")).small()).clicked() {
                                ui.ctx().copy_text(code.clone());
                            }
                        });
                    });
            }
        }
        ui.add_space(4.0);
    }
    out
}

impl Panel {
    /// Draw the panel at the right of `full` and return what is left of it.
    pub fn split(&mut self, host: &mut dyn Host, ui: &mut egui::Ui, full: egui::Rect, ctx: &mut AppCtx) -> egui::Rect {
        self.poll();
        if !self.open {
            return full;
        }
        let most = (full.width() - 260.0).max(240.0);
        if self.width <= 0.0 {
            self.width = (full.width() * 0.34).clamp(300.0, 460.0);
        }
        let width = self.width.clamp(240.0, most);
        let rect = full.with_min_x(full.right() - width);
        let bar = egui::Rect::from_min_max(egui::pos2(rect.left() - 5.0, full.top()), egui::pos2(rect.left(), full.bottom()));
        let drag = ui.interact(bar, host.id().with("assist-split"), egui::Sense::drag());
        if drag.dragged() {
            self.width = (width - drag.drag_delta().x).clamp(240.0, most);
        }
        if drag.hovered() || drag.dragged() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
        }
        ui.painter().vline(bar.center().x, bar.y_range(), ui.visuals().widgets.noninteractive.bg_stroke);
        let mut side = ui.new_child(egui::UiBuilder::new().max_rect(rect));
        side.set_clip_rect(rect.intersect(ui.clip_rect()));
        side.painter().rect_filled(rect, 0.0, ui.visuals().panel_fill);
        side.spacing_mut().item_spacing.y = 4.0;
        egui::Frame::new().inner_margin(egui::Margin::symmetric(6, 4)).show(&mut side, |ui| self.ui(host, ui, ctx));
        full.with_max_x(bar.left())
    }

    fn ui(&mut self, host: &mut dyn Host, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        let config = ctx.settings.assistant.clone();
        ui.horizontal(|ui| {
            crate::icons::show(ui, Icon::Message, 16.0);
            ui.strong(tr("Assistant"));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("✖").on_hover_text(crate::icons::keys(tr("Close (Ctrl+Shift+A)"))).clicked() {
                    self.open = false;
                }
                let tip = tr("Forget this tab's conversation, here and in the saved session");
                if ui.add_enabled(!self.talk.is_empty(), egui::Button::new(tr("New chat")).small()).on_hover_text(tip).clicked() {
                    self.clear();
                }
                if config.enabled {
                    let model = config.endpoint().model;
                    ui.add(egui::Label::new(RichText::new(model).small().color(theme::muted(ui))).truncate());
                }
            });
        });
        ui.separator();
        if !config.enabled {
            self.stop();
            ui.label(tr(
                "The assistant is off. It works with your own API key, your ChatGPT plan or a model server of your own, and sends nothing until you ask.",
            ));
            if ui.button(tr("Set up the assistant…")).clicked() {
                ctx.push(tabs::Action::AssistantSettings);
            }
            return;
        }
        self.load(host, ui.ctx(), &config);
        self.probe(ui.ctx(), ctx, &config);
        let id = host.id().with("assist-compose");
        egui::Panel::bottom(id).frame(egui::Frame::new()).resizable(false).show(ui, |ui| self.compose_ui(host, ui, ctx, &config));
        self.talk_ui(host, ui, ctx);
    }

    fn talk_ui(&mut self, host: &mut dyn Host, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        let language = language_of(host);
        let selection = host.selection();
        let streaming = self.stream.is_some();
        let config = ctx.settings.assistant.clone();
        // Not offered once less may be shared than the request holds.
        let shared = (config.share_schema, config.share_samples);
        let can_again = !streaming && self.last.as_ref().is_some_and(|s| s.shared == shared);
        let mut again = false;
        let mut used = None;
        egui::ScrollArea::vertical().id_salt("assist-talk").auto_shrink([false, false]).stick_to_bottom(true).show(ui, |ui| {
            if self.talk.is_empty() {
                let text = tr!(
                    "Pick what you want done, read under “Context” what would be sent, then press Send. {copied}",
                    copied = words(language).copied
                );
                ui.label(RichText::new(text).color(theme::muted(ui)));
            }
            let last = self.talk.len().saturating_sub(1);
            for (n, said) in self.talk.iter().enumerate() {
                ui.push_id(n, |ui| {
                    ui.add_space(4.0);
                    egui::Frame::new().fill(theme::tree_bg(ctx.dark)).inner_margin(6.0).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.add(egui::Label::new(RichText::new(&said.asked).strong()).wrap().selectable(true));
                    });
                    used = answer_ui(ui, &said.turn.answer, language, selection).or(used.take());
                    if streaming && n == last {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            let what = if said.turn.answer.is_empty() { tr("Waiting for the answer…") } else { tr("Answering…") };
                            ui.label(RichText::new(what).color(theme::muted(ui)));
                        });
                    }
                    if let Some((note, error)) = &said.note {
                        let color = if *error { theme::danger() } else { theme::muted(ui) };
                        ui.add(egui::Label::new(RichText::new(note).color(color)).wrap().selectable(true));
                    }
                    if can_again && n == last {
                        let failed = said.note.as_ref().is_some_and(|n| n.1);
                        let tip = tr("Sends the same request once more and replaces this answer.");
                        again = ui.small_button(if failed { tr("Retry") } else { tr("Regenerate") }).on_hover_text(tip).clicked();
                    }
                });
            }
        });
        match used {
            Some(Use::Insert(code)) => host.insert(&code),
            Some(Use::Replace(code)) => host.replace(&code),
            None => {}
        }
        if again {
            self.again(ui.ctx(), ctx, &config);
        }
    }

    fn again(&mut self, egui: &egui::Context, ctx: &mut AppCtx, config: &AssistConfig) {
        let Some(sent) = self.last.as_ref() else { return };
        let (prepared, typed) = (sent.prepared.clone(), sent.typed.clone());
        let Some(said) = self.talk.pop() else { return };
        // What the failure put back is being sent.
        if self.input == typed {
            self.input.clear();
        }
        self.request(egui, ctx, config, said.asked, typed, prepared);
    }

    /// Read what a request may need from the database. Nothing is sent.
    fn load(&mut self, host: &dyn Host, egui: &egui::Context, config: &AssistConfig) {
        let session = host.session();
        let Some(db) = host.database() else { return };
        let stale = self.schema.as_ref().is_none_or(|s| s.0 != db);
        if config.share_schema && stale && !self.schema_task.is_running() {
            self.schema = None;
            self.prepared = None;
            self.schema_task = runtime::spawn(egui, async move {
                let r = read_outline(session, db.clone()).await;
                (db, r)
            });
        }
    }

    /// Ask a compatible server on this computer what it is and how much its
    /// model reads; nothing about the database is sent. A remote one is asked
    /// only as part of sending.
    fn probe(&mut self, egui: &egui::Context, ctx: &mut AppCtx, config: &AssistConfig) {
        let wanted = server_key(config);
        let known = self.server.as_ref().is_some_and(|s| s.0 == wanted);
        if !asks_first(config) || known || self.server_task.is_running() {
            return;
        }
        let key = ctx.vault.and_then(|v| v.get(&config.vault_entry()).ok().flatten());
        let endpoint = config.endpoint();
        self.server_task = runtime::spawn(egui, async move {
            let info = assist::probe(&endpoint, key.as_ref().map(|k| k.as_str())).await;
            (wanted, info)
        });
    }

    /// The server's answer to the probe, when it is for the present settings.
    fn server_info(&self, config: &AssistConfig) -> Option<&ServerInfo> {
        let wanted = server_key(config);
        self.server.as_ref().filter(|s| s.0 == wanted).map(|s| &s.1)
    }

    /// The plan of `statement` for "Optimise": asks the server once the
    /// statement has stopped changing.
    fn ask_plan(&mut self, host: &dyn Host, egui: &egui::Context, key: String, statement: &str) {
        if self.plan.as_ref().is_some_and(|p| p.0 == key) || self.plan_task.is_running() || host.busy() {
            return;
        }
        match &self.plan_wanted {
            Some((wanted, since)) if wanted == statement && since.elapsed() >= SETTLE => {}
            Some((wanted, since)) if wanted == statement => {
                egui.request_repaint_after(SETTLE.saturating_sub(since.elapsed()));
                return;
            }
            _ => {
                self.plan_wanted = Some((statement.to_string(), Instant::now()));
                egui.request_repaint_after(SETTLE);
                return;
            }
        }
        let plan = host.plan(statement.to_string());
        self.plan_task = runtime::spawn(egui, async move { (key, plan.await) });
    }

    /// The request the Send button would make now, or why there is none yet.
    fn prepare(&mut self, host: &dyn Host, egui: &egui::Context, config: &AssistConfig) -> Result<Prepared, String> {
        let action = self.action;
        let language = language_of(host);
        let database = host.database();
        let wait = |what: &str| Err(what.to_string());
        if config.share_schema && database.is_some() && self.schema.is_none() {
            return wait(words(language).reading);
        }
        let loaded = self.schema.as_ref().filter(|_| config.share_schema);
        let schema = loaded.and_then(|s| s.1.as_ref().ok()).cloned().unwrap_or_default();
        let (mut sql, mut error, mut plan) = (String::new(), String::new(), String::new());
        match action {
            Action::Chat | Action::Write if self.without_sql => {}
            Action::Table => {}
            Action::Fix => (sql, error) = self.fix.clone().unwrap_or_else(|| host.last_error()),
            _ => sql = host.statement().trim().to_string(),
        }
        if action == Action::Optimise && language != Language::Redis {
            let Some(one) = host.explainable(&sql) else {
                return wait(match language {
                    Language::Mongo => tr("Put the cursor in a single find, aggregate, count or distinct statement."),
                    _ => tr("Put the cursor in a single SELECT, INSERT, UPDATE or DELETE statement."),
                });
            };
            let wanted = format!("{}\n{one}", database.as_deref().unwrap_or_default());
            self.ask_plan(host, egui, wanted.clone(), &one);
            match &self.plan {
                Some((s, Ok(p))) if *s == wanted => plan = p.clone(),
                Some((s, Err(e))) if *s == wanted => return Err(tr!("The server could not explain the statement: {e}", e = e)),
                _ => return wait(tr("Asking the server for the execution plan…")),
            }
            sql = one;
        }
        let table = if action == Action::Table { self.table.clone() } else { String::new() };
        if asks_first(config) && self.server_info(config).is_none() {
            return wait(tr("Asking the server about the model…"));
        }
        let window = self.server_info(config).and_then(|i| i.context);

        let key = {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            (action, &self.input, &sql, &error, &plan, &table, &database).hash(&mut h);
            (config.share_schema, config.share_samples, self.samples.len(), self.talk.len()).hash(&mut h);
            (schema.tables.len(), self.stream.is_some(), window).hash(&mut h);
            (&self.picked, config.schema_chars).hash(&mut h);
            h.finish()
        };
        if self.prepared.as_ref().is_none_or(|p| p.0 != key) {
            let session = host.session();
            let history: Vec<Turn> = self.talk.iter().filter(|s| !s.turn.sent.is_empty()).map(|s| s.turn.clone()).collect();
            let made = compose(
                config,
                &Materials {
                    dialect: session.kind().label(),
                    server_version: &session.info().version,
                    schema: Some(&schema),
                    samples: &self.samples,
                    redactor: &Redactor::for_profile(session.profile()),
                    history: &history,
                    fit: Fit { window },
                    picked: &self.picked,
                    action,
                    inputs: Inputs { prompt: &self.input, sql: &sql, error: &error, plan: &plan, table: &table, language },
                },
            );
            self.prepared = Some((key, made.map_err(str::to_string)));
        }
        let made = self.prepared.as_ref().map(|p| p.1.clone()).unwrap_or_else(|| wait(""))?;
        if !made.missing_samples.is_empty() {
            if let (Some(db), false) = (database.clone(), self.samples_task.is_running()) {
                let session = host.session();
                let tables = made.missing_samples.clone();
                let outline = schema.clone();
                self.samples_task = runtime::spawn(egui, async move {
                    let rows = read_rows(session, db.clone(), outline, tables).await;
                    (db, rows)
                });
            }
            return wait(tr("Reading sample rows…"));
        }
        if !made.missing_indexes.is_empty() {
            if let (Some(db), false) = (database.clone(), self.indexes_task.is_running()) {
                let session = host.session();
                let tables = made.missing_indexes.clone();
                self.indexes_task = runtime::spawn(egui, async move {
                    let found = read_indexes(session, db.clone(), tables).await;
                    (db, found)
                });
            }
            return wait(tr("Reading indexes…"));
        }
        Ok(made)
    }

    /// Choose tables to be described whether or not the request names them.
    fn pick_tables_ui(&mut self, host: &dyn Host, ui: &mut egui::Ui) {
        let entries = words(language_of(host)).entries;
        let Some(Ok(schema)) = self.schema.as_ref().map(|s| s.1.clone()) else { return };
        self.picked.retain(|p| schema.tables.iter().any(|t| t.name == *p));
        let title = match self.picked.len() {
            0 => tr!("{entries}: chosen by what you ask", entries = entries),
            n => tr!("{entries}: {n} picked, then what you ask", entries = entries, n = n),
        };
        egui::CollapsingHeader::new(title).id_salt(host.id().with("assist-tables")).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.add(egui::TextEdit::singleline(&mut self.filter).hint_text(tr("Filter")).desired_width(160.0));
                if ui.add_enabled(!self.picked.is_empty(), egui::Button::new(tr("None")).small()).clicked() {
                    self.picked.clear();
                }
            });
            let filter = self.filter.to_lowercase();
            let shown: Vec<&str> = schema.tables.iter().map(|t| t.name.as_str()).filter(|n| n.to_lowercase().contains(&filter)).collect();
            let height = ui.spacing().interact_size.y;
            egui::ScrollArea::vertical().id_salt("assist-table-list").max_height(140.0).show_rows(ui, height, shown.len(), |ui, rows| {
                for name in &shown[rows] {
                    let mut on = self.picked.iter().any(|p| p == name);
                    if ui.checkbox(&mut on, *name).changed() {
                        match on {
                            true => self.picked.push(name.to_string()),
                            false => self.picked.retain(|p| p != name),
                        }
                    }
                }
            });
        });
    }

    fn compose_ui(&mut self, host: &mut dyn Host, ui: &mut egui::Ui, ctx: &mut AppCtx, config: &AssistConfig) {
        let egui = ui.ctx().clone();
        let language = language_of(host);
        let said = words(language);
        ui.separator();
        ui.horizontal_wrapped(|ui| {
            for a in Action::ALL {
                let on = a != Action::Table || config.share_schema;
                let r = ui.add_enabled(on, egui::Button::selectable(self.action == a, crate::i18n::tr_or(a.label_for(language))));
                let r = r.on_disabled_hover_text(tr("Needs names to be shared (Preferences, Assistant)."));
                if r.clicked() {
                    self.action = a;
                    self.focus_input = true;
                    self.fix = None;
                    // "Optimise" again asks for a fresh plan.
                    self.plan = None;
                }
            }
        });
        let action = self.action;
        let hint = |ui: &mut egui::Ui, t: &str| {
            ui.add(egui::Label::new(RichText::new(t).small().color(theme::muted(ui))).wrap());
        };
        match action {
            Action::Chat | Action::Write => {
                let mut with = !self.without_sql;
                if ui.checkbox(&mut with, said.include).changed() {
                    self.without_sql = !with;
                }
            }
            Action::Explain => hint(ui, said.target),
            Action::Fix => hint(ui, said.failed),
            Action::Optimise => hint(ui, said.plan),
            Action::Table => {
                if let Some(Ok(schema)) = self.schema.as_ref().map(|s| &s.1) {
                    let known = |n: &str| schema.tables.iter().any(|t| t.name == n);
                    if !known(&self.table) {
                        let selected = ctx.selection.table.as_ref().map(|t| t.0.clone()).filter(|t| known(t));
                        self.table = selected.unwrap_or_default();
                    }
                    let empty = match language {
                        Language::Sql => tr("Choose a table"),
                        Language::Mongo => tr("Choose a collection"),
                        Language::Redis => tr("Choose a key pattern"),
                    };
                    let shown = if self.table.is_empty() { empty } else { &self.table };
                    egui::ComboBox::from_id_salt(host.id().with("assist-table")).selected_text(shown).width(220.0).height(300.0).show_ui(
                        ui,
                        |ui| {
                            for t in &schema.tables {
                                if ui.selectable_label(t.name == self.table, &t.name).clicked() {
                                    self.table = t.name.clone();
                                }
                            }
                        },
                    );
                }
            }
        }
        if config.share_schema {
            self.pick_tables_ui(host, ui);
            if language == Language::Redis {
                hint(ui, tr("Key names are sent as patterns: common words and shared first parts stay, other parts become *."));
            }
        }
        let input_id = host.id().with("assist-input");
        let example = match action {
            Action::Chat => said.ask,
            Action::Write => said.write,
            _ => tr("Anything to add (optional)"),
        };
        let entered = ui.memory(|m| m.has_focus(input_id)) && ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter));
        let r = ui.add(
            egui::TextEdit::multiline(&mut self.input)
                .id(input_id)
                .hint_text(example)
                .desired_rows(3)
                .desired_width(f32::INFINITY)
                .return_key(KeyboardShortcut::new(Modifiers::SHIFT, Key::Enter)),
        );
        if std::mem::take(&mut self.focus_input) {
            r.request_focus();
        }

        let prepared = self.prepare(host, &egui, config);
        if config.share_schema {
            match (host.database(), &self.schema) {
                (None, _) => hint(ui, tr("No database is selected, so no table names are sent.")),
                (_, Some((_, Err(e)))) => {
                    ui.add(
                        egui::Label::new(
                            RichText::new(tr!("{names} could not be read: {e}", names = said.names, e = e)).color(theme::warning()),
                        )
                        .wrap(),
                    );
                }
                _ => {}
            }
        }
        if config.share_samples {
            ui.add(egui::Label::new(RichText::new(said.sampled).small().color(theme::warning())).wrap());
        }
        if let Ok(p) = &prepared {
            for note in &p.notes {
                ui.add(egui::Label::new(RichText::new(note).small().color(theme::warning())).wrap());
            }
        }
        egui::CollapsingHeader::new(tr("Context: what will be sent")).id_salt(host.id().with("assist-context")).show(ui, |ui| {
            match &prepared {
                Ok(p) => {
                    let to = config.host().unwrap_or_default();
                    let what = match language {
                        Language::Sql => tr("tables and views"),
                        Language::Mongo => tr("collections and views"),
                        Language::Redis => tr("key patterns"),
                    };
                    let tables = tr!("{done} of {total} {what} described", done = p.tables.0, total = p.tables.1, what = what);
                    hint(ui, &tr!("To {to}, model {model}. {tables}.", to = to, model = config.endpoint().model, tables = tables));
                    let text = p.chat.preview();
                    egui::Frame::new().fill(ui.visuals().extreme_bg_color).inner_margin(4.0).show(ui, |ui| {
                        egui::ScrollArea::vertical().id_salt("assist-preview").max_height(220.0).show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.add(egui::Label::new(RichText::new(text).small().monospace()).wrap().selectable(true));
                        });
                    });
                }
                Err(_) => hint(ui, tr("Nothing to send yet.")),
            }
        });
        let streaming = self.stream.is_some();
        let mut send = false;
        ui.horizontal(|ui| {
            if streaming {
                if ui.button(tr("Stop")).clicked() {
                    self.stop();
                }
            } else {
                let b = ui.add_enabled(prepared.is_ok(), egui::Button::new(tr("Send")));
                send = b.on_hover_text(tr("Enter. Shift+Enter starts a new line.")).clicked() || (entered && prepared.is_ok());
                if let Err(why) = &prepared {
                    ui.add(egui::Label::new(RichText::new(crate::i18n::tr_or(why)).small().color(theme::muted(ui))).wrap());
                }
            }
        });
        if config.provider == assist::ProviderKind::ChatGpt {
            ui.horizontal(|ui| {
                hint(ui, tr("Using ChatGPT plan"));
                let link = RichText::new(tr("Manage usage")).small();
                if ui.link(link).on_hover_text(assist::chatgpt::USAGE_URL).clicked() {
                    ui.ctx().open_url(egui::OpenUrl::new_tab(assist::chatgpt::USAGE_URL));
                }
            });
        }
        ui.add_space(2.0);
        if let (true, Ok(p)) = (send, prepared) {
            self.send(language, &egui, ctx, config, p);
        }
    }

    fn send(&mut self, language: Language, egui: &egui::Context, ctx: &mut AppCtx, config: &AssistConfig, prepared: Prepared) {
        let typed = self.input.trim().to_string();
        let asked = match self.action {
            Action::Chat => typed.clone(),
            a => {
                let about = if a == Action::Table { format!(" {}", self.table) } else { String::new() };
                let extra = if typed.is_empty() { String::new() } else { format!(": {typed}") };
                format!("{}{about}{extra}", crate::i18n::tr_or(a.label_for(language)))
            }
        };
        if self.request(egui, ctx, config, asked, typed, prepared) {
            self.input.clear();
        }
    }

    /// Start the request; false when the key cannot be read.
    fn request(
        &mut self,
        egui: &egui::Context,
        ctx: &mut AppCtx,
        config: &AssistConfig,
        asked: String,
        typed: String,
        prepared: Prepared,
    ) -> bool {
        let key = match ctx.vault.map(|v| crate::chatgpt::saved_key(v, config)) {
            Some(Err(e)) => {
                ctx.toasts.error(tr!("The key cannot be read: {e}", e = e));
                return false;
            }
            Some(Ok(k)) => k,
            None => None,
        };
        let shared = (config.share_schema, config.share_samples);
        self.last = Some(Sent { prepared: prepared.clone(), typed, shared });
        let mut endpoint = config.endpoint();
        // "Not Ollama" is asked again: the server may not have been up yet.
        endpoint.server = self.server_info(config).filter(|i| i.ollama).cloned();
        let notice = Arc::new(std::sync::Mutex::new(String::new()));
        let said = notice.clone();
        let text = Arc::new(std::sync::Mutex::new(String::new()));
        let cancel = assist::CancellationToken::new();
        let (sink, stop, repaint, chat) = (text.clone(), cancel.clone(), egui.clone(), prepared.chat);
        let task = runtime::spawn(egui, async move {
            let key = tokio::select! {
                _ = stop.cancelled() => return Err(AssistError::Cancelled),
                key = crate::chatgpt::key(endpoint.kind, key) => key?,
            };
            let key = key.as_ref().map(|k| k.as_str());
            let piece = |piece: &str| {
                sink.lock().unwrap().push_str(piece);
                repaint.request_repaint();
            };
            assist::stream_noted(&endpoint, key, &chat, &stop, piece, |note| *said.lock().unwrap() = note).await
        });
        self.talk.push(Said { asked, turn: Turn { sent: prepared.message, answer: String::new() }, note: None });
        self.stream = Some(Streaming { text, task, cancel, notice });
        self.prepared = None;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A panel whose request has just ended with `result`.
    fn ended(result: Result<Finish, AssistError>) -> Panel {
        let egui = egui::Context::default();
        let task = runtime::spawn(&egui, async move { result });
        let mut panel = Panel::default();
        panel.talk.push(Said { asked: "why?".into(), turn: Turn::default(), note: None });
        panel.stream = Some(Streaming { text: Default::default(), task, cancel: CancellationToken::new(), notice: Default::default() });
        panel.last = Some(Sent { prepared: Prepared::default(), typed: "why?".into(), shared: (true, false) });
        for _ in 0..500 {
            panel.poll();
            if panel.stream.is_none() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(panel.stream.is_none());
        panel
    }

    #[test]
    fn the_question_stays_until_the_request_succeeds() {
        assert_eq!(ended(Err(AssistError::Cut)).input, "why?");
        assert_eq!(ended(Ok(Finish::Complete)).input, "");
        assert_eq!(ended(Err(AssistError::Cancelled)).input, "");
    }

    #[test]
    fn the_conversation_is_kept_with_the_tab_within_bounds() {
        let said = |n: usize| Said { asked: format!("q{n}"), turn: Turn { sent: "s".into(), answer: "a".repeat(30_000) }, note: None };
        let mut panel = Panel::default();
        panel.talk = (0..30).map(said).collect();
        panel.talk[29].note = Some(("Stopped.".into(), false));
        let saved = panel.saved();
        assert_eq!(saved.len(), 6);
        assert_eq!((saved[5].asked.as_str(), saved[5].note.as_str()), ("q29", "Stopped."));
        let mut back = Panel::default();
        back.restore(saved.clone());
        assert_eq!(back.saved(), saved);
        back.clear();
        assert!(back.saved().is_empty());
    }

    #[test]
    fn a_remote_server_is_not_asked_before_sending() {
        let mut config = AssistConfig { provider: ProviderKind::OpenAiCompatible, ..Default::default() };
        assert!(asks_first(&config));
        config.openai_url = "https://models.example.com/v1".into();
        assert!(!asks_first(&config));
    }

    #[test]
    fn answers_split_into_text_and_code() {
        let got = pieces("Here:\n\n```SQL\nSELECT 1;\n```\nand\n```\nplan\n```");
        assert_eq!(
            got,
            [
                Piece::Text("Here:".into()),
                Piece::Code("sql".into(), "SELECT 1;".into(), true),
                Piece::Text("and".into()),
                Piece::Code("".into(), "plan".into(), true),
            ]
        );
        // Still arriving.
        assert_eq!(pieces("```sql\nSELECT"), [Piece::Code("sql".into(), "SELECT".into(), false)]);
        assert!(is_code(Language::Sql, "tsql") && !is_code(Language::Sql, "python"));
        assert!(is_code(Language::Mongo, "js") && !is_code(Language::Mongo, "sql"));
        assert!(is_code(Language::Redis, "redis") && !is_code(Language::Redis, "json"));
    }
}
