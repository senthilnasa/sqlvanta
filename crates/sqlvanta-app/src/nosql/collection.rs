//! A collection: its documents, indexes, schema and validation rules.

use crate::i18n::tr;
use egui::{Key, Modifiers, RichText};
use sqlvanta_core::mongo::data::{FindSpec, Saved, Schema};
use sqlvanta_core::mongo::{json, Bson, Document};

use super::view::{DocAction, DocsView};
use super::{buttons, confirm, error_label, mongo_task, Ask};
use crate::icons::{self, Icon};
use crate::runtime::Task;
use crate::tabs::{AppCtx, Cmd, ServerHandle, TabStatus, TabView};
use crate::theme;
use crate::widgets::editor::{self, Completions, EditorState};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Documents,
    Indexes,
    Schema,
    Validation,
}

type Loading<T> = Task<Result<T, String>>;

struct Found {
    documents: Vec<Document>,
    took: std::time::Duration,
}

/// The document editor window.
struct Editing {
    /// The document being replaced; `None` inserts.
    original: Option<Document>,
    text: String,
    editor: EditorState,
    error: String,
    /// What is on the server now, when it differs from `original`.
    conflict: Option<Box<Document>>,
    saving: Loading<Saved>,
}

impl Editing {
    fn new(original: Option<Document>, text: String) -> Self {
        let editor = EditorState::for_script();
        Self { original, text, editor, error: String::new(), conflict: None, saving: Task::idle() }
    }
}

#[derive(Default)]
struct IndexForm {
    keys: String,
    name: String,
    unique: bool,
    sparse: bool,
    ttl: String,
    partial: String,
    error: String,
}

enum Op {
    Delete(Vec<Document>),
    DropIndex(String),
}

pub struct CollectionTab {
    server: ServerHandle,
    database: String,
    name: String,
    view: bool,
    page: Page,
    // Documents
    filter: String,
    projection: String,
    sort: String,
    limit: i64,
    skip: u64,
    /// The query in force; paging keeps it.
    spec: FindSpec,
    find: Loading<Found>,
    count: Loading<(u64, bool)>,
    total: Option<(u64, bool)>,
    docs: DocsView,
    took: Option<std::time::Duration>,
    error: String,
    started: bool,
    tag: String,
    fetch: Task<Result<(Document, bool), String>>,
    editing: Option<Editing>,
    ask: Option<Ask<Op>>,
    change: Loading<String>,
    // Other pages
    indexes: Loading<Vec<Document>>,
    index_list: Option<Vec<Document>>,
    form: IndexForm,
    sample: u64,
    analysis: Loading<Schema>,
    schema: Option<Schema>,
    rules: Loading<Document>,
    validator: String,
    validator_editor: EditorState,
    level: String,
    action: String,
    rules_loaded: bool,
}

impl CollectionTab {
    pub fn new(server: ServerHandle, database: String, name: String, view: bool, page: Page) -> Self {
        Self {
            server,
            database,
            name,
            view,
            page,
            filter: String::new(),
            projection: String::new(),
            sort: String::new(),
            limit: 100,
            skip: 0,
            spec: FindSpec::default(),
            find: Task::idle(),
            count: Task::idle(),
            total: None,
            docs: DocsView::default(),
            took: None,
            error: String::new(),
            started: false,
            tag: format!("sqlvanta-{}", uuid::Uuid::new_v4()),
            fetch: Task::idle(),
            editing: None,
            ask: None,
            change: Task::idle(),
            indexes: Task::idle(),
            index_list: None,
            form: IndexForm::default(),
            sample: 1000,
            analysis: Task::idle(),
            schema: None,
            rules: Task::idle(),
            validator: String::new(),
            validator_editor: EditorState::for_script(),
            level: "strict".into(),
            action: "error".into(),
            rules_loaded: false,
        }
    }

    fn writable(&self) -> bool {
        !self.view && !self.server.session.profile().read_only
    }

