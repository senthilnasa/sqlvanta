//! The Redis console: one command per line, replies shown as `redis-cli`
//! does, history and completion of command names.

use crate::i18n::tr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use egui::{Key, Modifiers, RichText};
use sqlvanta_core::engine::Session;
use sqlvanta_core::kv::commands::{self, Outcome};
use sqlvanta_core::store::SavedTab;

use super::{confirm, redis_task, Ask};
use crate::icons::Icon;
use crate::runtime::{self, Task};
use crate::tabs::assist::{Host, Panel};
use crate::tabs::{self, AppCtx, Cmd, ServerHandle, TabStatus, TabView};
use crate::theme;

/// Lines of output kept.
const KEPT: usize = 2000;

struct Line {
    text: String,
    kind: LineKind,
}

#[derive(Clone, Copy, PartialEq)]
enum LineKind {
    Command,
    Reply,
    Error,
}

struct Done {
    lines: Vec<(LineKind, String)>,
    db: u32,
    took: Duration,
    /// The line that failed, and why.
    failed: Option<(String, String)>,
    /// A command that changes something was run.
    wrote: bool,
}

pub struct ConsoleTab {
    server: ServerHandle,
    title: String,
    db: u32,
    input: String,
    output: Vec<Line>,
    names: Option<Vec<String>>,
    names_task: Task<Result<Vec<String>, String>>,
    run: Task<Done>,
    started: Option<Instant>,
    took: Option<Duration>,
    /// Position while walking the history with the arrow keys.
    back: usize,
    focus: bool,
    ask: Option<Ask<Vec<String>>>,
    assist: Panel,
    /// The commands of the last run.
    last: String,
    failed: Option<(String, String)>,
}

impl ConsoleTab {
    pub fn new(server: ServerHandle, database: Option<String>, text: String, number: usize) -> Self {
        Self {
            server,
            title: tr!("Console {number}", number = number),
            db: database.and_then(|d| d.parse().ok()).unwrap_or(0),
            input: text,
            output: Vec::new(),
            names: None,
            names_task: Task::idle(),
            run: Task::idle(),
            started: None,
            took: None,
            back: 0,
            focus: true,
            ask: None,
            assist: Panel::default(),
            last: String::new(),
            failed: None,
        }
    }

    pub fn restore(server: ServerHandle, saved: SavedTab, number: usize) -> Self {
        let mut tab = Self::new(server, saved.database, saved.sql, number);
        tab.title = saved.title;
        tab.assist.restore(saved.talk);
        tab
    }

    fn say(&mut self, kind: LineKind, text: String) {
        self.output.push(Line { text, kind });
        let extra = self.output.len().saturating_sub(KEPT);
        self.output.drain(..extra);
    }

