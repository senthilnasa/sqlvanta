//! One Redis key: its value in the viewer of its type, editable.

use crate::i18n::{mark, tr};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use egui::RichText;
use sqlvanta_core::db::{Cell, ColumnMeta, ResultSet};
use sqlvanta_core::kv::commands::{quoted, split};
use sqlvanta_core::kv::keys::{Content, Edit, KeyInfo, KeyType, Position};

use super::{buttons, confirm, error_label, redis_task, show_bytes, size_text, Ask};
use crate::icons::{self, Icon};
use crate::runtime::Task;
use crate::tabs::{AppCtx, Cmd, ServerHandle, TabStatus, TabView};
use crate::theme;
use crate::widgets::grid::{self, GridAction, GridEdits, GridOptions, GridState};

/// The key a viewer shows: database and name.
pub type Target = Rc<RefCell<Option<(u32, Vec<u8>)>>>;

/// Elements read per page of a collection.
const PAGE: u64 = 500;

/// Bytes being typed: as text, or escaped (`"a\xff"`) when they are not text.
#[derive(Default, Clone)]
struct Input {
    text: String,
    escaped: bool,
}

impl Input {
    fn of(bytes: &[u8]) -> Self {
        match std::str::from_utf8(bytes) {
            Ok(s) if !s.chars().any(|c| c.is_control() && !matches!(c, '\n' | '\t' | '\r')) => Self { text: s.to_string(), escaped: false },
            _ => Self { text: quoted(bytes), escaped: true },
        }
    }

    fn bytes(&self) -> Result<Vec<u8>, String> {
        if !self.escaped {
            return Ok(self.text.clone().into_bytes());
        }
        match split(&self.text).map_err(|e| e.to_string())?.as_slice() {
            [one] => Ok(one.clone()),
            _ => Err(tr("Write one quoted value, like \"a\\xff\"").into()),
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, label: &str, lines: usize) {
        ui.horizontal(|ui| {
            ui.label(label);
            if ui.checkbox(&mut self.escaped, tr("escaped")).on_hover_text(tr("Write bytes as \"a\\x00\\n\"")).changed() {
                let now = if self.escaped {
                    quoted(self.text.as_bytes())
                } else {
                    Input { text: self.text.clone(), escaped: true }
                        .bytes()
                        .ok()
                        .and_then(|b| String::from_utf8(b).ok())
                        .unwrap_or_else(|| self.text.clone())
                };
                self.text = now;
            }
        });
        ui.add(egui::TextEdit::multiline(&mut self.text).desired_rows(lines).desired_width(f32::INFINITY).code_editor());
    }
}

#[derive(Default, Clone, Copy, PartialEq)]
enum Shape {
    #[default]
    Text,
    Json,
    Hex,
}

/// The form adding or changing one element.
struct Form {
    /// The position of the changed element; `None` adds one.
    at: Option<usize>,
    field: Input,
    value: Input,
    front: bool,
    error: String,
}

enum Op {
    Delete,
    Remove(Vec<Edit>),
}

#[derive(Default)]
struct Loaded {
    info: Option<KeyInfo>,
    content: Option<Content>,
}

type Loading<T> = Task<Result<T, String>>;

pub struct KeyTab {
    server: ServerHandle,
    target: Target,
    pinned: bool,
    shown: Option<(u32, Vec<u8>)>,
    load: Loading<Loaded>,
    loaded: Loaded,
    position: Position,
    /// Stream pages already passed, to go back.
    earlier: Vec<String>,
    all: bool,
    error: String,
    // String value
    text: Input,
    original: Input,
    shape: Shape,
    // Collections
    table: Option<Arc<ResultSet>>,
    grid: GridState,
    form: Option<Form>,
    ttl: String,
    ask: Option<Ask<Op>>,
    change: Loading<String>,
}

fn column(name: &str) -> ColumnMeta {
    ColumnMeta {
        name: name.into(),
        org_name: name.into(),
        table: String::new(),
        org_table: String::new(),
        schema: String::new(),
        type_name: String::new(),
        numeric: false,
        binary: false,
        primary_key: false,
        not_null: true,
        auto_increment: false,
        unsigned: false,
    }
}

fn table(content: &Content) -> Option<ResultSet> {
    let text = |b: &[u8]| Cell::Text(show_bytes(b));
    let (names, rows): (&[&str], Vec<Vec<Cell>>) = match content {
        Content::Hash { fields, .. } => (&[tr("Field"), tr("Value")], fields.iter().map(|(f, v)| vec![text(f), text(v)]).collect()),
        Content::List { items, start, .. } => {
            let rows = items.iter().enumerate().map(|(i, v)| vec![Cell::Int((*start + i as u64) as i64), text(v)]).collect();
            (&[tr("Index"), tr("Value")], rows)
        }
        Content::Set { members, .. } => (&[tr("Member")], members.iter().map(|m| vec![text(m)]).collect()),
        Content::ZSet { members, .. } => {
            (&[tr("Member"), tr("Score")], members.iter().map(|(m, s)| vec![text(m), Cell::Double(*s)]).collect())
        }
        Content::Stream { entries, .. } => {
            let line = |f: &[(Vec<u8>, Vec<u8>)]| {
                f.iter().map(|(k, v)| format!("{}: {}", show_bytes(k), show_bytes(v))).collect::<Vec<_>>().join(", ")
            };
            (&["ID", tr("Fields")], entries.iter().map(|e| vec![Cell::Text(e.id.clone()), Cell::Text(line(&e.fields))]).collect())
        }
        _ => return None,
    };
    let total_rows = rows.len() as u64;
    Some(ResultSet { columns: names.iter().map(|n| column(n)).collect(), rows, truncated: false, total_rows })
}

/// Lines of `field value`, quoted like console arguments.
/// Field and value pairs of a stream entry.
type Fields = Vec<(Vec<u8>, Vec<u8>)>;

fn stream_fields(text: &str) -> Result<Fields, String> {
    let mut out = Vec::new();
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        match split(line).map_err(|e| e.to_string())?.as_slice() {
            [f, v] => out.push((f.clone(), v.clone())),
            _ => return Err(tr!("Each line is a field and a value: {line}", line = line)),
        }
    }
    Ok(out)
}