    /// Read the three query boxes; false when one is not valid.
    fn read_boxes(&mut self) -> bool {
        let read = |label: &str, text: &str| json::parse_document(text).map_err(|e| format!("{label}: {e}"));
        let spec = (|| {
            Ok::<_, String>(FindSpec {
                filter: read(tr("Filter"), &self.filter)?,
                projection: read(tr("Projection"), &self.projection)?,
                sort: read(tr("Sort"), &self.sort)?,
                skip: 0,
                limit: self.limit.max(1) as u64,
            })
        })();
        match spec {
            Ok(s) => {
                self.spec = s;
                self.error.clear();
                true
            }
            Err(e) => {
                self.error = e;
                false
            }
        }
    }

    /// Run the query again from the boxes, at the first page.
    fn search(&mut self, egui: &egui::Context) {
        if self.read_boxes() {
            self.skip = 0;
            self.total = None;
            self.load(egui);
            self.load_count(egui);
        }
    }

    fn load_count(&mut self, egui: &egui::Context) {
        let (d, c, f) = (self.database.clone(), self.name.clone(), self.spec.filter.clone());
        self.count = mongo_task!(egui, self.server.session, |m| m.count(&d, &c, &f));
    }

    fn load(&mut self, egui: &egui::Context) {
        let mut spec = self.spec.clone();
        spec.skip = self.skip;
        let (d, c, tag) = (self.database.clone(), self.name.clone(), self.tag.clone());
        self.error.clear();
        self.find = mongo_task!(egui, self.server.session, |m| async {
            m.find(&d, &c, &spec, &tag).await.map(|r| Found { documents: r.documents, took: r.duration })
        });
    }

    fn cancel(&mut self, egui: &egui::Context) {
        if self.find.is_running() {
            let tag = self.tag.clone();
            let _ = mongo_task!(egui, self.server.session, |m| m.cancel(&tag));
        }
    }

    /// Open the editor on the document as the server has it now.
    fn edit(&mut self, egui: &egui::Context, i: usize, duplicate: bool) {
        let Some(shown) = self.docs.documents.get(i) else { return };
        let Some(id) = shown.get("_id").cloned() else {
            self.error = tr("This document has no _id (the projection left it out), so it cannot be edited.").into();
            return;
        };
        let (d, c) = (self.database.clone(), self.name.clone());
        self.fetch = mongo_task!(egui, self.server.session, |m| async { m.document(&d, &c, &id).await.map(|doc| (doc, duplicate)) });
    }

    fn open_editor(&mut self, mut document: Document, duplicate: bool) {
        if duplicate {
            document.remove("_id");
        }
        let text = json::pretty_document(&document);
        let mut editing = Editing::new((!duplicate).then_some(document.clone()), text);
        if !json::survives(&document) {
            editing.original = None;
            editing.error = tr("This document holds values that cannot be written as text without changing their type; \
                             saving would insert a copy, so editing it here is not offered.")
            .into();
            if !duplicate {
                self.error = editing.error;
                return;
            }
        }
        self.editing = Some(editing);
    }

    fn insert_new(&mut self) {
        self.editing = Some(Editing::new(None, "{\n  \n}".into()));
    }

    /// Delete the selected documents after asking.
    fn delete_selected(&mut self) {
        let chosen: Vec<Document> = self.docs.selected().into_iter().filter_map(|i| self.docs.documents.get(i).cloned()).collect();
        if chosen.is_empty() || !self.writable() {
            return;
        }
        if chosen.iter().any(|d| !d.contains_key("_id")) || !self.spec.projection.is_empty() {
            self.error = tr("Remove the projection first: deleting checks that the whole document is unchanged.").into();
            return;
        }
        let what = match chosen.as_slice() {
            [one] => tr!("the document {id}", id = one.get("_id").map(json::compact).unwrap_or_default()),
            many => trn!("{count} document", "{count} documents", many.len(), count = many.len()),
        };
        let message =
            tr!("Delete {what} from {database}.{name}? This cannot be undone.", what = what, database = self.database, name = self.name);
        self.ask = Some(Ask::new(tr("Delete documents"), message, tr("Delete"), Op::Delete(chosen)));
    }