    /// Run the typed lines, asking first about dangerous commands.
    fn submit(&mut self, egui: &egui::Context) {
        if self.run.is_running() {
            return;
        }
        let lines: Vec<String> = self.input.lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_string).collect();
        if lines.is_empty() {
            return;
        }
        let dangers: Vec<String> = lines.iter().filter_map(|l| commands::danger(&commands::split(l).ok()?)).collect();
        if dangers.is_empty() || self.server.session.profile().read_only {
            self.start(egui, lines);
        } else {
            self.ask = Some(Ask::new(tr("Dangerous command"), dangers.join("\n"), tr("Run anyway"), lines));
        }
    }

    fn start(&mut self, egui: &egui::Context, lines: Vec<String>) {
        self.input.clear();
        self.back = 0;
        self.assist.fix = None;
        self.last = lines.join("\n");
        self.started = Some(Instant::now());
        for l in &lines {
            self.say(LineKind::Command, format!("db{}> {l}", self.db));
        }
        let (session, db, name) = (self.server.session.clone(), self.db, self.server.name.clone());
        self.run = runtime::spawn(egui, execute(session, db, name, lines));
    }

    fn poll(&mut self, egui: &egui::Context) {
        if let Some(d) = self.run.take() {
            self.started = None;
            self.took = Some(d.took);
            self.db = d.db;
            self.failed = d.failed;
            if d.wrote {
                self.assist.forget_schema();
            }
            for (kind, text) in d.lines {
                self.say(kind, text);
            }
        }
        if self.names.is_none() && !self.names_task.is_running() {
            self.names_task = redis_task!(egui, self.server.session, |r| async { Ok::<_, sqlvanta_core::Error>(r.command_names().await) });
        }
        if let Some(r) = self.names_task.take() {
            self.names = Some(r.unwrap_or_default());
        }
    }

    /// Command names that start with what is typed.
    fn suggestions(&self) -> Vec<String> {
        let typed = self.input.to_ascii_lowercase();
        if typed.is_empty() || typed.contains('\n') {
            return Vec::new();
        }
        let names = self.names.iter().flatten();
        names.filter(|n| n.starts_with(&typed) && **n != typed).take(8).cloned().collect()
    }

    fn input_ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        let egui = ui.ctx().clone();
        let id = egui::Id::unique(("console-input", self.server.id, &self.title));
        let suggestions = self.suggestions();
        let focused = ui.memory(|m| m.has_focus(id));
        let mut moved = false;
        if focused {
            // Taken before the text box sees them.
            let (enter, tab, up, down) = ui.input_mut(|i| {
                (
                    i.consume_key(Modifiers::NONE, Key::Enter),
                    i.consume_key(Modifiers::NONE, Key::Tab),
                    !self.input.contains('\n') && i.consume_key(Modifiers::NONE, Key::ArrowUp),
                    !self.input.contains('\n') && i.consume_key(Modifiers::NONE, Key::ArrowDown),
                )
            });
            if enter {
                self.submit(&egui);
            }
            if let Some(s) = suggestions.first().filter(|_| tab) {
                self.input = format!("{s} ");
                moved = true;
            }
            if up || down {
                let history: Vec<&str> =
                    ctx.history.search("").filter(|e| e.connection == self.server.name).map(|e| e.sql.as_str()).collect();
                self.back = if up { (self.back + 1).min(history.len()) } else { self.back.saturating_sub(1) };
                self.input = self.back.checked_sub(1).and_then(|i| history.get(i)).map_or_else(String::new, |s| s.to_string());
                moved = true;
            }
        }
        if !suggestions.is_empty() {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Tab:").small().color(theme::muted(ui)));
                for s in &suggestions {
                    if ui.small_button(s).clicked() {
                        self.input = format!("{s} ");
                        moved = true;
                        self.focus = true;
                    }
                }
            });
        }
        ui.horizontal(|ui| {
            ui.label(RichText::new(format!("db{}>", self.db)).monospace().strong());
            let font = theme::font(theme::Area::Editor, ctx.settings.font_size);
            let edit = egui::TextEdit::multiline(&mut self.input)
                .id(id)
                .font(font)
                .desired_rows(1)
                .desired_width(f32::INFINITY)
                .hint_text(tr("A command, for example: scan 0 match user:*  (Enter runs, Up and Down walk the history)"));
            let r = ui.add(edit);
            // Also when the tab is shown again and nothing else has the keys.
            // Never from behind a dialog, where typing would end up here.
            let idle = ui.memory(|m| m.focused().is_none() && m.top_modal_layer().is_none());
            if std::mem::take(&mut self.focus) || idle {
                r.request_focus();
            }
        });
        if moved {
            if let Some(mut state) = egui::TextEdit::load_state(&egui, id) {
                let end = egui::text::CCursor::new(self.input.chars().count());
                state.cursor.set_char_range(Some(egui::text::CCursorRange::one(end)));
                state.store(&egui, id);
            }
        }
    }
}

async fn execute(session: Arc<Session>, mut db: u32, name: String, lines: Vec<String>) -> Done {
    let started = Instant::now();
    let mut out = Vec::new();
    let (mut failed, mut wrote) = (None, false);
    let Some(r) = session.as_redis() else { return Done { lines: out, db, took: started.elapsed(), failed, wrote } };
    let mut conn = None;
    for line in lines {
        let one = Instant::now();
        let result = async {
            let args = commands::split(&line)?;
            wrote |= commands::is_write(&args) && !args.is_empty();
            if conn.is_none() {
                conn = Some(r.dedicated(db).await?);
            }
            r.console(conn.as_mut().expect("opened"), &args).await
        }
        .await;
        // Passwords typed into the console are not written to the history.
        let secret = ["auth", "acl setuser", "config set requirepass", "config set masterauth", "hello", "migrate"];
        let logged = line.to_ascii_lowercase().split_whitespace().collect::<Vec<_>>().join(" ");
        if !secret.iter().any(|s| logged.starts_with(s)) {
            tabs::log_sql(&name, &format!("db{db}"), &line, result.is_ok(), one.elapsed());
        }
        match result {
            Ok(Outcome::Reply(text)) => out.push((LineKind::Reply, text)),
            Ok(Outcome::Selected(n)) => {
                db = n;
                conn = None;
                out.push((LineKind::Reply, "OK".to_string()));
            }
            Err(e) => {
                out.push((LineKind::Error, e.to_string()));
                failed = Some((line, e.to_string()));
                break;
            }
        }
    }
    Done { lines: out, db, took: started.elapsed(), failed, wrote }
}

impl Host for ConsoleTab {
    fn id(&self) -> egui::Id {
        egui::Id::unique(("console-assist", self.server.id, &self.title))
    }

