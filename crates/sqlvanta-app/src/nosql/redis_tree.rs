//! The key browser of a Redis / Valkey connection. Keys are read with `SCAN`
//! a batch at a time and shown as a tree split at the separator.

use crate::i18n::tr;
use std::cell::RefCell;
use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use egui::RichText;
use sqlvanta_core::db::CancelToken;
use sqlvanta_core::kv::keys::{Edit, KeyInfo, KeyType, ScanPage};

use super::key::{KeyTab, Target};
use super::redis_server::{ServerPage, ServerTab};
use super::{buttons, confirm, entry, redis_task, show_bytes, tree_row, Ask, Job, Menu};
use crate::icons::{self, Icon};
use crate::runtime::{self, Task};
use crate::tabs::{Action, ServerHandle};
use crate::theme;
use crate::toast::Toasts;

/// Keys asked for per step.
const BATCH: usize = 500;

#[derive(Default)]
struct Folder {
    folders: BTreeMap<Vec<u8>, Folder>,
    /// Positions in the key list.
    keys: Vec<usize>,
    count: usize,
}

struct Row {
    depth: usize,
    /// The full prefix of a folder, or `None` for a key.
    folder: Option<Vec<u8>>,
    key: usize,
    label: String,
    detail: String,
}

enum Op {
    Delete(u32, Vec<u8>),
    DeletePattern(u32, String),
}

enum Dialog {
    NewKey { name: String, kind: KeyType, field: String, value: String, error: String },
    Rename { key: Vec<u8>, to: String },
    Expire { key: Vec<u8>, seconds: String },
    DeletePattern { pattern: String },
    Export { pattern: String },
    Import { path: PathBuf, overwrite: bool },
}

/// How many databases there are, and the key count of those in use.
type Databases = (u32, std::collections::HashMap<u32, u64>);

pub struct RedisTree {
    server: ServerHandle,
    db: u32,
    /// Databases there are, and the keys of those that have some.
    databases: Option<(u32, std::collections::HashMap<u32, u64>)>,
    databases_task: Task<Result<Databases, String>>,
    keys: Vec<KeyInfo>,
    seen: HashSet<Vec<u8>>,
    cursor: u64,
    scan: Task<Result<ScanPage, String>>,
    total: Task<Result<u64, String>>,
    total_keys: Option<u64>,
    loaded: bool,
    pattern: String,
    kind: Option<KeyType>,
    separator: String,
    open: HashSet<Vec<u8>>,
    rows: Option<Vec<Row>>,
    selected: Option<Vec<u8>>,
    selected_folder: Option<Vec<u8>>,
    pub focus_filter: bool,
    error: String,
    /// Read by the key viewer tab.
    target: Target,
    dialog: Option<Dialog>,
    ask: Option<Ask<Op>>,
    change: Option<Task<Result<String, String>>>,
    jobs: Vec<Job>,
}

impl RedisTree {
    pub fn new(server: ServerHandle) -> Self {
        let db = server.session.profile().database.parse().unwrap_or(0);
        Self {
            server,
            db,
            databases: None,
            databases_task: Task::idle(),
            keys: Vec::new(),
            seen: HashSet::new(),
            cursor: 0,
            scan: Task::idle(),
            total: Task::idle(),
            total_keys: None,
            loaded: false,
            pattern: String::new(),
            kind: None,
            separator: ":".into(),
            open: HashSet::new(),
            rows: None,
            selected: None,
            selected_folder: None,
            focus_filter: false,
            error: String::new(),
            target: Rc::new(RefCell::new(None)),
            dialog: None,
            ask: None,
            change: None,
            jobs: Vec::new(),
        }
    }

    fn read_only(&self) -> bool {
        self.server.session.profile().read_only
    }

    pub fn db(&self) -> u32 {
        self.db
    }