    fn run_op(&mut self, egui: &egui::Context, op: Op) {
        let (d, c) = (self.database.clone(), self.name.clone());
        match op {
            Op::Delete(documents) => {
                self.change = mongo_task!(egui, self.server.session, |m| async {
                    let (mut done, mut changed) = (0, 0);
                    for original in &documents {
                        match m.delete(&d, &c, original).await? {
                            Saved::Changed(_) => changed += 1,
                            _ => done += 1,
                        }
                    }
                    Ok::<_, sqlvanta_core::Error>(if changed == 0 {
                        trn!("Deleted {n} document", "Deleted {n} documents", done, n = done)
                    } else {
                        tr!(
                            "Deleted {done}; {changed} had changed meanwhile and were kept. Look at them again.",
                            done = done,
                            changed = changed
                        )
                    })
                });
            }
            Op::DropIndex(name) => {
                self.change = mongo_task!(egui, self.server.session, |m| async {
                    m.drop_index(&d, &c, &name).await.map(|()| tr!("Dropped the index {name}", name = name))
                });
            }
        }
    }

    fn poll(&mut self, ctx: &mut AppCtx, egui: &egui::Context) {
        if !self.started {
            self.started = true;
            self.search(egui);
        }
        if let Some(r) = self.find.take() {
            match r {
                Ok(f) => {
                    self.took = Some(f.took);
                    self.docs.set(f.documents);
                }
                Err(e) => {
                    self.docs.set(Vec::new());
                    self.error = e;
                }
            }
        }
        if let Some(Ok(n)) = self.count.take() {
            self.total = Some(n);
        }
        if let Some(r) = self.fetch.take() {
            match r {
                Ok((d, duplicate)) => self.open_editor(d, duplicate),
                Err(e) => self.error = e,
            }
        }
        if let Some(r) = self.change.take() {
            match r {
                Ok(m) => ctx.toasts.success(m),
                Err(e) => ctx.toasts.error(e),
            }
            match self.page {
                Page::Documents => {
                    self.load(egui);
                    self.load_count(egui);
                }
                Page::Indexes => {
                    self.index_list = None;
                    // The browser lists the indexes too.
                    ctx.push(crate::tabs::Action::Refresh { server: self.server.id, database: None });
                }
                _ => {}
            }
        }
        if let Some(r) = self.indexes.take() {
            match r {
                Ok(l) => self.index_list = Some(l),
                Err(e) => {
                    self.index_list = Some(Vec::new());
                    self.form.error = e;
                }
            }
        }
        if let Some(r) = self.analysis.take() {
            match r {
                Ok(s) => self.schema = Some(s),
                Err(e) => ctx.toasts.error(e),
            }
        }
        if let Some(r) = self.rules.take() {
            match r {
                Ok(options) => {
                    let validator = options.get_document("validator").cloned().unwrap_or_default();
                    self.validator = if validator.is_empty() { String::new() } else { json::pretty_document(&validator) };
                    self.level = options.get_str("validationLevel").unwrap_or("strict").to_string();
                    self.action = options.get_str("validationAction").unwrap_or("error").to_string();
                    self.rules_loaded = true;
                }
                Err(e) => ctx.toasts.error(e),
            }
        }
    }

