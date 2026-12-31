//! The object browser of a MongoDB connection: databases, collections, views
//! and their indexes.

use crate::i18n::tr;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use sqlvanta_core::db::CancelToken;
use sqlvanta_core::mongo::data::{CollectionInfo, DatabaseInfo};
use sqlvanta_core::mongo::files::{self, FileFormat, OnDuplicate};
use sqlvanta_core::mongo::{doc, Document};

use super::collection::{CollectionTab, Page};
use super::mongo_admin::{AdminPage, AdminTab};
use super::{buttons, confirm, entry, mongo_task, tree_row, Ask, Job, Menu};
use crate::devshot::{open_dialog, save_dialog};
use crate::icons::Icon;
use crate::runtime::{self, Task};
use crate::tabs::{Action, ServerHandle};
use crate::theme;
use crate::toast::Toasts;

#[derive(Clone, PartialEq, Eq, Hash, Default)]
enum Node {
    #[default]
    None,
    Database(String),
    Collection(String, String),
    Index(String, String, String),
}

impl Node {
    fn database(&self) -> Option<&str> {
        match self {
            Node::None => None,
            Node::Database(d) | Node::Collection(d, _) | Node::Index(d, _, _) => Some(d),
        }
    }
}

enum Op {
    DropDatabase(String),
    DropCollection(String, String),
    Restore { database: String, path: std::path::PathBuf, collections: Vec<String>, replace: bool },
}

enum Dialog {
    /// A new database has its first collection created with it.
    NewDatabase {
        name: String,
        collection: String,
    },
    NewCollection {
        database: String,
        name: String,
    },
    Rename {
        database: String,
        from: String,
        to: String,
    },
    Import {
        database: String,
        collection: String,
        path: std::path::PathBuf,
        format: FileFormat,
        detect: bool,
        duplicates: OnDuplicate,
    },
    Restore {
        database: String,
        path: std::path::PathBuf,
        collections: Vec<(String, bool)>,
        replace: bool,
    },
}

type Loading<T> = Task<Result<T, String>>;

/// Depth, node, open state, icon, label and detail of a tree row.
type Row = (usize, Node, Option<bool>, Option<Icon>, String, String);

pub struct MongoTree {
    server: ServerHandle,
    databases: Option<Result<Vec<DatabaseInfo>, String>>,
    databases_task: Loading<Vec<DatabaseInfo>>,
    collections: HashMap<String, Result<Vec<CollectionInfo>, String>>,
    collection_tasks: HashMap<String, Loading<Vec<CollectionInfo>>>,
    indexes: HashMap<(String, String), Result<Vec<Document>, String>>,
    index_tasks: HashMap<(String, String), Loading<Vec<Document>>>,
    expanded: HashSet<Node>,
    selected: Node,
    filter: String,
    pub focus_filter: bool,
    dialog: Option<Dialog>,
    ask: Option<Ask<Op>>,
    /// A change in progress; reloads the tree when done.
    change: Option<Loading<String>>,
    jobs: Vec<Job>,
    asked: bool,
}

impl MongoTree {
    pub fn new(server: ServerHandle) -> Self {
        let first = server.session.profile().first_database().to_string();
        let mut selected = Node::None;
        let mut expanded = HashSet::new();
        if !first.is_empty() {
            selected = Node::Database(first.clone());
            expanded.insert(Node::Database(first));
        }
        Self {
            server,
            databases: None,
            databases_task: Task::idle(),
            collections: HashMap::new(),
            collection_tasks: HashMap::new(),
            indexes: HashMap::new(),
            index_tasks: HashMap::new(),
            expanded,
            selected,
            filter: String::new(),
            focus_filter: false,
            dialog: None,
            ask: None,
            change: None,
            jobs: Vec::new(),
            asked: false,
        }
    }

    fn read_only(&self) -> bool {
        self.server.session.profile().read_only
    }

    pub fn database(&self) -> Option<String> {
        self.selected.database().map(str::to_string)
    }

    pub fn database_names(&self) -> Vec<String> {
        match &self.databases {
            Some(Ok(d)) => d.iter().map(|d| d.name.clone()).collect(),
            _ => Vec::new(),
        }
    }

    pub fn select_database(&mut self, name: &str) {
        self.selected = Node::Database(name.to_string());
        self.expanded.insert(self.selected.clone());
    }

    pub fn refresh(&mut self) {
        self.asked = false;
        self.collections.clear();
        self.collection_tasks.clear();
        self.indexes.clear();
        self.index_tasks.clear();
    }