    pub fn database_names(&self) -> Vec<String> {
        (0..self.databases.as_ref().map_or(1, |d| d.0)).map(|n| n.to_string()).collect()
    }

    pub fn select_database(&mut self, name: &str) {
        if let Ok(db) = name.parse() {
            self.db = db;
            self.selected = None;
            self.selected_folder = None;
            self.open.clear();
            self.refresh();
        }
    }

    pub fn refresh(&mut self) {
        self.loaded = false;
        self.databases = None;
        self.databases_task = Task::idle();
    }

    pub fn collapse_all(&mut self) {
        self.open.clear();
        self.rows = None;
    }

    pub fn has_dialog(&self) -> bool {
        self.dialog.is_some() || self.ask.is_some()
    }

    pub fn enabled(&self, m: Menu) -> bool {
        use Menu::*;
        let write = !self.read_only();
        match m {
            Refresh | Info | SlowLog | Clients | PubSub | Users | ExportKeys => true,
            CopyName => self.selected.is_some() || self.selected_folder.is_some(),
            Open => self.selected.is_some(),
            NewKey | ImportKeys | DeletePattern => write,
            RenameKey | ExpireKey | DeleteKey => write && self.selected.is_some(),
            _ => false,
        }
    }

    /// The pattern of the selected folder, with glob characters escaped.
    fn folder_pattern(&self) -> String {
        match &self.selected_folder {
            Some(p) => format!("{}*", glob_escape(&String::from_utf8_lossy(p))),
            None => "*".into(),
        }
    }

    fn open_key(&self, key: Vec<u8>, pinned: bool, actions: &mut Vec<Action>) {
        if !pinned {
            *self.target.borrow_mut() = Some((self.db, key.clone()));
        }
        let target = if pinned { Rc::new(RefCell::new(Some((self.db, key)))) } else { self.target.clone() };
        actions.push(Action::OpenTab(Box::new(KeyTab::new(self.server.clone(), target, pinned))));
    }

    pub fn run(&mut self, m: Menu, ctx: &egui::Context, actions: &mut Vec<Action>) {
        if !self.enabled(m) {
            return;
        }
        let selected = self.selected.clone().unwrap_or_default();
        let server = |page| Action::OpenTab(Box::new(ServerTab::new(self.server.clone(), page)));
        match m {
            Menu::Refresh => self.refresh(),
            Menu::CopyName => {
                let name = self.selected.as_ref().or(self.selected_folder.as_ref()).map(|k| show_bytes(k)).unwrap_or_default();
                ctx.copy_text(name);
            }
            Menu::Open => self.open_key(selected, false, actions),
            Menu::Info => actions.push(server(ServerPage::Info)),
            Menu::SlowLog => actions.push(server(ServerPage::SlowLog)),
            Menu::Clients => actions.push(server(ServerPage::Clients)),
            Menu::PubSub => actions.push(server(ServerPage::PubSub)),
            Menu::Users => actions.push(server(ServerPage::Acl)),
            Menu::NewKey => {
                let name = self.selected_folder.as_ref().map(|p| String::from_utf8_lossy(p).into_owned()).unwrap_or_default();
                self.dialog =
                    Some(Dialog::NewKey { name, kind: KeyType::String, field: String::new(), value: String::new(), error: String::new() });
            }
            Menu::RenameKey => {
                let to = String::from_utf8_lossy(&selected).into_owned();
                self.dialog = Some(Dialog::Rename { key: selected, to });
            }
            Menu::ExpireKey => self.dialog = Some(Dialog::Expire { key: selected, seconds: String::new() }),
            Menu::DeleteKey => {
                let message =
                    tr!("Delete the key “{key}” of database {db}? This cannot be undone.", key = show_bytes(&selected), db = self.db);
                self.ask = Some(Ask::new(tr("Delete key"), message, tr("Delete"), Op::Delete(self.db, selected)));
            }
            Menu::DeletePattern => self.dialog = Some(Dialog::DeletePattern { pattern: self.folder_pattern() }),
            Menu::ExportKeys => self.dialog = Some(Dialog::Export { pattern: self.folder_pattern() }),
            Menu::ImportKeys => {
                if let Some(path) = crate::devshot::open_dialog(rfd::FileDialog::new().add_filter(tr("Key export"), &["json"])) {
                    self.dialog = Some(Dialog::Import { path, overwrite: false });
                }
            }
            _ => {}
        }
    }