impl KeyTab {
    pub fn new(server: ServerHandle, target: Target, pinned: bool) -> Self {
        Self {
            server,
            target,
            pinned,
            shown: None,
            load: Task::idle(),
            loaded: Loaded::default(),
            position: Position::default(),
            earlier: Vec::new(),
            all: false,
            error: String::new(),
            text: Input::default(),
            original: Input::default(),
            shape: Shape::Text,
            table: None,
            grid: GridState::default(),
            form: None,
            ttl: String::new(),
            ask: None,
            change: Task::idle(),
        }
    }

    fn writable(&self) -> bool {
        !self.server.session.profile().read_only
    }

    fn reload(&mut self, egui: &egui::Context) {
        let Some((db, key)) = self.shown.clone() else { return };
        let (from, all) = (self.position.clone(), self.all);
        self.load = redis_task!(egui, self.server.session, |r| async {
            let Some(info) = r.key_info(db, &key).await? else { return Ok::<_, sqlvanta_core::Error>(Loaded::default()) };
            let content = r.read(db, &key, info.kind, &from, PAGE, all).await?;
            Ok(Loaded { info: Some(info), content: Some(content) })
        });
    }

    fn poll(&mut self, ctx: &mut AppCtx, egui: &egui::Context) {
        let target = self.target.borrow().clone();
        if target != self.shown {
            self.shown = target;
            self.position = Position::default();
            self.earlier.clear();
            self.all = false;
            self.loaded = Loaded::default();
            self.form = None;
            self.error.clear();
            self.reload(egui);
        }
        if let Some(r) = self.load.take() {
            match r {
                Ok(l) => {
                    self.table = l.content.as_ref().and_then(table).map(Arc::new);
                    self.grid = GridState::for_documents();
                    if let Some(Content::String { value, .. }) = &l.content {
                        self.text = Input::of(value);
                        self.original = self.text.clone();
                        self.shape = if self.text.escaped { Shape::Hex } else { Shape::Text };
                    }
                    self.loaded = l;
                }
                Err(e) => self.error = e,
            }
        }
        if let Some(r) = self.change.take() {
            match r {
                Ok(m) => {
                    // The browser lists the key's name and time to live.
                    if m != "Saved" && m != "Removed" {
                        ctx.push(crate::tabs::Action::Refresh { server: self.server.id, database: None });
                    }
                    ctx.toasts.success(crate::i18n::tr_or(&m).to_string());
                }
                Err(e) => ctx.toasts.error(e),
            }
            self.reload(egui);
        }
    }