    pub fn collapse_all(&mut self) {
        self.expanded.clear();
    }

    pub fn has_dialog(&self) -> bool {
        self.dialog.is_some() || self.ask.is_some()
    }

    fn selected_collection(&self) -> Option<(String, String)> {
        match &self.selected {
            Node::Collection(d, c) | Node::Index(d, c, _) => Some((d.clone(), c.clone())),
            _ => None,
        }
    }

    fn is_view(&self, database: &str, collection: &str) -> bool {
        matches!(self.collections.get(database), Some(Ok(list)) if list.iter().any(|c| c.name == collection && c.is_view()))
    }

    pub fn enabled(&self, m: Menu) -> bool {
        use Menu::*;
        let write = !self.read_only();
        let database = self.selected.database().is_some();
        let collection = self.selected_collection();
        let table = collection.as_ref().is_some_and(|(d, c)| !self.is_view(d, c));
        match m {
            Refresh | Users | Status | Operations => true,
            CopyName => self.selected != Node::None,
            Open | Export | ExplainAi => collection.is_some(),
            Indexes | Schema => table,
            Validation => table,
            NewDatabase => write,
            NewCollection | DropDatabase => write && database,
            RenameCollection | Import => write && table,
            DropCollection => write && collection.is_some(),
            Backup => database,
            Restore => write,
            _ => false,
        }
    }

    fn open(&self, page: Page, actions: &mut Vec<Action>) {
        if let Some((d, c)) = self.selected_collection() {
            let view = self.is_view(&d, &c);
            actions.push(Action::OpenTab(Box::new(CollectionTab::new(self.server.clone(), d, c, view, page))));
        }
    }

    pub fn run(&mut self, m: Menu, ctx: &egui::Context, actions: &mut Vec<Action>) {
        if !self.enabled(m) {
            return;
        }
        let database = self.selected.database().unwrap_or_default().to_string();
        let collection = self.selected_collection().map(|c| c.1).unwrap_or_default();
        match m {
            Menu::Refresh => self.refresh(),
            Menu::CopyName => ctx.copy_text(match &self.selected {
                Node::None => String::new(),
                Node::Database(d) => d.clone(),
                Node::Collection(_, c) => c.clone(),
                Node::Index(_, _, i) => i.clone(),
            }),
            Menu::Open => self.open(Page::Documents, actions),
            Menu::Indexes => self.open(Page::Indexes, actions),
            Menu::Schema => self.open(Page::Schema, actions),
            Menu::Validation => self.open(Page::Validation, actions),
            Menu::ExplainAi => actions.push(Action::ExplainTable { server: self.server.id, database, table: collection }),
            Menu::Users => actions.push(Action::OpenTab(Box::new(AdminTab::new(self.server.clone(), AdminPage::Users)))),
            Menu::Status => actions.push(Action::OpenTab(Box::new(AdminTab::new(self.server.clone(), AdminPage::Status)))),
            Menu::Operations => actions.push(Action::OpenTab(Box::new(AdminTab::new(self.server.clone(), AdminPage::Operations)))),
            Menu::NewDatabase => self.dialog = Some(Dialog::NewDatabase { name: String::new(), collection: String::new() }),
            Menu::NewCollection => self.dialog = Some(Dialog::NewCollection { database, name: String::new() }),
            Menu::RenameCollection => {
                self.dialog = Some(Dialog::Rename { database, from: collection.clone(), to: collection });
            }
            Menu::DropDatabase => {
                let message =
                    tr!("Drop the database “{database}” with all its collections and users? This cannot be undone.", database = database);
                self.ask = Some(Ask::new(tr("Drop database"), message, tr("Drop database"), Op::DropDatabase(database)));
            }
            Menu::DropCollection => {
                let message = tr!(
                    "Drop “{database}.{collection}” with all its documents and indexes? This cannot be undone.",
                    database = database,
                    collection = collection
                );
                self.ask = Some(Ask::new(tr("Drop collection"), message, tr("Drop"), Op::DropCollection(database, collection)));
            }
            Menu::Import => {
                let dialog = rfd::FileDialog::new().add_filter(tr("JSON, JSON Lines, CSV"), &["json", "jsonl", "ndjson", "csv"]);
                if let Some(path) = open_dialog(dialog) {
                    let format = FileFormat::of(&path);
                    let duplicates = OnDuplicate::Stop;
                    self.dialog = Some(Dialog::Import { database, collection, path, format, detect: true, duplicates });
                }
            }
            Menu::Export => self.export(ctx, database, collection),
            Menu::Backup => self.backup(ctx, database, Vec::new()),
            Menu::Restore => {
                let Some(path) = open_dialog(rfd::FileDialog::new().add_filter(tr("Backup"), &["zip"])) else { return };
                match files::read_manifest(&path) {
                    Ok(m) => {
                        let target = if database.is_empty() { m.database.clone() } else { database };
                        let collections = m.collections.into_iter().map(|c| (c.name, true)).collect();
                        self.dialog = Some(Dialog::Restore { database: target, path, collections, replace: false });
                    }
                    Err(e) => self.change = Some(failed(ctx, e.to_string())),
                }
            }
            _ => {}
        }
    }