    fn step(&mut self, ctx: &egui::Context) {
        let (db, cursor, kind) = (self.db, self.cursor, self.kind);
        let pattern = glob_pattern(&self.pattern);
        self.scan = redis_task!(ctx, self.server.session, |r| r.scan(db, cursor, &pattern, kind, BATCH));
    }

    fn poll(&mut self, ctx: &egui::Context) {
        if self.databases.is_none() && !self.databases_task.is_running() {
            self.databases_task = redis_task!(ctx, self.server.session, |r| r.databases());
        }
        if let Some(r) = self.databases_task.take() {
            self.databases = Some(r.unwrap_or_else(|_| (self.db + 1, Default::default())));
        }
        if !self.loaded {
            self.loaded = true;
            self.keys.clear();
            self.seen.clear();
            self.cursor = 0;
            self.rows = None;
            self.error.clear();
            self.total_keys = None;
            let db = self.db;
            self.total = redis_task!(ctx, self.server.session, |r| r.size(db));
            self.step(ctx);
        }
        if let Some(Ok(n)) = self.total.take() {
            self.total_keys = Some(n);
        }
        if let Some(r) = self.scan.take() {
            match r {
                Ok(page) => {
                    self.cursor = page.cursor;
                    // A scan may return a key twice.
                    for k in page.keys {
                        if self.seen.insert(k.key.clone()) {
                            self.keys.push(k);
                        }
                    }
                    self.rows = None;
                }
                Err(e) => self.error = e,
            }
        }
    }

    fn build_rows(&self) -> Vec<Row> {
        let mut root = Folder::default();
        let separator = self.separator.as_bytes();
        for (i, k) in self.keys.iter().enumerate() {
            let mut at = &mut root;
            let mut rest = k.key.as_slice();
            while !separator.is_empty() {
                let Some(n) = rest.windows(separator.len()).position(|w| w == separator) else { break };
                at.count += 1;
                at = at.folders.entry(rest[..n].to_vec()).or_default();
                rest = &rest[n + separator.len()..];
            }
            at.count += 1;
            at.keys.push(i);
        }
        let mut rows = Vec::new();
        self.add_rows(&root, 0, &[], &mut rows);
        rows
    }