    fn edit(&mut self, egui: &egui::Context, edits: Vec<Edit>, done: &str) {
        let Some((db, key)) = self.shown.clone() else { return };
        let done = done.to_string();
        self.change = redis_task!(egui, self.server.session, |r| async {
            for e in &edits {
                r.edit(db, &key, e).await?;
            }
            Ok::<_, sqlvanta_core::Error>(done)
        });
    }

    fn string_dirty(&self) -> bool {
        self.text.text != self.original.text
    }

    fn save_string(&mut self, egui: &egui::Context) {
        if !self.writable() || matches!(self.loaded.content, Some(Content::String { truncated: true, .. })) {
            return;
        }
        match self.text.bytes() {
            Ok(b) => {
                self.original = self.text.clone();
                self.edit(egui, vec![Edit::SetString(b)], mark("Saved"));
            }
            Err(e) => self.error = e,
        }
    }

    fn string_ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        let egui = ui.ctx().clone();
        let Some(Content::String { value, length, truncated }) = self.loaded.content.clone() else { return };
        ui.horizontal(|ui| {
            for (s, l) in [(Shape::Text, tr("Text")), (Shape::Json, "JSON"), (Shape::Hex, tr("Hex"))] {
                ui.selectable_value(&mut self.shape, s, l);
            }
            ui.separator();
            ui.label(tr!("{length} bytes", length = length));
            if truncated {
                ui.label(RichText::new(tr("only the first part is shown")).color(theme::warning()));
                if ui.button(tr("Load all")).clicked() {
                    self.all = true;
                    self.reload(&egui);
                }
            }
            let can = self.writable() && !truncated && self.string_dirty() && self.shape == Shape::Text;
            if ui.add_enabled(can, egui::Button::new(tr("Save"))).on_hover_text(crate::icons::keys("Ctrl+S")).clicked() {
                self.save_string(&egui);
            }
        });
        let font = theme::font(theme::Area::Editor, ctx.settings.font_size);
        egui::ScrollArea::both().auto_shrink([false, false]).show(ui, |ui| match self.shape {
            Shape::Text => {
                ui.add_enabled_ui(self.writable() && !truncated, |ui| self.text.ui(ui, tr("Value"), 20));
            }
            Shape::Json => {
                let pretty = std::str::from_utf8(&value)
                    .ok()
                    .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
                    .and_then(|v| serde_json::to_string_pretty(&v).ok());
                match pretty {
                    Some(p) => {
                        let mut shown = p.as_str();
                        ui.add(egui::TextEdit::multiline(&mut shown).font(font).desired_width(f32::INFINITY));
                    }
                    None => {
                        ui.label(tr("The value is not JSON."));
                    }
                }
            }
            Shape::Hex => {
                let dump = hex_dump(&value[..value.len().min(64 * 1024)]);
                let mut shown = dump.as_str();
                // A dump line has 76 characters.
                let width = (ui.fonts_mut(|f| f.glyph_width(&font, '0')) * 77.0).max(ui.available_width() - 8.0);
                // Wrapped lines would break the columns; the area around scrolls sideways.
                let mut no_wrap = |ui: &egui::Ui, text: &dyn egui::TextBuffer, _: f32| {
                    let job =
                        egui::text::LayoutJob::simple(text.as_str().to_owned(), font.clone(), ui.visuals().text_color(), f32::INFINITY);
                    ui.fonts_mut(|f| f.layout_job(job))
                };
                ui.add(egui::TextEdit::multiline(&mut shown).layouter(&mut no_wrap).clip_text(false).desired_width(width));
            }
        });
    }

    /// The form for the element in row `at`, or for a new one.
    fn open_form(&mut self, at: Option<usize>) {
        let (mut field, mut value) = (Input::default(), Input::default());
        match (&self.loaded.content, at) {
            (Some(Content::Hash { fields, .. }), Some(i)) => {
                if let Some((f, v)) = fields.get(i) {
                    (field, value) = (Input::of(f), Input::of(v));
                }
            }
            (Some(Content::List { items, .. }), Some(i)) => value = items.get(i).map(|v| Input::of(v)).unwrap_or_default(),
            (Some(Content::Set { members, .. }), Some(i)) => value = members.get(i).map(|v| Input::of(v)).unwrap_or_default(),
            (Some(Content::ZSet { members, .. }), Some(i)) => {
                if let Some((m, s)) = members.get(i) {
                    (field, value) = (Input { text: s.to_string(), escaped: false }, Input::of(m));
                }
            }
            (Some(Content::ZSet { .. }), None) => field.text = "0".into(),
            (Some(Content::Stream { .. }), None) => field.text = "*".into(),
            // Stream entries cannot be changed.
            (Some(Content::Stream { .. }), Some(_)) => return,
            _ => {}
        }
        self.form = Some(Form { at, field, value, front: false, error: String::new() });
    }

    /// The change the form describes.
    fn form_edit(&self, f: &Form) -> Result<Edit, String> {
        Ok(match (&self.loaded.content, f.at) {
            (Some(Content::Hash { fields, .. }), at) => Edit::SetField {
                old_field: at.and_then(|i| fields.get(i)).map(|x| x.0.clone()),
                field: f.field.bytes()?,
                value: f.value.bytes()?,
            },
            (Some(Content::List { items, start, .. }), Some(i)) => {
                Edit::SetItem { index: *start + i as u64, old: items.get(i).cloned().unwrap_or_default(), value: f.value.bytes()? }
            }
            (Some(Content::List { .. }), None) => Edit::PushItem { value: f.value.bytes()?, front: f.front },
            (Some(Content::Set { members, .. }), at) => {
                Edit::SetMember { old: at.and_then(|i| members.get(i)).cloned(), member: f.value.bytes()? }
            }
            (Some(Content::ZSet { members, .. }), at) => Edit::SetScored {
                old: at.and_then(|i| members.get(i)).map(|x| x.0.clone()),
                member: f.value.bytes()?,
                score: f.field.text.trim().parse().map_err(|_| tr("The score must be a number, inf or -inf").to_string())?,
            },
            (Some(Content::Stream { .. }), _) => Edit::AddEntry { id: f.field.text.clone(), fields: stream_fields(&f.value.text)? },
            _ => return Err(tr("Nothing to change").into()),
        })
    }

    fn form_window(&mut self, egui: &egui::Context) {
        let Some(mut f) = self.form.take() else { return };
        let kind = self.loaded.info.as_ref().map(|i| i.kind).unwrap_or_default();
        let mut answer = None;
        egui::Modal::new(egui::Id::unique(("redis-element", self.server.id))).show(egui, |ui| {
            ui.set_width((egui.content_rect().width() * 0.45).clamp(360.0, 720.0));
            ui.heading(if f.at.is_some() { tr("Edit element") } else { tr("Add element") });
            match kind {
                KeyType::Hash => f.field.ui(ui, tr("Field"), 1),
                KeyType::ZSet => {
                    ui.label(tr("Score"));
                    ui.text_edit_singleline(&mut f.field.text);
                }
                KeyType::Stream => {
                    ui.label(tr("ID (* = the server picks it)"));
                    ui.text_edit_singleline(&mut f.field.text);
                }
                _ => {}
            }
            if kind == KeyType::Stream {
                ui.label(tr("One field and value per line; quote those with spaces"));
                ui.add(egui::TextEdit::multiline(&mut f.value.text).desired_rows(5).desired_width(f32::INFINITY).code_editor());
            } else {
                let label = if matches!(kind, KeyType::Set | KeyType::ZSet) { tr("Member") } else { tr("Value") };
                f.value.ui(ui, label, 8);
            }
            if kind == KeyType::List && f.at.is_none() {
                ui.checkbox(&mut f.front, tr("Put it at the front"));
            }
            error_label(ui, &f.error);
            answer = buttons(ui, tr("Save"), true);
        });
        match answer {
            None => self.form = Some(f),
            Some(false) => {}
            Some(true) => match self.form_edit(&f) {
                Ok(e) => self.edit(egui, vec![e], mark("Saved")),
                Err(e) => {
                    f.error = e;
                    self.form = Some(f);
                }
            },
        }
    }

    fn chosen(&self) -> Vec<usize> {
        let n = self.table.as_ref().map_or(0, |t| t.rows.len());
        self.grid.chosen_rows(n)
    }

    /// Ask, then remove the selected elements.
    fn remove_chosen(&mut self) {
        let chosen = self.chosen();
        if chosen.is_empty() || !self.writable() {
            return;
        }
        let edits = match &self.loaded.content {
            Some(Content::Hash { fields, .. }) => {
                vec![Edit::RemoveFields(chosen.iter().filter_map(|i| fields.get(*i)).map(|f| f.0.clone()).collect())]
            }
            Some(Content::Set { members, .. }) => {
                vec![Edit::RemoveMembers(chosen.iter().filter_map(|i| members.get(*i)).cloned().collect())]
            }
            Some(Content::ZSet { members, .. }) => {
                vec![Edit::RemoveScored(chosen.iter().filter_map(|i| members.get(*i)).map(|m| m.0.clone()).collect())]
            }
            Some(Content::Stream { entries, .. }) => {
                vec![Edit::RemoveEntries(chosen.iter().filter_map(|i| entries.get(*i)).map(|e| e.id.clone()).collect())]
            }
            // From the back, so that the positions before stay.
            Some(Content::List { items, start, .. }) => chosen
                .iter()
                .rev()
                .filter_map(|i| items.get(*i).map(|v| Edit::RemoveItem { index: *start + *i as u64, old: v.clone() }))
                .collect(),
            _ => return,
        };
        let message =
            trn!("Remove {count} element from the key?", "Remove {count} elements from the key?", chosen.len(), count = chosen.len());
        self.ask = Some(Ask::new(tr("Remove elements"), message, tr("Remove"), Op::Remove(edits)));
    }

    fn collection_ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        let egui = ui.ctx().clone();
        let Some(rs) = self.table.clone() else { return };
        let (length, next, previous) = match &self.loaded.content {
            Some(Content::Hash { length, cursor, .. } | Content::Set { length, cursor, .. }) => {
                (*length, (*cursor != 0).then(|| Position { at: *cursor, ..self.position.clone() }), self.position.at != 0)
            }
            Some(Content::List { length, start, .. } | Content::ZSet { length, start, .. }) => {
                let end = *start + rs.rows.len() as u64;
                (*length, (end < *length).then(|| Position { at: end, ..Default::default() }), *start > 0)
            }
            Some(Content::Stream { length, more, entries }) => {
                let after = entries.last().map(|e| e.id.clone()).unwrap_or_default();
                (*length, more.then(|| Position { after, ..Default::default() }), !self.position.after.is_empty())
            }
            _ => return,
        };
        let kind = self.loaded.info.as_ref().map(|i| i.kind).unwrap_or_default();
        let chosen = self.chosen();
        let writable = self.writable();
        ui.horizontal(|ui| {
            let tool = |ui: &mut egui::Ui, icon, enabled, tip| icons::button(ui, icon, 16.0, enabled, false, tip).clicked();
            if tool(ui, Icon::RowAdd, writable, tr("Add an element")) {
                self.open_form(None);
            }
            if kind != KeyType::Stream && tool(ui, Icon::TableEdit, writable && chosen.len() == 1, tr("Edit the element (double-click)")) {
                self.open_form(Some(chosen[0]));
            }
            if tool(ui, Icon::Trash, writable && !chosen.is_empty(), tr("Remove the selected elements")) {
                self.remove_chosen();
            }
            ui.separator();
            if matches!(kind, KeyType::Hash | KeyType::Set) {
                let r = ui.add(egui::TextEdit::singleline(&mut self.position.pattern).hint_text(tr("Match pattern")).desired_width(160.0));
                if r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    self.position.at = 0;
                    self.reload(&egui);
                }
            }
            if ui.add_enabled(previous, egui::Button::new("⏮")).on_hover_text(tr("First page")).clicked() {
                self.position = Position { pattern: self.position.pattern.clone(), ..Default::default() };
                self.reload(&egui);
            }
            if ui.add_enabled(next.is_some(), egui::Button::new("▶")).on_hover_text(tr("Next page")).clicked() {
                self.position = next.clone().unwrap_or_default();
                self.reload(&egui);
            }
            ui.label(tr!("{count} of {length} elements", count = rs.rows.len(), length = length));
        });
        let filtered = !self.grid.client_filters.is_empty();
        let opts = GridOptions {
            editable: &[],
            font_size: ctx.settings.font_size,
            server_sort: None,
            filtered,
            table: None,
            session: None,
            width_keys: &[],
        };
        let mut edits = GridEdits::default();
        let inside = ui.available_rect_before_wrap();
        let id = egui::Id::unique(("redis-grid", self.server.id, &self.shown, self.pinned));
        let r = grid::result_grid(ui, id, &rs, &mut self.grid, &mut edits, &opts);
        grid::overlays(ui, &rs, &mut self.grid, &mut edits, &opts);
        if let Some((c, _)) = r.sort_clicked {
            self.grid.client_sort = match self.grid.client_sort.first() {
                Some((k, false)) if *k == c => vec![(c, true)],
                Some((k, true)) if *k == c => Vec::new(),
                _ => vec![(c, false)],
            };
        }
        match r.action {
            Some(GridAction::Unsort) => self.grid.client_sort.clear(),
            Some(GridAction::Filter(f)) => self.grid.client_filters.push(f),
            Some(GridAction::ResetFilter) => self.grid.client_filters.clear(),
            Some(GridAction::Export | GridAction::CopyDialog { .. }) => {
                ui.ctx().copy_text(grid::rows_to_tsv(&rs, self.grid.order(), true));
            }
            _ => {}
        }
        let double = ui.input(|i| {
            i.pointer.button_double_clicked(egui::PointerButton::Primary) && i.pointer.interact_pos().is_some_and(|p| inside.contains(p))
        });
        if let Some((row, _)) = self.grid.selected.filter(|_| double && writable) {
            self.open_form(Some(row));
        }
    }

    fn header_ui(&mut self, ui: &mut egui::Ui) {
        let egui = ui.ctx().clone();
        let Some((db, key)) = self.shown.clone() else { return };
        let info = self.loaded.info.clone();
        ui.horizontal_wrapped(|ui| {
            icons::show(ui, Icon::Key, 15.0);
            ui.label(RichText::new(show_bytes(&key)).strong());
            ui.label(RichText::new(format!("db{db}")).color(theme::muted(ui)));
            if let Some(i) = &info {
                ui.label(RichText::new(i.kind.name()).color(theme::ACCENT));
                ui.label(match i.ttl {
                    Some(t) => tr!("expires in {t} s", t = t),
                    None => tr("no expiry").into(),
                });
                if let Some(m) = i.memory {
                    ui.label(size_text(m));
                }
            }
            if icons::button(ui, Icon::Refresh, 14.0, true, false, tr("Reload")).clicked() {
                self.reload(&egui);
            }
            let writable = self.writable() && info.is_some();
            ui.add_enabled_ui(writable, |ui| {
                ui.add(egui::TextEdit::singleline(&mut self.ttl).hint_text(tr("seconds")).desired_width(90.0));
                let seconds = self.ttl.trim().parse::<u64>().ok().filter(|n| *n > 0);
                let persist = self.ttl.trim().is_empty();
                let label = if persist { tr("Remove expiry") } else { tr("Set expiry") };
                let expires = info.as_ref().is_some_and(|i| i.ttl.is_some());
                if ui.add_enabled((persist && expires) || seconds.is_some(), egui::Button::new(label)).clicked() {
                    let key = key.clone();
                    self.change = redis_task!(&egui, self.server.session, |r| async {
                        r.set_ttl(db, &key, seconds).await.map(|()| tr("Expiry changed").to_string())
                    });
                    self.ttl.clear();
                }
                if ui.button(RichText::new(tr("Delete key")).color(theme::danger())).clicked() {
                    let message = tr!("Delete the key “{key}” of database {db}? This cannot be undone.", key = show_bytes(&key), db = db);
                    self.ask = Some(Ask::new(tr("Delete key"), message, tr("Delete"), Op::Delete));
                }
            });
        });
    }
}