    fn job(&mut self, title: String, changes: bool) -> (Arc<AtomicU64>, CancelToken) {
        let (count, cancel) = (Arc::new(AtomicU64::new(0)), CancelToken::new());
        self.jobs.push(Job { title, count: count.clone(), cancel: cancel.clone(), task: Task::idle(), changes });
        (count, cancel)
    }

    fn export(&mut self, ctx: &egui::Context, database: String, collection: String) {
        let dialog =
            rfd::FileDialog::new().add_filter(tr("JSON Lines"), &["jsonl"]).add_filter("JSON", &["json"]).add_filter("CSV", &["csv"]);
        let Some(path) = save_dialog(dialog, &format!("{collection}.jsonl")) else { return };
        let format = FileFormat::of(&path);
        let (count, cancel) = self.job(tr!("Exporting {collection}", collection = collection), false);
        let session = self.server.session.clone();
        let task = runtime::spawn(ctx, async move {
            let Some(m) = session.as_mongo() else { return Err(tr("Not a MongoDB connection").to_string()) };
            let progress = |n| count.store(n, Ordering::Relaxed);
            let n = m.export(&database, &collection, doc! {}, format, &path, &cancel, progress).await.map_err(|e| e.to_string())?;
            Ok(tr!("Exported {n} documents to {path}", n = n, path = path.display()))
        });
        self.jobs.last_mut().expect("just added").task = task;
    }

    fn backup(&mut self, ctx: &egui::Context, database: String, only: Vec<String>) {
        let name = only.first().map_or_else(|| database.clone(), |c| format!("{database}.{c}"));
        let dialog = rfd::FileDialog::new().add_filter(tr("Backup"), &["zip"]);
        let Some(path) = save_dialog(dialog, &format!("{name}.mongo.zip")) else { return };
        let (count, cancel) = self.job(tr!("Backing up {name}", name = name), false);
        let session = self.server.session.clone();
        let task = runtime::spawn(ctx, async move {
            let Some(m) = session.as_mongo() else { return Err(tr("Not a MongoDB connection").to_string()) };
            let progress = |_: &str, n| count.store(n, Ordering::Relaxed);
            let n = m.backup(&database, &only, &path, &cancel, progress).await.map_err(|e| e.to_string())?;
            Ok(tr!("Backed up {n} documents to {path}", n = n, path = path.display()))
        });
        self.jobs.last_mut().expect("just added").task = task;
    }

    fn start(&mut self, ctx: &egui::Context, op: Op) {
        let s = self.server.session.clone();
        match op {
            Op::DropDatabase(d) => {
                self.selected = Node::None;
                self.change = Some(mongo_task!(ctx, s, |m| async { m.drop_database(&d).await.map(|()| tr!("Dropped {d}", d = d)) }));
            }
            Op::DropCollection(d, c) => {
                self.selected = Node::Database(d.clone());
                self.change = Some(mongo_task!(ctx, s, |m| async { m.drop_collection(&d, &c).await.map(|()| tr!("Dropped {c}", c = c)) }));
            }
            Op::Restore { database, path, collections, replace } => {
                let (count, cancel) = self.job(tr!("Restoring into {database}", database = database), true);
                let task = runtime::spawn(ctx, async move {
                    let Some(m) = s.as_mongo() else { return Err(tr("Not a MongoDB connection").to_string()) };
                    let progress = |_: &str, n| count.store(n, Ordering::Relaxed);
                    let r = m.restore(&database, &path, &collections, replace, &cancel, progress).await;
                    let n = r.map_err(|e| e.to_string())?;
                    Ok(tr!("Restored {n} documents into {database}", n = n, database = database))
                });
                self.jobs.last_mut().expect("just added").task = task;
            }
        }
    }