    fn add_rows(&self, folder: &Folder, depth: usize, prefix: &[u8], rows: &mut Vec<Row>) {
        for (name, f) in &folder.folders {
            let full = [prefix, name, self.separator.as_bytes()].concat();
            let open = self.open.contains(&full);
            rows.push(Row { depth, folder: Some(full.clone()), key: 0, label: show_bytes(name), detail: f.count.to_string() });
            if open {
                self.add_rows(f, depth + 1, &full, rows);
            }
        }
        let mut keys = folder.keys.clone();
        keys.sort_by(|a, b| self.keys[*a].key.cmp(&self.keys[*b].key));
        for i in keys {
            let k = &self.keys[i];
            let mut detail = k.kind.name().to_string();
            if let Some(t) = k.ttl {
                detail.push_str(&format!(" · {t} s"));
            }
            if let Some(m) = k.memory {
                detail.push_str(&format!(" · {}", super::size_text(m)));
            }
            rows.push(Row { depth, folder: None, key: i, label: show_bytes(&k.key[prefix.len()..]), detail });
        }
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>, toasts: &mut Toasts) {
        let ctx = ui.ctx().clone();
        self.poll(&ctx);
        let mut reload = false;
        ui.horizontal(|ui| {
            let used = |db: u32| self.databases.as_ref().and_then(|d| d.1.get(&db).copied()).unwrap_or(0);
            let total = self.databases.as_ref().map_or(1, |d| d.0);
            let mut pick = None;
            egui::ComboBox::from_id_salt("redis-db").selected_text(format!("db{}", self.db)).width(70.0).show_ui(ui, |ui| {
                for db in 0..total {
                    let label = match used(db) {
                        0 => format!("db{db}"),
                        n => tr!("db{db}  ({n} keys)", db = db, n = n),
                    };
                    if ui.selectable_label(db == self.db, label).clicked() {
                        pick = Some(db);
                    }
                }
            });
            if let Some(db) = pick {
                self.select_database(&db.to_string());
            }
            let selected = self.kind.map_or(tr("All types"), KeyType::name);
            egui::ComboBox::from_id_salt("redis-type").selected_text(selected).width(80.0).show_ui(ui, |ui| {
                reload |= ui.selectable_value(&mut self.kind, None, tr("All types")).changed();
                for t in KeyType::ALL {
                    reload |= ui.selectable_value(&mut self.kind, Some(t), t.name()).changed();
                }
            });
            if icons::button(ui, Icon::Refresh, 14.0, true, false, tr("Scan again")).clicked() {
                reload = true;
            }
        });
        let r = super::filter_box(
            ui,
            &mut self.pattern,
            &crate::icons::keys(tr("Pattern: user:* or a part of a name (Ctrl+Shift+B)")),
            &mut self.focus_filter,
        );
        reload |= r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        ui.horizontal(|ui| {
            ui.label(RichText::new(tr("Separator")).small());
            if ui.add(egui::TextEdit::singleline(&mut self.separator).desired_width(30.0)).changed() {
                self.rows = None;
            }
            let total = self.total_keys.map_or_else(String::new, |n| tr!(" of {n} keys", n = n));
            ui.label(RichText::new(format!("{}{total}", self.keys.len())).small().color(theme::muted(ui)));
        });
        if reload {
            self.loaded = false;
        }
        ui.horizontal(|ui| {
            if self.scan.is_running() {
                ui.spinner();
                ui.label(tr("Scanning…"));
            } else if self.cursor != 0 {
                if ui.button(tr("Load more")).clicked() {
                    self.step(&ctx);
                }
                ui.label(RichText::new(tr("more keys to scan")).small().color(theme::muted(ui)));
            }
        });
        if let Some(r) = self.server.session.as_redis() {
            if r.cluster {
                ui.label(RichText::new(tr("Cluster node: only the keys it holds are shown.")).small().color(theme::warning()));
            }
        }
        super::error_label(ui, &self.error);
        // A finished restore or import changes what there is.
        let mut changed = false;
        self.jobs.retain_mut(|j| {
            let running = j.ui(ui, toasts);
            changed |= !running && j.changes;
            running
        });
        if changed {
            self.refresh();
        }

        if self.rows.is_none() {
            self.rows = Some(self.build_rows());
        }
        let rows = self.rows.take().expect("built");
        let mut picked = None;
        let mut toggle = None;
        let mut pinned = false;
        let height = ui.text_style_height(&egui::TextStyle::Body) + 5.0;
        ui.spacing_mut().item_spacing.y = 0.0;
        crate::widgets::scroll_straight(ui);
        egui::ScrollArea::both().auto_shrink([false, false]).show_rows(ui, height, rows.len(), |ui, range| {
            for row in &rows[range] {
                let key = row.folder.is_none().then(|| self.keys[row.key].key.clone());
                let selected = match &row.folder {
                    Some(f) => self.selected_folder.as_ref() == Some(f),
                    None => self.selected == key,
                };
                let open = row.folder.as_ref().map(|f| self.open.contains(f));
                let icon = if row.folder.is_some() { Icon::Folder } else { Icon::Key };
                let (response, _) = tree_row(ui, row.depth, open, Some(icon), &row.label, &row.detail, selected);
                if response.clicked() || response.secondary_clicked() {
                    self.selected = key.clone();
                    self.selected_folder = row.folder.clone();
                }
                if response.clicked() {
                    match &row.folder {
                        Some(f) => toggle = Some(f.clone()),
                        None => picked = Some(Menu::Open),
                    }
                }
                response.context_menu(|ui| {
                    self.selected = key.clone();
                    self.selected_folder = row.folder.clone();
                    let items: &[Menu] = if row.folder.is_some() {
                        &[Menu::NewKey, Menu::ExportKeys, Menu::DeletePattern, Menu::CopyName]
                    } else {
                        &[Menu::Open, Menu::RenameKey, Menu::ExpireKey, Menu::CopyName, Menu::DeleteKey]
                    };
                    for m in items {
                        if entry(ui, self.enabled(*m), *m) {
                            picked = Some(*m);
                        }
                    }
                    if row.folder.is_none() && icons::menu_item(ui, true, None, tr("Open in its own tab"), "") {
                        picked = Some(Menu::Open);
                        pinned = true;
                    }
                });
            }
        });
        self.rows = Some(rows);
        if let Some(f) = toggle {
            if !self.open.remove(&f) {
                self.open.insert(f);
            }
            self.rows = None;
        }
        let rest = ui.available_rect_before_wrap();
        ui.interact(rest, ui.scope_id().with("back"), egui::Sense::click()).context_menu(|ui| {
            for m in [Menu::NewKey, Menu::Refresh, Menu::ExportKeys, Menu::ImportKeys, Menu::DeletePattern] {
                if entry(ui, self.enabled(m), m) {
                    picked = Some(m);
                }
            }
        });
        match picked {
            Some(Menu::Open) => {
                if let Some(k) = self.selected.clone() {
                    self.open_key(k, pinned, actions);
                }
            }
            Some(m) => self.run(m, &ctx, actions),
            None => {}
        }
    }