fn hex_dump(bytes: &[u8]) -> String {
    let mut out = String::new();
    for (i, row) in bytes.chunks(16).enumerate() {
        let hex: Vec<String> = row.iter().map(|b| format!("{b:02x}")).collect();
        let text: String = row.iter().map(|&b| if (0x20..0x7f).contains(&b) { b as char } else { '.' }).collect();
        out.push_str(&format!("{:08x}  {:<47}  {text}\n", i * 16, hex.join(" ")));
    }
    out
}

impl TabView for KeyTab {
    fn title(&self) -> String {
        let name = self.target.borrow().as_ref().map(|k| show_bytes(&k.1)).unwrap_or_else(|| tr("Key").into());
        let short: String = name.chars().take(28).collect();
        if self.string_dirty() {
            format!("{short} •")
        } else {
            short
        }
    }

    fn icon(&self) -> Icon {
        Icon::Key
    }

    fn server(&self) -> Option<uuid::Uuid> {
        Some(self.server.id)
    }

    fn key(&self) -> Option<String> {
        if self.pinned {
            self.target.borrow().as_ref().map(|k| format!("redis-key:{}:{:?}", k.0, k.1))
        } else {
            Some("redis-viewer".into())
        }
    }

    fn dirty(&self) -> bool {
        self.string_dirty()
    }

