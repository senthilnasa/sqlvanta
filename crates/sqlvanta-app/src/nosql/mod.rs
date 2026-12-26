//! The tools of MongoDB and Redis / Valkey connections. They are not SQL
//! databases, so they have their own browsers, tabs and menus.

pub mod collection;
pub mod console;
pub mod key;
pub mod mongo_admin;
pub mod mongo_tree;
pub mod pane;
pub mod redis_server;
pub mod redis_tree;
pub mod shell;
pub mod view;

use crate::i18n::tr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use egui::RichText;
use sqlvanta_core::db::CancelToken;
use sqlvanta_core::profile::EngineKind;
use sqlvanta_core::store::SavedTab;

use crate::runtime::Task;
use crate::tabs::{Action, ServerHandle, TabView};
use crate::theme;
use crate::toast::Toasts;

/// Run a call on the MongoDB session of a connection in the background.
/// The result has the error as text.
macro_rules! mongo_task {
    ($ctx:expr, $session:expr, |$m:ident| $body:expr) => {{
        let session = $session.clone();
        $crate::runtime::spawn($ctx, async move {
            let out: Result<_, String> = match session.as_mongo() {
                Some($m) => $body.await.map_err(|e| e.to_string()),
                None => Err(tr("Not a MongoDB connection").to_string()),
            };
            out
        })
    }};
}

/// The same for Redis.
macro_rules! redis_task {
    ($ctx:expr, $session:expr, |$r:ident| $body:expr) => {{
        let session = $session.clone();
        $crate::runtime::spawn($ctx, async move {
            let out: Result<_, String> = match session.as_redis() {
                Some($r) => $body.await.map_err(|e| e.to_string()),
                None => Err(tr("Not a Redis connection").to_string()),
            };
            out
        })
    }};
}
pub(crate) use {mongo_task, redis_task};

/// Commands of the menus and toolbar that act on the browser or open a tool.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Menu {
    Refresh,
    CopyName,
    Open,
    NewDatabase,
    NewCollection,
    RenameCollection,
    DropCollection,
    DropDatabase,
    Indexes,
    Schema,
    Validation,
    /// Ask the assistant about a collection.
    ExplainAi,
    Import,
    Export,
    Backup,
    Restore,
    Users,
    Status,
    Operations,
    NewKey,
    RenameKey,
    ExpireKey,
    DeleteKey,
    DeletePattern,
    ExportKeys,
    ImportKeys,
    Info,
    SlowLog,
    Clients,
    PubSub,
}

impl Menu {
    pub fn label(self) -> &'static str {
        use Menu::*;
        match self {
            Refresh => tr("Refresh"),
            CopyName => tr("Copy name"),
            Open => tr("Open"),
            NewDatabase => tr("New database…"),
            NewCollection => tr("New collection…"),
            RenameCollection => tr("Rename collection…"),
            DropCollection => tr("Drop collection…"),
            DropDatabase => tr("Drop database…"),
            Indexes => tr("Indexes"),
            Schema => tr("Analyse schema"),
            Validation => tr("Validation rules"),
            ExplainAi => tr("Explain collection with AI…"),
            Import => tr("Import documents…"),
            Export => tr("Export documents…"),
            Backup => tr("Back up database…"),
            Restore => tr("Restore from a backup…"),
            Users => tr("Users and roles"),
            Status => tr("Server status"),
            Operations => tr("Current operations"),
            NewKey => tr("New key…"),
            RenameKey => tr("Rename key…"),
            ExpireKey => tr("Set time to live…"),
            DeleteKey => tr("Delete key…"),
            DeletePattern => tr("Delete keys matching a pattern…"),
            ExportKeys => tr("Export keys…"),
            ImportKeys => tr("Import keys…"),
            Info => tr("Server information"),
            SlowLog => tr("Slow log"),
            Clients => tr("Clients"),
            PubSub => tr("Publish / subscribe"),
        }
    }
}

/// The object browser of a connection.
pub enum Browser {
    Mongo(Box<mongo_tree::MongoTree>),
    Redis(Box<redis_tree::RedisTree>),
}

impl Browser {
    pub fn new(server: &ServerHandle) -> Option<Self> {
        match server.session.kind() {
            EngineKind::MongoDb => Some(Browser::Mongo(Box::new(mongo_tree::MongoTree::new(server.clone())))),
            EngineKind::Redis => Some(Browser::Redis(Box::new(redis_tree::RedisTree::new(server.clone())))),
            _ => None,
        }
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>, toasts: &mut Toasts) {
        match self {
            Browser::Mongo(t) => t.ui(ui, actions, toasts),
            Browser::Redis(t) => t.ui(ui, actions, toasts),
        }
    }

    /// Dialogs and background jobs; drawn even when the browser is hidden.
    pub fn dialogs_ui(&mut self, ctx: &egui::Context, actions: &mut Vec<Action>, toasts: &mut Toasts) {
        match self {
            Browser::Mongo(t) => t.dialogs_ui(ctx, actions, toasts),
            Browser::Redis(t) => t.dialogs_ui(ctx, actions, toasts),
        }
    }