    fn documents_ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        let egui = ui.ctx().clone();
        let mut go = false;
        egui::Grid::new("query-boxes").num_columns(2).spacing([8.0, 3.0]).show(ui, |ui| {
            for (label, text, hint) in [
                (tr("Filter"), &mut self.filter, "{ name: \"Ann\", age: { $gt: 30 } }"),
                (tr("Projection"), &mut self.projection, "{ name: 1, age: 1 }"),
                (tr("Sort"), &mut self.sort, "{ age: -1 }"),
            ] {
                ui.label(label);
                let font = theme::font(theme::Area::Editor, ctx.settings.font_size);
                let r = ui.add(egui::TextEdit::singleline(text).hint_text(hint).font(font).desired_width(f32::INFINITY));
                go |= r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                ui.end_row();
            }
        });
        let running = self.find.is_running();
        let selected = self.docs.selected();
        let writable = self.writable();
        ui.horizontal_wrapped(|ui| {
            if running {
                if ui.button(tr("Stop")).clicked() || ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
                    self.cancel(&egui);
                }
                ui.spinner();
            } else {
                go |= ui.button(tr("Find")).clicked();
            }
            if ui.button(tr("Reset")).clicked() {
                self.filter.clear();
                self.projection.clear();
                self.sort.clear();
                go = true;
            }
            ui.label(tr("Page size"));
            go |= ui.add(egui::DragValue::new(&mut self.limit).range(1..=10_000)).changed() && !ui.input(|i| i.pointer.any_down());
            ui.separator();
            let tool = |ui: &mut egui::Ui, icon, enabled, tip| icons::button(ui, icon, 16.0, enabled, false, tip).clicked();
            if tool(ui, Icon::RowAdd, writable, tr("Insert documents")) {
                self.insert_new();
            }
            if tool(ui, Icon::TableEdit, writable && selected.len() == 1, tr("Edit the document (double-click)")) {
                self.edit(&egui, selected[0], false);
            }
            if tool(ui, Icon::RowCopy, writable && selected.len() == 1, tr("Duplicate the document")) {
                self.edit(&egui, selected[0], true);
            }
            if tool(ui, Icon::Trash, writable && !selected.is_empty(), tr("Delete the selected documents")) {
                self.delete_selected();
            }
            if tool(ui, Icon::Export, !self.docs.documents.is_empty(), tr("Export the shown documents")) {
                self.docs.export(ctx, &self.name);
            }
            if tool(ui, Icon::Refresh, !running, tr("Refresh")) {
                self.load(&egui);
                self.load_count(&egui);
            }
            ui.separator();
            self.docs.switch(ui);
            ui.separator();
            let page = self.spec.limit.max(1);
            let shown = self.docs.documents.len() as u64;
            if ui.add_enabled(self.skip > 0 && !running, egui::Button::new("◀")).on_hover_text(tr("Previous page")).clicked() {
                self.skip = self.skip.saturating_sub(page);
                self.load(&egui);
            }
            let range = if shown == 0 { "0".to_string() } else { format!("{}–{}", self.skip + 1, self.skip + shown) };
            let total = match self.total {
                Some((n, true)) => tr!(" of {n}", n = n),
                Some((n, false)) => tr!(" of about {n}", n = n),
                None => String::new(),
            };
            ui.label(format!("{range}{total}"));
            let more = shown == page && self.total.is_none_or(|t| !t.1 || self.skip + shown < t.0);
            if ui.add_enabled(more && !running, egui::Button::new("▶")).on_hover_text(tr("Next page")).clicked() {
                self.skip += page;
                self.load(&egui);
            }
        });
        if go {
            self.search(&egui);
        }
        error_label(ui, &self.error);
        ui.separator();
        let id = egui::Id::unique(("collection", self.server.id, &self.database, &self.name));
        if let Some(DocAction::Edit(i)) = self.docs.ui(ui, id, ctx) {
            if self.writable() {
                self.edit(&egui, i, false);
            }
        }
    }

    fn editor_window(&mut self, ctx: &mut AppCtx, egui: &egui::Context) {
        let Some(mut e) = self.editing.take() else { return };
        if let Some(r) = e.saving.take() {
            match r {
                Ok(Saved::Done) => {
                    ctx.toasts.success(if e.original.is_some() { tr("Document saved") } else { tr("Inserted") });
                    self.load(egui);
                    self.load_count(egui);
                    return;
                }
                Ok(Saved::Changed(now)) => e.conflict = Some(now),
                Ok(Saved::Gone) => {
                    e.error = tr("The document was deleted meanwhile. Saving now inserts it again.").into();
                    e.original = None;
                }
                Err(m) => e.error = m,
            }
        }
        let (mut save, mut close) = (false, false);
        let (mut reload, mut overwrite) = (false, false);
        let title = if e.original.is_some() { tr("Edit document") } else { tr("Insert documents") };
        let id = egui::Id::unique(("document", self.server.id, &self.database, &self.name));
        egui::Modal::new(id).show(egui, |ui| {
            let size = egui.content_rect().size();
            ui.set_width((size.x * 0.6).clamp(420.0, 900.0));
            ui.heading(format!("{title} — {}.{}", self.database, self.name));
            ui.label(
                RichText::new(tr(
                    "Extended JSON: ObjectId(\"…\"), ISODate(\"…\"), NumberLong(1), NumberDecimal(\"1.5\") keep their types.",
                ))
                .small()
                .color(theme::muted(ui)),
            );
            e.editor.opts = ctx.settings.into();
            egui::Frame::new().fill(ui.visuals().extreme_bg_color).inner_margin(4.0).show(ui, |ui| {
                ui.set_height((size.y * 0.55).max(180.0));
                let mut none = |_: &str, _: usize| Completions::default();
                editor::code_editor(ui, id.with("text"), &mut e.text, &mut e.editor, ctx.settings.font_size, true, ctx.dark, &mut none);
            });
            error_label(ui, &e.error);
            if e.conflict.is_some() {
                ui.label(RichText::new(tr("⚠ Someone else changed this document since you opened it.")).color(theme::warning()));
                ui.horizontal(|ui| {
                    reload = ui.button(tr("Load their version")).on_hover_text(tr("Your changes in the editor are lost")).clicked();
                    overwrite = ui.button(RichText::new(tr("Overwrite with mine")).color(theme::danger())).clicked();
                    close = ui.button(tr("Cancel")).clicked();
                });
            } else {
                match buttons(ui, tr("Save"), !e.saving.is_running()) {
                    Some(true) => save = true,
                    Some(false) => close = true,
                    None => {}
                }
            }
        });
        if reload {
            if let Some(now) = e.conflict.take() {
                e.text = json::pretty_document(&now);
                e.original = Some(*now);
            }
        }
        if overwrite {
            e.original = e.conflict.take().map(|d| *d);
            save = true;
        }
        if close {
            return;
        }
        if save {
            self.save(&mut e, egui);
        }
        self.editing = Some(e);
    }

    fn save(&self, e: &mut Editing, egui: &egui::Context) {
        let documents = match json::parse(&e.text) {
            Ok(Bson::Document(d)) => vec![d],
            Ok(Bson::Array(a)) if e.original.is_none() && a.iter().all(|v| matches!(v, Bson::Document(_))) => {
                a.into_iter().filter_map(|v| v.as_document().cloned()).collect()
            }
            Ok(_) => {
                e.error = tr("Write one document, or when inserting an array of documents.").into();
                return;
            }
            Err(m) => {
                e.error = m.to_string();
                return;
            }
        };
        e.error.clear();
        let (d, c) = (self.database.clone(), self.name.clone());
        e.saving = match e.original.clone() {
            Some(original) => {
                let new = documents.into_iter().next().expect("one");
                mongo_task!(egui, self.server.session, |m| m.replace(&d, &c, &original, new))
            }
            None => mongo_task!(egui, self.server.session, |m| async { m.insert(&d, &c, documents).await.map(|()| Saved::Done) }),
        };
    }

    fn indexes_ui(&mut self, ui: &mut egui::Ui) {
        let egui = ui.ctx().clone();
        if self.index_list.is_none() && !self.indexes.is_running() {
            let (d, c) = (self.database.clone(), self.name.clone());
            self.indexes = mongo_task!(&egui, self.server.session, |m| m.indexes(&d, &c));
        }
        let writable = self.writable();
        let mut drop = None;
        egui::ScrollArea::both().auto_shrink([false, false]).show(ui, |ui| {
            egui::Grid::new("indexes").striped(true).num_columns(4).spacing([18.0, 4.0]).show(ui, |ui| {
                for h in ["", tr("Name"), tr("Keys"), tr("Properties")] {
                    ui.strong(h);
                }
                ui.end_row();
                for i in self.index_list.iter().flatten() {
                    let name = i.get_str("name").unwrap_or_default().to_string();
                    if ui.add_enabled(writable && name != "_id_", egui::Button::new(tr("Drop")).small()).clicked() {
                        drop = Some(name.clone());
                    }
                    ui.label(&name);
                    let keys = i.get_document("key").map(json::compact_document).unwrap_or_default();
                    ui.label(RichText::new(keys).monospace());
                    let rest: Vec<String> = i
                        .iter()
                        .filter(|(k, _)| !matches!(k.as_str(), "v" | "key" | "name" | "ns"))
                        .map(|(k, v)| format!("{k}: {}", json::compact(v)))
                        .collect();
                    ui.label(rest.join(", "));
                    ui.end_row();
                }
            });
            if self.indexes.is_running() {
                ui.spinner();
            }
            ui.add_space(12.0);
            ui.add_enabled_ui(writable, |ui| {
                ui.strong(tr("New index"));
                let f = &mut self.form;
                egui::Grid::new("new-index").num_columns(2).spacing([8.0, 4.0]).show(ui, |ui| {
                    ui.label(tr("Keys"));
                    let hint = tr("{ name: 1, born: -1 }  or  { notes: \"text\" }");
                    ui.add(egui::TextEdit::singleline(&mut f.keys).hint_text(hint).desired_width(420.0));
                    ui.end_row();
                    ui.label(tr("Name"));
                    ui.add(egui::TextEdit::singleline(&mut f.name).hint_text(tr("automatic")).desired_width(420.0));
                    ui.end_row();
                    ui.label(tr("Options"));
                    ui.horizontal(|ui| {
                        ui.checkbox(&mut f.unique, tr("Unique"));
                        ui.checkbox(&mut f.sparse, tr("Sparse"));
                        ui.label(tr("Expire after (seconds)"));
                        ui.add(egui::TextEdit::singleline(&mut f.ttl).desired_width(80.0));
                    });
                    ui.end_row();
                    ui.label(tr("Partial filter"));
                    ui.add(egui::TextEdit::singleline(&mut f.partial).hint_text(tr("{ age: { $gt: 18 } }")).desired_width(420.0));
                    ui.end_row();
                });
                if ui.add_enabled(!f.keys.trim().is_empty() && !self.change.is_running(), egui::Button::new(tr("Create index"))).clicked() {
                    self.create_index(&egui);
                }
            });
            error_label(ui, &self.form.error);
        });
        if let Some(name) = drop {
            let message = tr!("Drop the index “{name}” of {database}.{name2}?", name = name, database = self.database, name2 = self.name);
            self.ask = Some(Ask::new(tr("Drop index"), message, tr("Drop"), Op::DropIndex(name)));
        }
    }

    fn create_index(&mut self, egui: &egui::Context) {
        let f = &mut self.form;
        let options = (|| {
            let keys = json::parse_document(&f.keys).map_err(|e| tr!("Keys: {e}", e = e))?;
            if keys.is_empty() {
                return Err(tr("Name at least one field").to_string());
            }
            let mut o = Document::new();
            if !f.name.trim().is_empty() {
                o.insert("name", f.name.trim());
            }
            if f.unique {
                o.insert("unique", true);
            }
            if f.sparse {
                o.insert("sparse", true);
            }
            if !f.ttl.trim().is_empty() {
                let seconds: i64 = f.ttl.trim().parse().map_err(|_| tr("Expire after: a number of seconds").to_string())?;
                o.insert("expireAfterSeconds", seconds);
            }
            if !f.partial.trim().is_empty() {
                o.insert("partialFilterExpression", json::parse_document(&f.partial).map_err(|e| tr!("Partial filter: {e}", e = e))?);
            }
            Ok((keys, o))
        })();
        match options {
            Ok((keys, options)) => {
                f.error.clear();
                let (d, c) = (self.database.clone(), self.name.clone());
                self.change = mongo_task!(egui, self.server.session, |m| async {
                    m.create_index(&d, &c, keys, options).await.map(|()| tr("Index created").to_string())
                });
            }
            Err(e) => f.error = e,
        }
    }

    fn schema_ui(&mut self, ui: &mut egui::Ui) {
        let egui = ui.ctx().clone();
        ui.horizontal(|ui| {
            ui.label(tr("Sample size"));
            ui.add(egui::DragValue::new(&mut self.sample).range(1..=100_000));
            if ui.add_enabled(!self.analysis.is_running(), egui::Button::new(tr("Analyse"))).clicked()
                || self.schema.is_none() && !self.analysis.is_running()
            {
                self.schema = Some(Schema { sampled: 0, fields: Vec::new() });
                let (d, c, n, tag) = (self.database.clone(), self.name.clone(), self.sample, self.tag.clone());
                self.analysis = mongo_task!(&egui, self.server.session, |m| m.analyze(&d, &c, n, &tag));
            }
            if self.analysis.is_running() {
                ui.spinner();
            }
        });
        let Some(s) = &self.schema else { return };
        ui.label(
            RichText::new(tr!("{sampled} documents sampled, {count} fields", sampled = s.sampled, count = s.fields.len()))
                .color(theme::muted(ui)),
        );
        egui::ScrollArea::both().auto_shrink([false, false]).show(ui, |ui| {
            egui::Grid::new("schema").striped(true).num_columns(4).spacing([18.0, 3.0]).show(ui, |ui| {
                for h in [tr("Field"), tr("In documents"), tr("Types"), tr("Example")] {
                    ui.strong(h);
                }
                ui.end_row();
                for f in &s.fields {
                    ui.label(RichText::new(&f.path).monospace());
                    let share = 100.0 * f.documents as f64 / s.sampled.max(1) as f64;
                    ui.label(format!("{} ({share:.0} %)", f.documents));
                    let types: Vec<String> = f.types.iter().map(|(t, n)| format!("{t} {n}")).collect();
                    let color = if f.types.len() > 1 { theme::warning() } else { ui.visuals().text_color() };
                    ui.label(RichText::new(types.join(", ")).color(color));
                    ui.label(RichText::new(f.example.chars().take(80).collect::<String>()).monospace());
                    ui.end_row();
                }
            });
        });
    }

    fn validation_ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        let egui = ui.ctx().clone();
        if !self.rules_loaded && !self.rules.is_running() {
            let (d, c) = (self.database.clone(), self.name.clone());
            self.rules = mongo_task!(&egui, self.server.session, |m| async {
                m.collections(&d).await.map(|all| all.into_iter().find(|x| x.name == c).map(|x| x.options).unwrap_or_default())
            });
        }
        let writable = self.writable();
        let mut save = false;
        ui.horizontal(|ui| {
            ui.label(tr("Level"));
            egui::ComboBox::from_id_salt("level").selected_text(self.level.clone()).show_ui(ui, |ui| {
                for l in ["off", "moderate", "strict"] {
                    ui.selectable_value(&mut self.level, l.to_string(), l);
                }
            });
            ui.label(tr("On failure"));
            egui::ComboBox::from_id_salt("action").selected_text(self.action.clone()).show_ui(ui, |ui| {
                for a in ["error", "warn"] {
                    ui.selectable_value(&mut self.action, a.to_string(), a);
                }
            });
            save =
                ui.add_enabled(writable && self.rules_loaded && !self.change.is_running(), egui::Button::new(tr("Save rules"))).clicked();
            if ui.button(tr("Reload")).clicked() {
                self.rules_loaded = false;
            }
        });
        ui.label(
            RichText::new(tr("The validator, a query filter or { $jsonSchema: … }. Empty = no validation."))
                .small()
                .color(theme::muted(ui)),
        );
        self.validator_editor.opts = ctx.settings.into();
        let id = egui::Id::unique(("validator", self.server.id, &self.database, &self.name));
        egui::Frame::new().fill(ui.visuals().extreme_bg_color).inner_margin(4.0).show(ui, |ui| {
            ui.set_min_size(ui.available_size());
            let mut none = |_: &str, _: usize| Completions::default();
            let size = ctx.settings.font_size;
            editor::code_editor(ui, id, &mut self.validator, &mut self.validator_editor, size, true, ctx.dark, &mut none);
        });
        if save {
            match json::parse_document(&self.validator) {
                Ok(v) => {
                    let (d, c, level, action) = (self.database.clone(), self.name.clone(), self.level.clone(), self.action.clone());
                    self.change = mongo_task!(&egui, self.server.session, |m| async {
                        m.set_validation(&d, &c, v, &level, &action).await.map(|()| tr("Validation rules saved").to_string())
                    });
                }
                Err(e) => ctx.toasts.error(tr!("Validator: {e}", e = e)),
            }
        }
    }
}