    fn status(&self) -> TabStatus {
        TabStatus { rows: self.table.as_ref().map(|t| t.rows.len() as u64), ..Default::default() }
    }

    fn command(&mut self, cmd: &Cmd, _ctx: &mut AppCtx, egui: &egui::Context) -> bool {
        match cmd {
            Cmd::Save => self.save_string(egui),
            Cmd::RefreshData => self.reload(egui),
            _ => return false,
        }
        true
    }

    fn ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        let egui = ui.ctx().clone();
        self.poll(ctx, &egui);
        if self.shown.is_none() {
            ui.label(tr("Pick a key in the browser."));
            return;
        }
        self.header_ui(ui);
        error_label(ui, &self.error);
        ui.separator();
        match &self.loaded.content {
            None if self.load.is_running() => {
                ui.spinner();
            }
            None => {
                ui.label(tr("This key does not exist (any more)."));
            }
            Some(Content::String { .. }) => self.string_ui(ui, ctx),
            Some(Content::Other) => {
                ui.label(tr("Values of this type cannot be shown. Use the console with the commands of its module."));
            }
            Some(_) => self.collection_ui(ui, ctx),
        }
        self.form_window(&egui);
        let id = egui::Id::unique(("redis-key-ask", self.server.id, self.pinned));
        if let Some(op) = confirm(&egui, id, &mut self.ask) {
            match op {
                Op::Remove(edits) => self.edit(&egui, edits, mark("Removed")),
                Op::Delete => {
                    if let Some((db, key)) = self.shown.clone() {
                        self.original = self.text.clone();
                        self.change = redis_task!(&egui, self.server.session, |r| async {
                            r.delete(db, std::slice::from_ref(&key)).await.map(|_| tr("Key deleted").to_string())
                        });
                    }
                }
            }
        }
    }
}