    pub fn has_dialog(&self) -> bool {
        match self {
            Browser::Mongo(t) => t.has_dialog(),
            Browser::Redis(t) => t.has_dialog(),
        }
    }

    pub fn enabled(&self, m: Menu) -> bool {
        match self {
            Browser::Mongo(t) => t.enabled(m),
            Browser::Redis(t) => t.enabled(m),
        }
    }

    pub fn run(&mut self, m: Menu, ctx: &egui::Context, actions: &mut Vec<Action>) {
        match self {
            Browser::Mongo(t) => t.run(m, ctx, actions),
            Browser::Redis(t) => t.run(m, ctx, actions),
        }
    }

    pub fn refresh(&mut self) {
        match self {
            Browser::Mongo(t) => t.refresh(),
            Browser::Redis(t) => t.refresh(),
        }
    }

    pub fn collapse_all(&mut self) {
        match self {
            Browser::Mongo(t) => t.collapse_all(),
            Browser::Redis(t) => t.collapse_all(),
        }
    }

    pub fn focus_filter(&mut self) {
        match self {
            Browser::Mongo(t) => t.focus_filter = true,
            Browser::Redis(t) => t.focus_filter = true,
        }
    }

    pub fn databases(&self) -> Vec<String> {
        match self {
            Browser::Mongo(t) => t.database_names(),
            Browser::Redis(t) => t.database_names(),
        }
    }

    pub fn database(&self) -> Option<String> {
        match self {
            Browser::Mongo(t) => t.database(),
            Browser::Redis(t) => Some(t.db().to_string()),
        }
    }

    pub fn select_database(&mut self, name: &str) {
        match self {
            Browser::Mongo(t) => t.select_database(name),
            Browser::Redis(t) => t.select_database(name),
        }
    }

    /// The editor tab a new connection, or "new query", starts with.
    pub fn new_tab(&self, server: &ServerHandle, database: Option<String>, text: String, number: usize) -> Box<dyn TabView> {
        let database = database.or_else(|| self.database());
        match self {
            Browser::Mongo(_) => Box::new(shell::ShellTab::new(server.clone(), database, text, number)),
            Browser::Redis(_) => Box::new(console::ConsoleTab::new(server.clone(), database, text, number)),
        }
    }

    /// An editor tab of a saved session.
    pub fn restore_tab(&self, server: &ServerHandle, saved: SavedTab, number: usize) -> Box<dyn TabView> {
        match self {
            Browser::Mongo(_) => Box::new(shell::ShellTab::restore(server.clone(), saved, number)),
            Browser::Redis(_) => Box::new(console::ConsoleTab::restore(server.clone(), saved, number)),
        }
    }
}

/// A question before something that cannot be undone.
pub struct Ask<T> {
    pub title: String,
    pub message: String,
    pub ok: String,
    pub op: T,
}

impl<T> Ask<T> {
    pub fn new(title: impl Into<String>, message: impl Into<String>, ok: impl Into<String>, op: T) -> Self {
        Self { title: title.into(), message: message.into(), ok: ok.into(), op }
    }
}

/// Show the pending question; returns what was confirmed.
pub fn confirm<T>(ctx: &egui::Context, id: egui::Id, pending: &mut Option<Ask<T>>) -> Option<T> {
    let ask = pending.as_ref()?;
    let mut answer = None;
    egui::Modal::new(id.with("ask")).show(ctx, |ui| {
        ui.set_max_width(480.0);
        ui.heading(RichText::new(format!("⚠ {}", ask.title)).color(theme::danger()));
        ui.add_space(4.0);
        egui::ScrollArea::vertical().max_height(300.0).show(ui, |ui| ui.label(&ask.message));
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            if ui.button(RichText::new(&ask.ok).color(theme::danger())).clicked() {
                answer = Some(true);
            }
            if ui.button(tr("Cancel")).clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                answer = Some(false);
            }
        });
    });
    match answer? {
        true => pending.take().map(|a| a.op),
        false => {
            *pending = None;
            None
        }
    }
}

/// The OK and Cancel row of a dialog. `Some(true)` = OK.
pub fn buttons(ui: &mut egui::Ui, ok: &str, ready: bool) -> Option<bool> {
    let mut out = None;
    ui.add_space(8.0);
    ui.horizontal(|ui| {
        if ui.add_enabled(ready, egui::Button::new(ok)).clicked() {
            out = Some(true);
        }
        if ui.button(tr("Cancel")).clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            out = Some(false);
        }
    });
    out
}

/// A long transfer, shown with its progress and a button to stop it.
pub struct Job {
    pub title: String,
    pub count: Arc<AtomicU64>,
    pub cancel: CancelToken,
    pub task: Task<Result<String, String>>,
    /// Whether it changes data, so that what is listed has to be read again.
    pub changes: bool,
}