    fn job(&mut self, title: String, changes: bool) -> (Arc<AtomicU64>, CancelToken) {
        let (count, cancel) = (Arc::new(AtomicU64::new(0)), CancelToken::new());
        self.jobs.push(Job { title, count: count.clone(), cancel: cancel.clone(), task: Task::idle(), changes });
        (count, cancel)
    }

    pub fn dialogs_ui(&mut self, ctx: &egui::Context, actions: &mut Vec<Action>, toasts: &mut Toasts) {
        self.poll(ctx);
        let _ = actions;
        if let Some(r) = self.change.as_mut().and_then(Task::take) {
            self.change = None;
            match r {
                Ok(m) => toasts.success(m),
                Err(e) => toasts.error(e),
            }
            self.refresh();
        }
        let id = egui::Id::unique(("redis-tree", self.server.id));
        let s = self.server.session.clone();
        if let Some(op) = confirm(ctx, id, &mut self.ask) {
            self.change = Some(match op {
                Op::Delete(db, key) => {
                    self.selected = None;
                    redis_task!(ctx, s, |r| async {
                        r.delete(db, std::slice::from_ref(&key)).await.map(|n| trn!("Deleted {n} key", "Deleted {n} keys", n, n = n))
                    })
                }
                Op::DeletePattern(db, pattern) => {
                    redis_task!(ctx, s, |r| async {
                        r.delete_matching(db, &pattern, None).await.map(|n| trn!("Deleted {n} key", "Deleted {n} keys", n, n = n))
                    })
                }
            });
        }
        let Some(mut dialog) = self.dialog.take() else { return };
        let mut answer = None;
        egui::Modal::new(id.with("dialog")).show(ctx, |ui| {
            ui.set_min_width(360.0);
            answer = dialog_ui(ui, &mut dialog, self.db);
        });
        match answer {
            None => self.dialog = Some(dialog),
            Some(false) => {}
            Some(true) => self.accept(ctx, dialog),
        }
    }