impl TabView for CollectionTab {
    fn running(&self) -> bool {
        self.find.is_running()
    }

    fn title(&self) -> String {
        self.name.clone()
    }

    fn icon(&self) -> Icon {
        if self.view {
            Icon::View
        } else {
            Icon::Table
        }
    }

    fn tip(&self) -> String {
        format!("{}.{}", self.database, self.name)
    }

    fn server(&self) -> Option<uuid::Uuid> {
        Some(self.server.id)
    }

    fn key(&self) -> Option<String> {
        Some(format!("mongo:{}.{}", self.database, self.name))
    }

    fn start(&self) -> (usize, bool) {
        (self.page as usize, false)
    }

    fn show_start(&mut self, start: (usize, bool)) {
        self.page = [Page::Documents, Page::Indexes, Page::Schema, Page::Validation][start.0.min(3)];
    }

    fn status(&self) -> TabStatus {
        TabStatus {
            message: if self.find.is_running() { tr("Running…").into() } else { String::new() },
            exec: self.took,
            total: None,
            rows: (self.page == Page::Documents).then_some(self.docs.documents.len() as u64),
            line_col: None,
        }
    }

    fn busy(&mut self) -> bool {
        self.find.working()
    }

    fn command(&mut self, cmd: &Cmd, ctx: &mut AppCtx, egui: &egui::Context) -> bool {
        match cmd {
            Cmd::RunCurrent | Cmd::RunAll => self.search(egui),
            Cmd::RefreshData => {
                self.index_list = None;
                self.rules_loaded = false;
                self.load(egui);
                self.load_count(egui);
            }
            Cmd::Stop => self.cancel(egui),
            Cmd::ExportResult => self.docs.export(ctx, &self.name),
            Cmd::NextView => self.docs.next_mode(),
            Cmd::ShowChart => self.docs.mode = super::view::Mode::Chart,
            _ => return false,
        }
        true
    }

    fn ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        let egui = ui.ctx().clone();
        self.poll(ctx, &egui);
        ui.horizontal(|ui| {
            ui.label(RichText::new(format!("{}.{}", self.database, self.name)).strong());
            if self.view {
                ui.label(RichText::new(tr("view")).small().color(theme::muted(ui)));
            }
            ui.separator();
            ui.selectable_value(&mut self.page, Page::Documents, tr("Documents"));
            if !self.view {
                ui.selectable_value(&mut self.page, Page::Indexes, tr("Indexes"));
            }
            ui.selectable_value(&mut self.page, Page::Schema, tr("Schema"));
            if !self.view {
                ui.selectable_value(&mut self.page, Page::Validation, tr("Validation"));
            }
        });
        ui.separator();
        match self.page {
            Page::Documents => self.documents_ui(ui, ctx),
            Page::Indexes => self.indexes_ui(ui),
            Page::Schema => self.schema_ui(ui),
            Page::Validation => self.validation_ui(ui, ctx),
        }
        self.editor_window(ctx, &egui);
        let id = egui::Id::unique(("collection-ask", self.server.id, &self.database, &self.name));
        if let Some(op) = confirm(&egui, id, &mut self.ask) {
            self.run_op(&egui, op);
        }
    }
}