    fn session(&self) -> Arc<Session> {
        self.server.session.clone()
    }

    fn database(&self) -> Option<String> {
        Some(self.db.to_string())
    }

    /// The typed commands, else the ones run last.
    fn statement(&self) -> String {
        match self.input.trim() {
            "" => self.last.clone(),
            typed => typed.to_string(),
        }
    }

    fn last_error(&self) -> (String, String) {
        self.failed.clone().unwrap_or_default()
    }

    fn selection(&self) -> Option<bool> {
        None
    }

    /// On lines of its own behind what is typed; it runs only when the user
    /// presses Enter or Run.
    fn insert(&mut self, code: &str) {
        if !self.input.is_empty() && !self.input.ends_with('\n') {
            self.input.push('\n');
        }
        self.input.push_str(code);
    }

    fn busy(&self) -> bool {
        self.run.is_running()
    }
}

impl TabView for ConsoleTab {
    fn running(&self) -> bool {
        self.started.is_some()
    }

    fn title(&self) -> String {
        self.title.clone()
    }

    fn icon(&self) -> Icon {
        Icon::NewQuery
    }

    fn server(&self) -> Option<uuid::Uuid> {
        Some(self.server.id)
    }

    fn database(&self) -> Option<String> {
        Some(self.db.to_string())
    }

    fn snapshot(&self) -> Option<SavedTab> {
        // Only the line being typed: it may be a command not run yet.
        let sql = if self.input.to_ascii_lowercase().starts_with("auth") { String::new() } else { self.input.clone() };
        let talk = self.assist.saved();
        Some(SavedTab { title: self.title.clone(), sql, file: None, database: Some(self.db.to_string()), talk })
    }

    fn busy(&mut self) -> bool {
        self.run.working()
    }

    fn status(&self) -> TabStatus {
        TabStatus {
            message: if self.started.is_some() { tr("Running…").into() } else { String::new() },
            exec: self.took,
            ..Default::default()
        }
    }

    fn command(&mut self, cmd: &Cmd, _ctx: &mut AppCtx, egui: &egui::Context) -> bool {
        match cmd {
            Cmd::RunCurrent | Cmd::RunAll => self.submit(egui),
            Cmd::Rename(t) => self.title = t.clone(),
            Cmd::SetDatabase(d) => self.db = d.parse().unwrap_or(self.db),
            Cmd::Insert(s) => self.input.push_str(s),
            Cmd::FocusEditor => self.focus = true,
            Cmd::ToggleAssistant => self.assist.toggle(),
            _ => return false,
        }
        true
    }

    fn ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        let egui = ui.ctx().clone();
        self.poll(&egui);
        let whole = ui.available_rect_before_wrap();
        let mut panel = std::mem::take(&mut self.assist);
        let left = panel.split(self, ui, whole, ctx);
        self.assist = panel;
        let mut console = ui.new_child(egui::UiBuilder::new().max_rect(left));
        console.set_clip_rect(left.intersect(ui.clip_rect()));
        let mut fix = false;
        egui::Frame::new().inner_margin(6.0).show(&mut console, |ui| {
            ui.horizontal(|ui| {
                if ui.button(tr("Clear")).clicked() {
                    self.output.clear();
                }
                if self.run.is_running() {
                    ui.spinner();
                }
                if self.failed.is_some() {
                    let tip = tr("Opens the assistant on the failed command and its error. Nothing is sent until you press Send.");
                    fix = ui.button(tr("Fix with AI")).on_hover_text(tip).clicked();
                }
            });
            let font = theme::font(theme::Area::Editor, ctx.settings.font_size);
            let height = (ui.available_height() - 70.0).max(60.0);
            egui::Frame::new().fill(ui.visuals().extreme_bg_color).inner_margin(6.0).show(ui, |ui| {
                egui::ScrollArea::both().max_height(height).auto_shrink([false, false]).stick_to_bottom(true).show(ui, |ui| {
                    for l in &self.output {
                        let color = match l.kind {
                            LineKind::Command => theme::ACCENT,
                            LineKind::Reply => ui.visuals().text_color(),
                            LineKind::Error => theme::danger(),
                        };
                        let text = RichText::new(&l.text).font(font.clone()).color(color);
                        ui.add(egui::Label::new(text).wrap_mode(egui::TextWrapMode::Extend));
                    }
                });
            });
            self.input_ui(ui, ctx);
        });
        ui.advance_cursor_after_rect(whole);
        if let (true, Some((line, error))) = (fix, self.failed.clone()) {
            self.assist.fix_error(line, error);
        }
        let id = egui::Id::unique(("console-ask", self.server.id, &self.title));
        if let Some(lines) = confirm(&egui, id, &mut self.ask) {
            self.start(&egui, lines);
        }
    }
}