    fn accept(&mut self, ctx: &egui::Context, dialog: Dialog) {
        let s = self.server.session.clone();
        let db = self.db;
        match dialog {
            Dialog::NewKey { name, kind, field, value, .. } => {
                let edit = match first_element(kind, &field, &value) {
                    Ok(e) => e,
                    Err(error) => {
                        self.dialog = Some(Dialog::NewKey { name, kind, field, value, error });
                        return;
                    }
                };
                let key = name.into_bytes();
                self.selected = Some(key.clone());
                *self.target.borrow_mut() = Some((db, key.clone()));
                self.change =
                    Some(redis_task!(ctx, s, |r| async { r.create(db, &key, &edit).await.map(|()| tr("Key created").to_string()) }));
            }
            Dialog::Rename { key, to } => {
                let to = to.into_bytes();
                self.selected = Some(to.clone());
                self.change = Some(redis_task!(ctx, s, |r| async { r.rename(db, &key, &to).await.map(|()| tr("Renamed").to_string()) }));
            }
            Dialog::Expire { key, seconds } => {
                let seconds = seconds.trim().parse::<u64>().ok();
                self.change = Some(redis_task!(ctx, s, |r| async {
                    r.set_ttl(db, &key, seconds).await.map(|()| match seconds {
                        Some(n) => tr!("Expires in {n} seconds", n = n),
                        None => tr("The key no longer expires").to_string(),
                    })
                }));
            }
            Dialog::DeletePattern { pattern } => {
                let message = tr!(
                    "Delete every key of database {db} that matches “{pattern}”? The keys are found while deleting; this cannot be undone.",
                    db = db,
                    pattern = pattern
                );
                self.ask = Some(Ask::new(tr("Delete matching keys"), message, tr("Delete them"), Op::DeletePattern(db, pattern)));
            }
            Dialog::Export { pattern } => {
                let dialog = rfd::FileDialog::new().add_filter(tr("Key export"), &["json"]);
                let Some(path) = crate::devshot::save_dialog(dialog, &format!("redis-db{db}.json")) else { return };
                let (count, cancel) = self.job(tr("Exporting keys").into(), false);
                let task = runtime::spawn(ctx, async move {
                    let Some(r) = s.as_redis() else { return Err(tr("Not a Redis connection").to_string()) };
                    let keys = r.keys_matching(db, &pattern).await.map_err(|e| e.to_string())?;
                    let progress = |n| count.store(n, Ordering::Relaxed);
                    let n = r.export(db, keys, &path, &cancel, progress).await.map_err(|e| e.to_string())?;
                    Ok(tr!("Exported {n} keys to {path}", n = n, path = path.display()))
                });
                self.jobs.last_mut().expect("just added").task = task;
            }
            Dialog::Import { path, overwrite } => {
                let (count, cancel) = self.job(tr("Importing keys").into(), true);
                let task = runtime::spawn(ctx, async move {
                    let Some(r) = s.as_redis() else { return Err(tr("Not a Redis connection").to_string()) };
                    let progress = |n| count.store(n, Ordering::Relaxed);
                    let done = r.import(db, &path, overwrite, &cancel, progress).await.map_err(|e| e.to_string())?;
                    Ok(tr!("{written} keys written, {skipped} existing keys left alone", written = done.written, skipped = done.skipped))
                });
                self.jobs.last_mut().expect("just added").task = task;
            }
        }
    }
}