impl Job {
    /// Draw the job; returns false when it has ended.
    pub fn ui(&mut self, ui: &mut egui::Ui, toasts: &mut Toasts) -> bool {
        if let Some(r) = self.task.take() {
            match r {
                Ok(m) => toasts.success(m),
                Err(e) => toasts.error(format!("{}: {e}", self.title)),
            }
            return false;
        }
        ui.horizontal(|ui| {
            ui.spinner();
            ui.add(egui::Label::new(format!("{} ({})", self.title, self.count.load(Ordering::Relaxed))).truncate());
            if ui.small_button(tr("Cancel")).clicked() {
                self.cancel.cancel();
            }
        });
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(200));
        true
    }
}

/// A line of error text, when there is one.
pub fn error_label(ui: &mut egui::Ui, error: &str) {
    if !error.is_empty() {
        ui.label(RichText::new(error).color(theme::danger()));
    }
}

/// Bytes as shown in lists: text when it is text, else escaped.
pub fn show_bytes(b: &[u8]) -> String {
    match std::str::from_utf8(b) {
        Ok(s) if !s.chars().any(|c| c.is_control() && !matches!(c, '\n' | '\t')) => s.to_string(),
        _ => sqlvanta_core::kv::commands::escaped(b),
    }
}

/// "12.3 KB".
pub fn size_text(bytes: u64) -> String {
    let mut n = bytes as f64;
    let mut unit = "B";
    for u in ["KB", "MB", "GB", "TB"] {
        if n < 1024.0 {
            break;
        }
        n /= 1024.0;
        unit = u;
    }
    if unit == "B" {
        format!("{bytes} B")
    } else {
        format!("{n:.1} {unit}")
    }
}

/// A row of a browser tree, drawn like the rows of the SQL object browser.
/// Returns the response and whether the expander was used.
pub fn tree_row(
    ui: &mut egui::Ui,
    depth: usize,
    open: Option<bool>,
    icon: Option<crate::icons::Icon>,
    label: &str,
    detail: &str,
    selected: bool,
) -> (egui::Response, bool) {
    use egui::{pos2, vec2, Rect};
    let font = theme::font(theme::Area::Tree, egui::TextStyle::Body.resolve(ui.style()).size);
    let galley = ui.painter().layout_no_wrap(label.to_string(), font.clone(), ui.visuals().text_color());
    let extra = (!detail.is_empty()).then(|| ui.painter().layout_no_wrap(detail.to_string(), font, theme::muted(ui)));
    let indent = depth as f32 * 16.0;
    let want = indent + 46.0 + galley.size().x + extra.as_ref().map_or(0.0, |g| g.size().x + 8.0);
    let height = galley.size().y + 5.0;
    let (rect, response) = ui.allocate_exact_size(vec2(want.max(ui.available_width()), height), egui::Sense::click());
    if selected {
        ui.painter().rect_filled(rect, 0.0, ui.visuals().selection.bg_fill);
    } else if response.hovered() {
        ui.painter().rect_filled(rect, 0.0, theme::ACCENT.gamma_multiply(0.10));
    }
    let mid = rect.center().y;
    let toggle = Rect::from_center_size(pos2(rect.left() + indent + 8.0, mid), vec2(10.0, 10.0));
    if let Some(open) = open {
        let stroke = egui::Stroke::new(1.0, theme::muted(ui));
        ui.painter().rect_stroke(toggle, 1.0, stroke, egui::StrokeKind::Middle);
        ui.painter().hline(toggle.shrink(2.5).x_range(), mid, stroke);
        if !open {
            ui.painter().vline(toggle.center().x, toggle.shrink(2.5).y_range(), stroke);
        }
    }
    let mut x = rect.left() + indent + 18.0;
    if let Some(icon) = icon {
        let at = Rect::from_center_size(pos2(x + 8.0, mid), vec2(14.0, 14.0));
        crate::icons::paint(ui.painter(), at, icon, ui.visuals().dark_mode, None);
        x += 20.0;
    }
    let width = galley.size().x;
    let top = mid - galley.size().y / 2.0;
    ui.painter().galley(pos2(x, top), galley, ui.visuals().text_color());
    if let Some(g) = extra {
        ui.painter().galley(pos2(x + width + 8.0, top), g, theme::muted(ui));
    }
    response.widget_info(|| egui::WidgetInfo::selected(egui::Role::TreeItem, true, selected, label));
    let on_toggle = open.is_some() && response.clicked() && response.interact_pointer_pos().is_some_and(|p| toggle.expand(4.0).contains(p));
    let toggled = on_toggle || open.is_some() && response.double_clicked();
    (response, toggled)
}

/// The filter box at the top of a browser.
pub fn filter_box(ui: &mut egui::Ui, text: &mut String, hint: &str, focus: &mut bool) -> egui::Response {
    let r = ui.add(egui::TextEdit::singleline(text).hint_text(hint).desired_width(f32::INFINITY));
    if std::mem::take(focus) {
        r.request_focus();
    }
    ui.add_space(2.0);
    r
}

/// A context menu entry; true when picked.
pub fn entry(ui: &mut egui::Ui, browser_enabled: bool, m: Menu) -> bool {
    crate::icons::menu_item(ui, browser_enabled, None, m.label(), "")
}