    fn poll(&mut self, ctx: &egui::Context) {
        if !self.asked {
            self.asked = true;
            self.databases_task = mongo_task!(ctx, self.server.session, |m| m.databases());
        }
        if let Some(r) = self.databases_task.take() {
            self.databases = Some(r);
        }
        let done: Vec<String> = self.collection_tasks.iter_mut().filter_map(|(d, t)| t.poll().then(|| d.clone())).collect();
        for d in done {
            if let Some(r) = self.collection_tasks.remove(&d).and_then(|mut t| t.take()) {
                self.collections.insert(d, r);
            }
        }
        let done: Vec<(String, String)> = self.index_tasks.iter_mut().filter_map(|(k, t)| t.poll().then(|| k.clone())).collect();
        for k in done {
            if let Some(r) = self.index_tasks.remove(&k).and_then(|mut t| t.take()) {
                self.indexes.insert(k, r);
            }
        }
    }

    fn load_open(&mut self, ctx: &egui::Context) {
        for node in &self.expanded {
            match node {
                Node::Database(d) if !self.collections.contains_key(d) && !self.collection_tasks.contains_key(d) => {
                    let (s, name) = (self.server.session.clone(), d.clone());
                    self.collection_tasks.insert(d.clone(), mongo_task!(ctx, s, |m| m.collections(&name)));
                }
                Node::Collection(d, c) => {
                    let key = (d.clone(), c.clone());
                    if !self.indexes.contains_key(&key) && !self.index_tasks.contains_key(&key) {
                        let (s, d, c) = (self.server.session.clone(), d.clone(), c.clone());
                        self.index_tasks.insert(key, mongo_task!(ctx, s, |m| m.indexes(&d, &c)));
                    }
                }
                _ => {}
            }
        }
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>, toasts: &mut Toasts) {
        let ctx = ui.ctx().clone();
        self.poll(&ctx);
        self.load_open(&ctx);
        super::filter_box(ui, &mut self.filter, &crate::icons::keys(tr("Filter collections (Ctrl+Shift+B)")), &mut self.focus_filter);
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

        // Rows: depth, node, expander state, icon, label, detail.
        let mut rows: Vec<Row> = Vec::new();
        let needle = self.filter.to_lowercase();
        let note = |depth, text: String| (depth, Node::None, None, None, text, String::new());
        match &self.databases {
            None => rows.push(note(0, tr("Loading…").into())),
            Some(Err(e)) => rows.push(note(0, e.clone())),
            Some(Ok(databases)) => {
                for d in databases {
                    let node = Node::Database(d.name.clone());
                    let open = self.expanded.contains(&node);
                    let size = if d.size > 0 { super::size_text(d.size as u64) } else { String::new() };
                    rows.push((0, node, Some(open), Some(Icon::Database), d.name.clone(), size));
                    if !open {
                        continue;
                    }
                    match self.collections.get(&d.name) {
                        None => rows.push(note(1, tr("Loading…").into())),
                        Some(Err(e)) => rows.push(note(1, e.clone())),
                        Some(Ok(list)) => {
                            if list.is_empty() {
                                rows.push(note(1, tr("No collections").into()));
                            }
                            for c in list.iter().filter(|c| c.name.to_lowercase().contains(&needle)) {
                                let node = Node::Collection(d.name.clone(), c.name.clone());
                                let open = (!c.is_view()).then(|| self.expanded.contains(&node));
                                let icon = if c.is_view() { Icon::View } else { Icon::Table };
                                let kind = if c.kind == "collection" { String::new() } else { c.kind.clone() };
                                rows.push((1, node, open, Some(icon), c.name.clone(), kind));
                                if open != Some(true) {
                                    continue;
                                }
                                match self.indexes.get(&(d.name.clone(), c.name.clone())) {
                                    None => rows.push(note(2, tr("Loading…").into())),
                                    Some(Err(e)) => rows.push(note(2, e.clone())),
                                    Some(Ok(list)) => {
                                        for i in list {
                                            let name = i.get_str("name").unwrap_or_default().to_string();
                                            let node = Node::Index(d.name.clone(), c.name.clone(), name.clone());
                                            let keys = i
                                                .get_document("key")
                                                .map(|k| k.iter().map(|(f, v)| format!("{f} {v}")).collect::<Vec<_>>().join(", "));
                                            rows.push((2, node, None, Some(Icon::Index), name, keys.unwrap_or_default()));
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        let mut picked = None;
        let height = ui.text_style_height(&egui::TextStyle::Body) + 5.0;
        ui.spacing_mut().item_spacing.y = 0.0;
        crate::widgets::scroll_straight(ui);
        egui::ScrollArea::both().auto_shrink([false, false]).show_rows(ui, height, rows.len(), |ui, range| {
            for (depth, node, open, icon, label, detail) in &rows[range] {
                let selected = *node != Node::None && self.selected == *node;
                let (response, toggled) = tree_row(ui, *depth, *open, *icon, label, detail, selected);
                if *node == Node::None {
                    response.on_hover_text(label);
                    continue;
                }
                if response.clicked() || response.secondary_clicked() {
                    self.selected = node.clone();
                }
                if toggled && !self.expanded.remove(node) {
                    self.expanded.insert(node.clone());
                }
                // A collection opens on a click beside its expander.
                if response.clicked() && !toggled {
                    match node {
                        Node::Collection(..) => picked = Some(Menu::Open),
                        Node::Index(..) => picked = Some(Menu::Indexes),
                        _ => {}
                    }
                }
                response.context_menu(|ui| {
                    self.selected = node.clone();
                    let items: &[Menu] = match node {
                        Node::Database(_) => {
                            &[Menu::NewCollection, Menu::Backup, Menu::Restore, Menu::CopyName, Menu::Refresh, Menu::DropDatabase]
                        }
                        Node::Collection(..) => &[
                            Menu::Open,
                            Menu::Indexes,
                            Menu::Schema,
                            Menu::Validation,
                            Menu::ExplainAi,
                            Menu::Import,
                            Menu::Export,
                            Menu::RenameCollection,
                            Menu::CopyName,
                            Menu::DropCollection,
                        ],
                        _ => &[Menu::Indexes, Menu::CopyName],
                    };
                    for m in items {
                        if entry(ui, self.enabled(*m), *m) {
                            picked = Some(*m);
                        }
                    }
                });
            }
        });
        // The rest of the panel: the server's own menu.
        let rest = ui.available_rect_before_wrap();
        let back = ui.interact(rest, ui.scope_id().with("back"), egui::Sense::click());
        back.context_menu(|ui| {
            for m in [Menu::NewDatabase, Menu::Refresh, Menu::Users, Menu::Status, Menu::Operations] {
                if entry(ui, self.enabled(m), m) {
                    picked = Some(m);
                }
            }
        });
        if let Some(m) = picked {
            self.run(m, &ctx, actions);
        }
    }

    pub fn dialogs_ui(&mut self, ctx: &egui::Context, actions: &mut Vec<Action>, toasts: &mut Toasts) {
        self.poll(ctx);
        if let Some(r) = self.change.as_mut().and_then(Task::take) {
            self.change = None;
            match r {
                Ok(m) => toasts.success(m),
                Err(e) => toasts.error(e),
            }
            self.refresh();
        }
        let _ = actions;
        let id = egui::Id::unique(("mongo-tree", self.server.id));
        if let Some(op) = confirm(ctx, id, &mut self.ask) {
            self.start(ctx, op);
        }
        let Some(mut dialog) = self.dialog.take() else { return };
        let mut answer = None;
        egui::Modal::new(id.with("dialog")).show(ctx, |ui| {
            ui.set_min_width(360.0);
            answer = dialog_ui(ui, &mut dialog);
        });
        match answer {
            None => self.dialog = Some(dialog),
            Some(false) => {}
            Some(true) => self.accept(ctx, dialog),
        }
    }

    fn accept(&mut self, ctx: &egui::Context, dialog: Dialog) {
        let s = self.server.session.clone();
        match dialog {
            Dialog::NewDatabase { name, collection } => {
                self.selected = Node::Database(name.clone());
                self.expanded.insert(self.selected.clone());
                self.change = Some(mongo_task!(ctx, s, |m| async {
                    m.create_database(&name, &collection).await.map(|()| tr!("Created {name}", name = name))
                }));
            }
            Dialog::NewCollection { database, name } => {
                self.expanded.insert(Node::Database(database.clone()));
                self.change = Some(mongo_task!(ctx, s, |m| async {
                    m.create_collection(&database, &name, Document::new()).await.map(|()| tr!("Created {name}", name = name))
                }));
            }
            Dialog::Rename { database, from, to } => {
                self.selected = Node::Collection(database.clone(), to.clone());
                self.change = Some(mongo_task!(ctx, s, |m| async {
                    m.rename_collection(&database, &from, &to).await.map(|()| tr!("Renamed to {to}", to = to))
                }));
            }
            Dialog::Import { database, collection, path, format, detect, duplicates } => {
                let (count, cancel) = self.job(tr!("Importing into {collection}", collection = collection), true);
                let task = runtime::spawn(ctx, async move {
                    let Some(m) = s.as_mongo() else { return Err(tr("Not a MongoDB connection").to_string()) };
                    let progress = |n| count.store(n, Ordering::Relaxed);
                    let r = m.import(&database, &collection, &path, format, detect, duplicates, &cancel, progress).await;
                    let r = r.map_err(|e| e.to_string())?;
                    Ok(tr!(
                        "Imported {inserted} documents, {replaced} replaced, {skipped} skipped",
                        inserted = r.inserted,
                        replaced = r.replaced,
                        skipped = r.skipped
                    ))
                });
                self.jobs.last_mut().expect("just added").task = task;
            }
            Dialog::Restore { database, path, collections, replace } => {
                let collections: Vec<String> = collections.into_iter().filter(|c| c.1).map(|c| c.0).collect();
                let op = Op::Restore { database: database.clone(), path, collections: collections.clone(), replace };
                if replace {
                    let message = tr!(
                        "Replace {collections} in “{database}” with the backup? Their current documents are dropped.",
                        collections = collections.join(", "),
                        database = database
                    );
                    self.ask = Some(Ask::new(tr("Restore over existing data"), message, tr("Replace"), op));
                } else {
                    self.start(ctx, op);
                }
            }
        }
    }
}

fn failed(ctx: &egui::Context, e: String) -> Loading<String> {
    runtime::spawn(ctx, async move { Err(e) })
}

/// `Some(true)` = OK, `Some(false)` = cancelled.
fn dialog_ui(ui: &mut egui::Ui, dialog: &mut Dialog) -> Option<bool> {
    let field = |ui: &mut egui::Ui, label: &str, text: &mut String| {
        ui.label(label);
        ui.text_edit_singleline(text)
    };
    match dialog {
        Dialog::NewDatabase { name, collection } => {
            ui.heading(tr("New database"));
            field(ui, tr("Name"), name);
            field(ui, tr("First collection"), collection);
            ui.label(egui::RichText::new(tr("MongoDB keeps a database only while it has a collection.")).small().color(theme::muted(ui)));
            buttons(ui, tr("Create"), !name.trim().is_empty() && !collection.trim().is_empty())
        }
        Dialog::NewCollection { database, name } => {
            ui.heading(tr!("New collection in {database}", database = database));
            field(ui, tr("Name"), name);
            buttons(ui, tr("Create"), !name.trim().is_empty())
        }
        Dialog::Rename { from, to, .. } => {
            ui.heading(tr!("Rename {from}", from = from));
            field(ui, tr("New name"), to);
            buttons(ui, tr("Rename"), !to.trim().is_empty() && to != from)
        }
        Dialog::Import { collection, path, format, detect, duplicates, .. } => {
            ui.heading(tr!("Import into {collection}", collection = collection));
            ui.label(path.display().to_string());
            ui.horizontal(|ui| {
                ui.label(tr("Format"));
                for f in FileFormat::ALL {
                    ui.selectable_value(format, f, crate::i18n::tr_or(f.label()));
                }
            });
            if *format == FileFormat::Csv {
                ui.checkbox(detect, tr("Recognise numbers, true/false and Extended JSON in the fields"));
            }
            ui.label(tr("When a document with the same _id exists"));
            ui.radio_value(duplicates, OnDuplicate::Stop, tr("Stop"));
            ui.radio_value(duplicates, OnDuplicate::Skip, tr("Keep the existing one"));
            ui.radio_value(duplicates, OnDuplicate::Replace, tr("Replace it"));
            buttons(ui, tr("Import"), true)
        }
        Dialog::Restore { database, path, collections, replace } => {
            ui.heading(tr("Restore from a backup"));
            ui.label(path.display().to_string());
            field(ui, tr("Into database"), database);
            egui::ScrollArea::vertical().max_height(240.0).show(ui, |ui| {
                for (name, on) in collections.iter_mut() {
                    ui.checkbox(on, name.as_str());
                }
            });
            ui.checkbox(replace, tr("Drop collections that exist and restore them"));
            buttons(ui, tr("Restore"), !database.trim().is_empty() && collections.iter().any(|c| c.1))
        }
    }
}