fn glob_escape(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if matches!(c, '*' | '?' | '[' | ']' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// A plain word finds names containing it; a pattern is used as it is.
fn glob_pattern(filter: &str) -> String {
    if filter.is_empty() || filter.contains(['*', '?', '[']) {
        filter.to_string()
    } else {
        format!("*{}*", glob_escape(filter))
    }
}

/// The first element of a new key.
fn first_element(kind: KeyType, field: &str, value: &str) -> Result<Edit, String> {
    let bytes = value.as_bytes().to_vec();
    Ok(match kind {
        KeyType::String => Edit::SetString(bytes),
        KeyType::Hash => Edit::SetField { old_field: None, field: field.into(), value: bytes },
        KeyType::List => Edit::PushItem { value: bytes, front: false },
        KeyType::Set => Edit::SetMember { old: None, member: bytes },
        KeyType::ZSet => {
            let score = field.trim().parse().map_err(|_| tr("The score must be a number").to_string())?;
            Edit::SetScored { old: None, member: bytes, score }
        }
        KeyType::Stream => Edit::AddEntry { id: "*".into(), fields: vec![(field.into(), bytes)] },
        KeyType::Other => return Err(tr("Pick a type").into()),
    })
}

fn dialog_ui(ui: &mut egui::Ui, dialog: &mut Dialog, db: u32) -> Option<bool> {
    let hint = |ui: &mut egui::Ui, text: &str| ui.label(RichText::new(text).small().color(theme::muted(ui)));
    match dialog {
        Dialog::NewKey { name, kind, field, value, error } => {
            ui.heading(tr!("New key in db{db}", db = db));
            ui.label(tr("Name"));
            ui.text_edit_singleline(name);
            ui.horizontal(|ui| {
                for t in KeyType::ALL {
                    ui.selectable_value(kind, t, t.name());
                }
            });
            let extra = match kind {
                KeyType::Hash | KeyType::Stream => Some(tr("Field")),
                KeyType::ZSet => Some(tr("Score")),
                _ => None,
            };
            if let Some(label) = extra {
                ui.label(label);
                ui.text_edit_singleline(field);
            }
            ui.label(if matches!(kind, KeyType::Set | KeyType::ZSet) { tr("Member") } else { tr("Value") });
            ui.text_edit_multiline(value);
            super::error_label(ui, error);
            buttons(ui, tr("Create"), !name.is_empty() && (extra.is_none() || !field.is_empty()))
        }
        Dialog::Rename { key, to } => {
            ui.heading(tr!("Rename {key}", key = show_bytes(key)));
            ui.text_edit_singleline(to);
            buttons(ui, tr("Rename"), !to.is_empty() && to.as_bytes() != key.as_slice())
        }
        Dialog::Expire { key, seconds } => {
            ui.heading(tr!("Time to live of {key}", key = show_bytes(key)));
            ui.text_edit_singleline(seconds);
            hint(ui, tr("Seconds from now. Empty: the key does not expire."));
            let ok = seconds.trim().is_empty() || seconds.trim().parse::<u64>().is_ok_and(|n| n > 0);
            buttons(ui, tr("Set"), ok)
        }
        Dialog::DeletePattern { pattern } => {
            ui.heading(tr("Delete keys matching a pattern"));
            ui.text_edit_singleline(pattern);
            hint(ui, tr("* any text, ? one character, \\ before a literal * or ?."));
            buttons(ui, tr("Delete…"), !pattern.is_empty())
        }
        Dialog::Export { pattern } => {
            ui.heading(tr("Export keys"));
            ui.label(tr("Pattern"));
            ui.text_edit_singleline(pattern);
            buttons(ui, tr("Export…"), !pattern.is_empty())
        }
        Dialog::Import { path, overwrite } => {
            ui.heading(tr!("Import keys into db{db}", db = db));
            ui.label(path.display().to_string());
            ui.checkbox(overwrite, tr("Overwrite keys that exist"));
            buttons(ui, tr("Import"), true)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns() {
        assert_eq!(glob_pattern(""), "");
        assert_eq!(glob_pattern("user:*"), "user:*");
        assert_eq!(glob_pattern("a]b"), "*a\\]b*");
    }
}
