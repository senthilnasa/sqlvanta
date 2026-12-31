//! Virtualized result grid: check boxes, selection, keyboard use, copy and
//! paste, sorting, filtering, cell editors and find, with one context menu for
//! table data and results (also used by the form and text views).

use crate::i18n::tr;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use egui::text::{CCursor, CCursorRange};
use egui::{Key, RichText, Sense};
use egui_extras::{Column, TableBuilder};
use sqlvanta_core::db::data::{Filter, FilterOp};
use sqlvanta_core::db::edit::{EditColumn, EditKind, TableMeta};
use sqlvanta_core::db::meta::ForeignKeyInfo;
use sqlvanta_core::db::value::Expr;
use sqlvanta_core::db::{Cell, ResultSet};
use sqlvanta_core::engine::{Dialect, Session};

use super::blob::{Setup, Viewer, ViewerResult};
use super::cells::{self, Popup, PopupResult};
use super::fk::{Lookup, LookupResult};
use super::prefs;
use crate::icons::{menu_item, Icon};
use crate::theme;

/// Pending edits on a grid backed by a table.
#[derive(Default, Clone)]
pub struct GridEdits {
    /// (row, column) ➡ new value, for existing rows.
    pub changed: HashMap<(usize, usize), Cell>,
    pub deleted: BTreeSet<usize>,
    /// Rows appended by the user (not in the database yet). `None` cells were
    /// not touched and get the column's default.
    pub new_rows: Vec<Vec<Option<Cell>>>,
}

impl GridEdits {
    pub fn is_empty(&self) -> bool {
        self.changed.is_empty() && self.deleted.is_empty() && self.new_rows.is_empty()
    }
    pub fn count(&self) -> usize {
        let rows: BTreeSet<usize> = self.changed.keys().map(|(r, _)| *r).collect();
        rows.len() + self.deleted.len() + self.new_rows.len()
    }
    pub fn clear(&mut self) {
        *self = Self::default();
    }
    /// Does row `r` (`rows` = existing rows) have something to save?
    pub fn touches(&self, r: usize, rows: usize) -> bool {
        match r.checked_sub(rows) {
            Some(i) => self.new_rows.get(i).is_some_and(|row| row.iter().any(Option::is_some)),
            None => self.deleted.contains(&r) || self.changed.keys().any(|k| k.0 == r),
        }
    }
}

struct Editing {
    row: usize,
    col: usize,
    buf: String,
    /// Text when the editor opened: leaving it untouched changes nothing.
    initial: String,
    first: bool,
    /// Started by typing: the cursor goes to the end instead of selecting.
    typed: bool,
}

#[derive(Default)]
pub struct GridState {
    /// Rows are documents: the menu offers nothing that writes or speaks SQL.
    pub document_mode: bool,
    pub selected: Option<(usize, usize)>,
    /// Highlighted rows (click, Shift+click, Ctrl+click, Shift+arrows).
    pub selected_rows: BTreeSet<usize>,
    /// Rows ticked in the check box column; bulk actions use these first.
    pub checked: BTreeSet<usize>,
    /// Where a Shift selection started.
    anchor: Option<usize>,
    editing: Option<Editing>,
    /// In-memory sort of query results: (column, descending), first key first.
    pub client_sort: Vec<(usize, bool)>,
    /// In-memory filters of query results.
    pub client_filters: Vec<Filter>,
    /// Columns not shown.
    pub hidden: BTreeSet<usize>,
    order: Vec<usize>,
    order_key: Option<OrderKey>,
    /// The ENUM / SET list or calendar, the value viewer and the key lookup.
    pub popup: Option<Popup>,
    pub viewer: Option<Viewer>,
    pub lookup: Option<Lookup>,
    /// Screen rectangle of the current cell, where pop-ups open.
    pub cell_rect: Option<egui::Rect>,
    scroll_to: Option<usize>,
    /// Scroll sideways to the current cell.
    reveal: bool,
    /// Size the columns to all of the data once.
    fit: bool,
    widths: BTreeMap<usize, f32>,
    resized: BTreeSet<usize>,
    /// The next paste adds new rows.
    paste_new: bool,
}

type OrderKey = (usize, Vec<(usize, bool)>, Vec<Filter>);

/// Things only the owner of the grid can do.
#[derive(Debug, Clone, PartialEq)]
pub enum GridAction {
    InsertRow,
    Save,
    Discard,
    Unsort,
    /// Replace the filters with this one.
    Filter(Filter),
    CustomFilter(Filter),
    ResetFilter,
    ShowSql,
    Find,
    Export,
    /// Open the copy dialog for the selected rows or all rows.
    CopyDialog {
        selected: bool,
    },
}

/// Things the context menu and the keyboard ask of one cell.
#[derive(Debug, Clone, PartialEq)]
pub enum Local {
    CopyCell,
    CopyRows(bool),
    View,
    /// Double-click: the editor that suits the column.
    Open,
    /// F2 / Enter: edit as text where possible.
    Edit,
    /// A key typed on the cell.
    Type(String),
    Set(Option<Cell>),
    Delete,
    Duplicate,
    Lookup,
    Paste(String),
}

#[derive(Default)]
pub struct GridResponse {
    /// Header clicked: column index and whether to keep the other sort keys.
    pub sort_clicked: Option<(usize, bool)>,
    pub action: Option<GridAction>,
}

/// Table facts for editing: `names[c]` is the table column behind result
/// column `c`.
#[derive(Clone, Copy)]
pub struct TableCtx<'a> {
    pub meta: &'a TableMeta,
    pub names: &'a [Option<String>],
}

pub struct GridOptions<'a> {
    /// Editable columns (empty = read only).
    pub editable: &'a [bool],
    pub font_size: f32,
    /// Sort done by the server; `None` sorts the rows in memory.
    pub server_sort: Option<&'a [(String, bool)]>,
    /// A filter is active (enables "Reset filter").
    pub filtered: bool,
    pub table: Option<TableCtx<'a>>,
    pub session: Option<&'a Arc<Session>>,
    /// Where each column's width is remembered; empty = not remembered.
    pub width_keys: &'a [String],
}

impl<'a> GridOptions<'a> {
    pub fn can_edit(&self, c: usize) -> bool {
        self.editable.get(c).copied().unwrap_or(false)
    }

    pub fn editable_any(&self) -> bool {
        self.editable.iter().any(|e| *e)
    }

    pub fn column(&self, c: usize) -> Option<&'a EditColumn> {
        let t = self.table?;
        t.meta.column(t.names.get(c)?.as_deref()?)
    }

    pub fn foreign_key(&self, c: usize) -> Option<&'a ForeignKeyInfo> {
        let t = self.table?;
        t.meta.foreign_key(t.names.get(c)?.as_deref()?)
    }

    pub fn kind(&self, rs: &ResultSet, c: usize) -> EditKind {
        match self.column(c) {
            Some(col) => col.kind.clone(),
            None if rs.columns[c].binary && rs.columns[c].type_name == "BIT" => EditKind::Bit(1),
            None if rs.columns[c].binary => EditKind::Blob,
            None => EditKind::Text,
        }
    }

    pub fn dialect(&self) -> Dialect {
        self.session.map(|s| s.dialect()).unwrap_or(Dialect::MySql)
    }
}

impl GridState {
    /// The rows an action of a document grid works on: the ticked ones, else
    /// the selected ones, else the row of the current cell. `n` rows exist.
    pub fn chosen_rows(&self, n: usize) -> Vec<usize> {
        let marked = if self.checked.is_empty() { &self.selected_rows } else { &self.checked };
        if marked.is_empty() {
            return self.selected.map(|s| s.0).filter(|r| *r < n).into_iter().collect();
        }
        marked.iter().copied().filter(|r| *r < n).collect()
    }

    /// For a grid of documents or key elements: nothing in it is SQL.
    pub fn for_documents() -> Self {
        Self { document_mode: true, ..Default::default() }
    }

    /// Rows in display order.
    pub fn order(&self) -> &[usize] {
        &self.order
    }

    /// Rows bulk actions apply to: ticked, else highlighted.
    pub fn targets(&self) -> BTreeSet<usize> {
        if self.checked.is_empty() {
            self.selected_rows.clone()
        } else {
            self.checked.clone()
        }
    }

    pub fn stop_editing(&mut self) {
        self.editing = None;
    }

    /// The row to bring into view, once.
    pub fn take_scroll(&mut self) -> Option<usize> {
        self.scroll_to.take()
    }

    pub fn select_row(&mut self, r: usize) {
        let c = self.selected.map(|s| s.1).unwrap_or(0);
        self.select_cell(r, c);
    }

    pub fn select_cell(&mut self, r: usize, c: usize) {
        self.selected = Some((r, c));
        self.selected_rows = [r].into();
        self.anchor = None;
        self.scroll_to = Some(r);
        self.reveal = true;
    }

    /// A cell editor, pop-up or dialog is open and owns the keyboard.
    pub fn busy(&self) -> bool {
        self.editing.is_some() || self.popup.is_some() || self.viewer.is_some() || self.lookup.is_some()
    }

    /// What survives new data: the cursor, hidden columns, sort and filters.
    pub fn refreshed(self) -> Self {
        Self {
            selected: self.selected,
            selected_rows: self.selected.map(|s| [s.0].into()).unwrap_or_default(),
            hidden: self.hidden,
            client_sort: self.client_sort,
            client_filters: self.client_filters,
            widths: self.widths,
            ..Default::default()
        }
    }

    /// Recompute the display order when the sort, filter or data changed.
    pub fn update_order(&mut self, rs: &ResultSet) {
        let key = (rs.rows.len(), self.client_sort.clone(), self.client_filters.clone());
        if self.order_key.as_ref() == Some(&key) {
            return;
        }
        let filters: Vec<(usize, &Filter)> =
            self.client_filters.iter().filter_map(|f| rs.columns.iter().position(|c| c.name == f.column).map(|i| (i, f))).collect();
        self.order = (0..rs.rows.len()).filter(|&r| filters.iter().all(|(c, f)| cell_matches(&rs.rows[r][*c], f))).collect();
        let sort = self.client_sort.clone();
        if !sort.is_empty() {
            self.order.sort_by(|&a, &b| {
                for &(col, desc) in &sort {
                    let ord = compare(&rs.rows[a][col], &rs.rows[b][col], rs.columns[col].numeric);
                    if ord != std::cmp::Ordering::Equal {
                        return if desc { ord.reverse() } else { ord };
                    }
                }
                std::cmp::Ordering::Equal
            });
        }
        self.order_key = Some(key);
    }
}

/// Rows on screen: the existing ones in display order, then the new ones.
#[derive(Clone, Copy)]
pub struct Rows {
    pub old: usize,
    pub total: usize,
    stored: usize,
}

impl Rows {
    pub fn new(rs: &ResultSet, state: &GridState, edits: &GridEdits) -> Self {
        let old = state.order.len();
        Rows { old, total: old + edits.new_rows.len(), stored: rs.rows.len() }
    }

    /// Row index of a display position.
    pub fn at(&self, state: &GridState, vis: usize) -> usize {
        if vis >= self.old {
            self.stored + vis - self.old
        } else {
            state.order[vis]
        }
    }

    /// Display position of a row index.
    pub fn position(&self, state: &GridState, r: usize) -> Option<usize> {
        if r >= self.stored {
            Some(self.old + r - self.stored).filter(|v| *v < self.total)
        } else {
            state.order.iter().position(|x| *x == r)
        }
    }
}

fn visible(rs: &ResultSet, state: &GridState) -> Vec<usize> {
    (0..rs.columns.len()).filter(|c| !state.hidden.contains(c)).collect()
}

fn compare(a: &Cell, b: &Cell, numeric: bool) -> std::cmp::Ordering {
    use std::cmp::Ordering::*;
    match (a, b) {
        (Cell::Null, Cell::Null) => Equal,
        (Cell::Null, _) => Less,
        (_, Cell::Null) => Greater,
        _ if numeric => {
            let f = |c: &Cell| c.display().parse::<f64>().unwrap_or(f64::NEG_INFINITY);
            f(a).total_cmp(&f(b))
        }
        _ => a.display().cmp(&b.display()),
    }
}

/// Client-side version of a filter, case-insensitive like the default
/// collations of the servers.
pub fn cell_matches(c: &Cell, f: &Filter) -> bool {
    let Some(text) = c.as_text() else { return f.op == FilterOp::IsNull };
    let (a, b) = (text.to_lowercase(), f.value.to_lowercase());
    let ord = match (a.parse::<f64>(), b.parse::<f64>()) {
        (Ok(x), Ok(y)) => x.total_cmp(&y),
        _ => a.cmp(&b),
    };
    match f.op {
        FilterOp::Equals => ord.is_eq(),
        FilterOp::NotEquals => ord.is_ne(),
        FilterOp::Greater => ord.is_gt(),
        FilterOp::GreaterEq => ord.is_ge(),
        FilterOp::Less => ord.is_lt(),
        FilterOp::LessEq => ord.is_le(),
        FilterOp::Contains => a.contains(&b),
        FilterOp::StartsWith => a.starts_with(&b),
        FilterOp::EndsWith => a.ends_with(&b),
        FilterOp::IsNull => false,
        FilterOp::IsNotNull => true,
    }
}

fn tsv_escape(s: &str) -> String {
    if s.contains('\t') || s.contains('\n') || s.contains('"') {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

/// A value as clipboard text; binary as `x'..'`, which pastes back intact.
fn copy_text(c: &Cell) -> String {
    match c {
        Cell::Null => "NULL".into(),
        Cell::Bytes(b) => cells::hex_literal(b),
        other => other.display(),
    }
}

/// Text of rows for the clipboard (tab separated, with header).
pub fn rows_to_tsv(rs: &ResultSet, rows: &[usize], header: bool) -> String {
    let mut out = String::new();
    if header {
        out.push_str(&rs.columns.iter().map(|c| tsv_escape(&c.name)).collect::<Vec<_>>().join("\t"));
        out.push('\n');
    }
    for &r in rows {
        if let Some(row) = rs.rows.get(r) {
            out.push_str(&row.iter().map(|c| tsv_escape(&copy_text(c))).collect::<Vec<_>>().join("\t"));
            out.push('\n');
        }
    }
    out
}

/// Rows and fields of text copied from a spreadsheet.
fn parse_tsv(text: &str) -> Vec<Vec<String>> {
    let mut reader = csv::ReaderBuilder::new().delimiter(b'\t').has_headers(false).flexible(true).from_reader(text.as_bytes());
    reader.records().filter_map(Result::ok).map(|r| r.iter().map(str::to_string).collect()).collect()
}

/// Put copied cells into the grid, starting at (`r`, `c`) or as new rows.
pub fn paste(rs: &ResultSet, state: &mut GridState, edits: &mut GridEdits, o: &GridOptions, at: (usize, usize), text: &str, new: bool) {
    state.update_order(rs);
    let mut lines = parse_tsv(text);
    let cols = visible(rs, state);
    let Some(first) = cols.iter().position(|x| *x == if new { cols[0] } else { at.1 }) else { return };
    // A header copied along with the rows is not data.
    let header = |l: &Vec<String>| l.len() > 1 && l.iter().zip(&cols[first..]).all(|(v, &c)| *v == rs.columns[c].name);
    if lines.first().is_some_and(header) {
        lines.remove(0);
    }
    // One value without tabs goes into the cell as it is.
    if lines.len() == 1 && lines[0].len() == 1 && !new {
        lines = vec![vec![text.trim_end_matches(['\r', '\n']).to_string()]];
    }
    let rows = Rows::new(rs, state, edits);
    let start = if new { rows.total } else { rows.position(state, at.0).unwrap_or(rows.total) };
    let dialect = o.dialect();
    for (i, line) in lines.iter().enumerate() {
        let rows = Rows::new(rs, state, edits);
        if start + i >= rows.total {
            edits.new_rows.push(vec![None; rs.columns.len()]);
        }
        let rows = Rows::new(rs, state, edits);
        let r = rows.at(state, start + i);
        for (value, &c) in line.iter().zip(&cols[first..]) {
            if !o.can_edit(c) || edits.deleted.contains(&r) {
                continue;
            }
            let auto = o.column(c).map(|k| k.auto).unwrap_or(rs.columns[c].auto_increment);
            if r >= rs.rows.len() && auto && (value.is_empty() || value == tr("(Auto)")) {
                continue;
            }
            let not_null = o.column(c).map(|k| !k.nullable).unwrap_or(rs.columns[c].not_null);
            let cell = if value == "NULL" || (value.is_empty() && rs.columns[c].numeric && !not_null) {
                Cell::Null
            } else {
                cells::parse(value, &o.kind(rs, c), dialect, false)
            };
            set_value(rs, edits, r, c, Some(cell));
        }
        state.selected_rows.insert(r);
    }
}

/// Filter entries offered for a value, as in `col` = 'value'.
fn quick_filters(col: &str, value: &Cell) -> Vec<Option<(String, Filter)>> {
    let mk = |op, label: String, v: &str| Some((label, Filter { column: col.into(), op, value: v.into() }));
    let null = [mk(FilterOp::IsNull, format!("{col} IS NULL"), ""), mk(FilterOp::IsNotNull, format!("{col} IS NOT NULL"), "")];
    let Some(v) = value.as_text().filter(|_| !matches!(value, Cell::Bytes(_) | Cell::Expr(_))) else {
        return null.into();
    };
    let mut s: String = v.chars().take(40).collect();
    if s.len() < v.len() {
        s.push('…');
    }
    let mut out = vec![
        mk(FilterOp::Equals, format!("{col} = '{s}'"), &v),
        mk(FilterOp::NotEquals, format!("{col} <> '{s}'"), &v),
        None,
        mk(FilterOp::Greater, format!("{col} > '{s}'"), &v),
        mk(FilterOp::Less, format!("{col} < '{s}'"), &v),
        None,
        mk(FilterOp::EndsWith, format!("{col} LIKE '%{s}'"), &v),
        mk(FilterOp::StartsWith, format!("{col} LIKE '{s}%'"), &v),
        mk(FilterOp::Contains, format!("{col} LIKE '%{s}%'"), &v),
        None,
    ];
    out.extend(null);
    out
}

/// What an untouched cell of a new row will get.
pub fn untouched_label(rs: &ResultSet, o: &GridOptions, c: usize) -> String {
    let col = o.column(c);
    if col.map(|k| k.auto).unwrap_or(rs.columns[c].auto_increment) {
        return tr("(Auto)").into();
    }
    match col {
        Some(k) if k.default.as_deref().is_some_and(|d| d != "NULL") => k.default.clone().unwrap_or_default(),
        Some(k) if k.nullable => "(NULL)".into(),
        _ => "(default)".into(),
    }
}

/// The text and style of one cell.
fn cell_rich(ui: &egui::Ui, rs: &ResultSet, o: &GridOptions, c: usize, value: Option<&Cell>, mono: &egui::FontId) -> RichText {
    let muted = theme::muted(ui);
    match value {
        None => RichText::new(untouched_label(rs, o, c)).italics().color(muted),
        Some(Cell::Null) => RichText::new("(NULL)").italics().color(muted),
        Some(v @ Cell::Expr(_)) => RichText::new(v.display()).font(mono.clone()).color(theme::ACCENT),
        Some(v) => RichText::new(cells::label(v, &o.kind(rs, c))).font(mono.clone()),
    }
}

/// Keyboard use of the current cell, for the grid and the text view.
pub fn keyboard(
    ui: &egui::Ui,
    rs: &ResultSet,
    state: &mut GridState,
    edits: &mut GridEdits,
    o: &GridOptions,
) -> Option<(usize, usize, Local)> {
    // Not while typing elsewhere or under a dialog.
    if ui.memory(|m| m.focused().is_some() || !m.allows_interaction(ui.layer_id())) || !ui.is_enabled() {
        return None;
    }
    if state.selected.is_some() {
        super::want_tab(ui.ctx());
    }
    if state.busy() {
        return None;
    }
    let rows = Rows::new(rs, state, edits);
    let cols = visible(rs, state);
    if cols.is_empty() {
        return None;
    }
    let pressed = |k: Key| {
        ui.input(|i| {
            i.events.iter().find_map(|e| match e {
                egui::Event::Key { key, pressed: true, modifiers, .. } if *key == k => Some(*modifiers),
                _ => None,
            })
        })
    };
    if pressed(Key::A).is_some_and(|m| m.command && !m.shift && !m.alt) {
        state.selected_rows = state.order.iter().copied().collect();
        state.selected_rows.extend((0..edits.new_rows.len()).map(|i| rs.rows.len() + i));
        return None;
    }
    let Some((r, c)) = state.selected else {
        if rows.total > 0 && [Key::ArrowDown, Key::ArrowRight, Key::Home].iter().any(|k| pressed(*k).is_some()) {
            state.select_cell(rows.at(state, 0), cols[0]);
        }
        return None;
    };
    let vis = rows.position(state, r).unwrap_or(0);
    let col = cols.iter().position(|x| *x == c).unwrap_or(0);
    let (mut nv, mut nc) = (vis as isize, col as isize);
    let mut extend = false;
    let last = rows.total as isize - 1;
    for (k, dv, dc) in [
        (Key::ArrowUp, -1, 0),
        (Key::ArrowDown, 1, 0),
        (Key::ArrowLeft, 0, -1),
        (Key::ArrowRight, 0, 1),
        (Key::PageUp, -20, 0),
        (Key::PageDown, 20, 0),
    ] {
        if let Some(m) = pressed(k).filter(|m| !m.command && !m.alt) {
            (nv, nc, extend) = (nv + dv, nc + dc, m.shift && dv != 0);
        }
    }
    for (k, end) in [(Key::Home, false), (Key::End, true)] {
        if let Some(m) = pressed(k).filter(|m| !m.alt) {
            extend = m.shift;
            if m.command || m.shift {
                nv = if end { last } else { 0 };
            } else {
                nc = if end { cols.len() as isize - 1 } else { 0 };
            }
        }
    }
    // Tab walks on to the next row, as it does while editing.
    if let Some(m) = pressed(Key::Tab).filter(|m| !m.command && !m.ctrl && !m.alt) {
        let at = vis * cols.len() + col;
        let to = if m.shift { at.saturating_sub(1) } else { (at + 1).min((rows.total * cols.len()).saturating_sub(1)) };
        (nv, nc) = ((to / cols.len()) as isize, (to % cols.len()) as isize);
    }
    let (nv, nc) = (nv.clamp(0, last.max(0)) as usize, nc.clamp(0, cols.len() as isize - 1) as usize);
    if (nv, nc) != (vis, col) && rows.total > 0 {
        let nr = rows.at(state, nv);
        if extend {
            let from = state.anchor.and_then(|a| rows.position(state, a)).unwrap_or(vis);
            state.anchor = Some(rows.at(state, from));
            state.selected_rows = (from.min(nv)..=from.max(nv)).map(|v| rows.at(state, v)).collect();
            state.selected = Some((nr, cols[nc]));
            (state.scroll_to, state.reveal) = (Some(nr), true);
        } else {
            state.select_cell(nr, cols[nc]);
        }
        return None;
    }
    if pressed(Key::Space).is_some_and(|m| m.command || m.ctrl) {
        if o.foreign_key(c).is_some() && o.can_edit(c) {
            return Some((r, c, Local::Lookup));
        }
        if !state.checked.remove(&r) {
            state.checked.insert(r);
        }
        return None;
    }
    let plain = |k| pressed(k).is_some_and(|m| m.is_none());
    if plain(Key::F2) || plain(Key::Enter) {
        return Some((r, c, Local::Edit));
    }
    if plain(Key::Delete) && o.editable_any() {
        return Some((r, c, Local::Delete));
    }
    let mut typed = String::new();
    for e in ui.input(|i| i.events.clone()) {
        match e {
            egui::Event::Copy => {
                let what = if state.targets().len() > 1 { Local::CopyRows(false) } else { Local::CopyCell };
                return Some((r, c, what));
            }
            egui::Event::Paste(s) if o.editable_any() => return Some((r, c, Local::Paste(s))),
            egui::Event::Text(t) if ui.input(|i| !i.modifiers.command && !i.modifiers.alt) => typed.push_str(&t),
            _ => {}
        }
    }
    (!typed.is_empty() && o.can_edit(c)).then_some((r, c, Local::Type(typed)))
}

/// Select the next cell containing `needle`, after the current one.
pub fn find_next(rs: &ResultSet, state: &mut GridState, edits: &GridEdits, o: &GridOptions, needle: &str) -> bool {
    state.update_order(rs);
    let rows = Rows::new(rs, state, edits);
    let cols = visible(rs, state);
    let needle = needle.to_lowercase();
    let n = rows.total * cols.len();
    if n == 0 || needle.is_empty() {
        return false;
    }
    let from = match state.selected {
        Some((r, c)) => rows.position(state, r).unwrap_or(0) * cols.len() + cols.iter().position(|x| *x == c).unwrap_or(0) + 1,
        None => 0,
    };
    let hit = (0..n).map(|i| (from + i) % n).find_map(|i| {
        let (r, c) = (rows.at(state, i / cols.len()), cols[i % cols.len()]);
        let value = value_at(rs, edits, r, c)?;
        let text = match &value {
            Cell::Null => return None,
            Cell::Text(s) => s.clone(),
            v => cells::label(v, &o.kind(rs, c)),
        };
        text.to_lowercase().contains(&needle).then_some((r, c))
    });
    if let Some((r, c)) = hit {
        state.select_cell(r, c);
    }
    hit.is_some()
}

/// The right-click menu of a cell.
pub fn cell_menu(
    ui: &mut egui::Ui,
    rs: &ResultSet,
    state: &mut GridState,
    edits: &GridEdits,
    o: &GridOptions,
    (r, c): (usize, usize),
) -> (Option<GridAction>, Option<Local>) {
    let (mut action, mut local) = (None, None);
    if state.document_mode {
        document_menu(ui, rs, state, edits, o, (r, c), &mut action, &mut local);
        return (action, local);
    }
    let editable = o.editable_any();
    let dirty = !edits.is_empty();
    let is_new = r >= rs.rows.len();
    let deleted = !is_new && edits.deleted.contains(&r);
    let ed = o.can_edit(c) && !deleted;
    let value = value_at(rs, edits, r, c);
    if menu_item(ui, editable, Some(Icon::RowAdd), tr("Insert new row"), "") {
        action = Some(GridAction::InsertRow);
    }
    if menu_item(ui, dirty, Some(Icon::Save), tr("Save changes"), "Ctrl+S") {
        action = Some(GridAction::Save);
    }
    let del = if deleted { tr("Undelete selected row(s)") } else { tr("Delete selected row(s)") };
    if menu_item(ui, editable, Some(Icon::Trash), del, "Del") {
        local = Some(Local::Delete);
    }
    if menu_item(ui, dirty, Some(Icon::Undo), tr("Cancel changes"), "") {
        action = Some(GridAction::Discard);
    }
    ui.separator();
    if menu_item(ui, ed, None, tr("Edit cell"), "F2") {
        local = Some(Local::Edit);
    }
    let long = o.kind(rs, c).is_long() || matches!(value, Some(Cell::Bytes(_)));
    if menu_item(ui, true, None, if long { tr("Open in value viewer…") } else { tr("View value…") }, "") {
        local = Some(Local::View);
    }
    if o.foreign_key(c).is_some() && menu_item(ui, ed, None, tr("Foreign key lookup…"), "Ctrl+Space") {
        local = Some(Local::Lookup);
    }
    if menu_item(ui, ed, None, tr("Set to empty string"), "") {
        local = Some(Local::Set(Some(Cell::Text(String::new()))));
    }
    let nullable = o.column(c).map(|k| k.nullable).unwrap_or(!rs.columns[c].not_null);
    if menu_item(ui, ed && nullable, None, tr("Set to NULL"), "") {
        local = Some(Local::Set(Some(Cell::Null)));
    }
    if menu_item(ui, ed, None, tr("Set to default"), "") {
        local = Some(Local::Set((!is_new).then(|| Cell::Expr(Expr::default_value()))));
    }
    ui.separator();
    let sorted = o.server_sort.map(|s| !s.is_empty()).unwrap_or(!state.client_sort.is_empty());
    if menu_item(ui, sorted, None, tr("Unsort"), "") {
        action = Some(GridAction::Unsort);
    }
    ui.separator();
    let col = &rs.columns[c].name;
    ui.menu_button(crate::icons::indented(tr("Filter")), |ui| {
        for f in quick_filters(col, value.as_ref().unwrap_or(&Cell::Null)) {
            match f {
                None => {
                    ui.separator();
                }
                Some((label, f)) => {
                    if menu_item(ui, true, None, &label, "") {
                        action = Some(GridAction::Filter(f));
                    }
                }
            }
        }
        ui.separator();
        if menu_item(ui, true, Some(Icon::Filter), tr("Custom filter…"), "") {
            let value = value.as_ref().and_then(Cell::as_text).unwrap_or_default();
            action = Some(GridAction::CustomFilter(Filter { column: col.clone(), op: FilterOp::Equals, value }));
        }
        if menu_item(ui, o.filtered, None, tr("Reset filter"), "") {
            action = Some(GridAction::ResetFilter);
        }
        if menu_item(ui, o.filtered, None, tr("Show the SQL of the filter"), "") {
            action = Some(GridAction::ShowSql);
        }
    });
    ui.separator();
    if menu_item(ui, true, Some(Icon::Export), tr("Export all rows as…"), "Ctrl+Shift+E") {
        action = Some(GridAction::Export);
    }
    ui.menu_button(crate::icons::indented(tr("Copy")), |ui| {
        if menu_item(ui, true, Some(Icon::Copy), tr("Copy cell data"), "Ctrl+C") {
            local = Some(Local::CopyCell);
        }
        if menu_item(ui, true, None, tr("Copy all rows…"), "") {
            action = Some(GridAction::CopyDialog { selected: false });
        }
        if menu_item(ui, true, None, tr("Copy selected row(s)…"), "") {
            action = Some(GridAction::CopyDialog { selected: true });
        }
        ui.separator();
        if menu_item(ui, true, None, tr("Copy selected row(s) (tabs)"), "") {
            local = Some(Local::CopyRows(false));
        }
        if menu_item(ui, true, None, tr("Copy selected row(s) with header (tabs)"), "") {
            local = Some(Local::CopyRows(true));
        }
    });
    ui.menu_button(crate::icons::indented(tr("Paste")), |ui| {
        for (label, new) in [(tr("Paste into cells"), false), (tr("Paste as new rows"), true)] {
            if menu_item(ui, editable, None, label, if new { "" } else { "Ctrl+V" }) {
                state.paste_new = new;
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::RequestPaste);
            }
        }
    });
    if menu_item(ui, editable, Some(Icon::RowCopy), tr("Duplicate current row"), "") {
        local = Some(Local::Duplicate);
    }
    ui.separator();
    if menu_item(ui, true, None, tr("Select all rows"), "Ctrl+A") {
        state.selected_rows = state.order.iter().copied().collect();
    }
    if menu_item(ui, true, None, tr("Find…"), "Ctrl+F") {
        action = Some(GridAction::Find);
    }
    ui.menu_button(crate::icons::indented(tr("Columns")), |ui| columns_menu(ui, rs, state));
    let mut auto = prefs::get(|p| p.auto_save);
    if editable && ui.checkbox(&mut auto, tr("Save when moving to another row")).changed() {
        prefs::update(|p| p.auto_save = auto);
    }
    (action, local)
}

#[allow(clippy::too_many_arguments)]
fn document_menu(
    ui: &mut egui::Ui,
    rs: &ResultSet,
    state: &mut GridState,
    edits: &GridEdits,
    o: &GridOptions,
    (r, c): (usize, usize),
    action: &mut Option<GridAction>,
    local: &mut Option<Local>,
) {
    let value = value_at(rs, edits, r, c);
    if menu_item(ui, true, None, tr("View value…"), "") {
        *local = Some(Local::View);
    }
    ui.separator();
    if menu_item(ui, !state.client_sort.is_empty(), None, tr("Unsort"), "") {
        *action = Some(GridAction::Unsort);
    }
    let col = &rs.columns[c].name;
    ui.menu_button(crate::icons::indented(tr("Filter these rows")), |ui| {
        for f in quick_filters(col, value.as_ref().unwrap_or(&Cell::Null)) {
            match f {
                None => {
                    ui.separator();
                }
                Some((label, f)) => {
                    if menu_item(ui, true, None, &label, "") {
                        *action = Some(GridAction::Filter(f));
                    }
                }
            }
        }
        ui.separator();
        if menu_item(ui, o.filtered, None, tr("Reset filter"), "") {
            *action = Some(GridAction::ResetFilter);
        }
    });
    ui.separator();
    ui.menu_button(crate::icons::indented(tr("Copy")), |ui| {
        if menu_item(ui, true, Some(Icon::Copy), tr("Copy cell data"), "Ctrl+C") {
            *local = Some(Local::CopyCell);
        }
        if menu_item(ui, true, None, tr("Copy selected row(s) (tabs)"), "") {
            *local = Some(Local::CopyRows(false));
        }
        if menu_item(ui, true, None, tr("Copy selected row(s) with header (tabs)"), "") {
            *local = Some(Local::CopyRows(true));
        }
    });
    if menu_item(ui, true, None, tr("Select all rows"), "Ctrl+A") {
        state.selected_rows = state.order.iter().copied().collect();
    }
    ui.menu_button(crate::icons::indented(tr("Columns")), |ui| columns_menu(ui, rs, state));
}

/// Show and hide columns, and size them to the data.
fn columns_menu(ui: &mut egui::Ui, rs: &ResultSet, state: &mut GridState) {
    if menu_item(ui, true, None, tr("Fit columns to data"), "") {
        state.fit = true;
    }
    if menu_item(ui, !state.hidden.is_empty(), None, tr("Show all columns"), "") {
        state.hidden.clear();
    }
    ui.separator();
    let shown = rs.columns.len() - state.hidden.len();
    egui::ScrollArea::vertical().max_height(260.0).show(ui, |ui| {
        for (i, c) in rs.columns.iter().enumerate() {
            let mut on = !state.hidden.contains(&i);
            if ui.add_enabled(!on || shown > 1, egui::Checkbox::new(&mut on, &c.name)).changed() {
                if on {
                    state.hidden.remove(&i);
                } else {
                    state.hidden.insert(i);
                }
            }
        }
    });
}

pub fn result_grid(
    ui: &mut egui::Ui,
    id: egui::Id,
    rs: &ResultSet,
    state: &mut GridState,
    edits: &mut GridEdits,
    opts: &GridOptions,
) -> GridResponse {
    let mut resp = GridResponse::default();
    let ncols = rs.columns.len();
    if ncols == 0 {
        ui.label(RichText::new(tr("The statement returned no columns.")).color(theme::muted(ui)));
        return resp;
    }
    let editable = opts.editable_any();
    state.update_order(rs);
    state.hidden.retain(|c| *c < ncols);
    let rows = Rows::new(rs, state, edits);
    let total_rows = rows.total;
    let cols = visible(rs, state);

    let mut local = keyboard(ui, rs, state, edits, opts);
    let mut commit: Option<(bool, isize)> = None;

    let mono = theme::font(theme::Area::Grid, opts.font_size);
    let row_h = mono.size + 7.0;
    let muted = theme::muted(ui);
    let changed_bg = theme::warning().gamma_multiply(0.25);
    let deleted_bg = theme::danger().gamma_multiply(0.25);
    let new_bg = theme::success().gamma_multiply(0.20);
    let sel_bg = ui.visuals().selection.bg_fill;
    ui.visuals_mut().widgets.noninteractive.bg_stroke.width = 1.0;

    // White sheet with thin grid lines, grey headers.
    let dark = ui.visuals().dark_mode;
    let line = egui::Stroke::new(1.0, ui.visuals().widgets.noninteractive.bg_stroke.color.gamma_multiply(if dark { 0.7 } else { 0.55 }));
    let head_bg = ui.visuals().widgets.noninteractive.bg_stroke.color.gamma_multiply(if dark { 0.5 } else { 0.28 });
    let sheet = ui.available_rect_before_wrap();
    ui.painter().rect_filled(sheet, 0.0, ui.visuals().extreme_bg_color);
    ui.spacing_mut().item_spacing = egui::vec2(6.0, 0.0);
    let under = move |ui: &egui::Ui| {
        let r = ui.max_rect().expand2(egui::vec2(3.0, 0.0));
        ui.painter().with_clip_rect(ui.clip_rect().expand(4.0)).hline(r.x_range(), r.bottom() - 0.5, line);
    };
    let head = move |ui: &egui::Ui| {
        let r = ui.max_rect().expand2(egui::vec2(3.0, 0.0));
        ui.painter().with_clip_rect(ui.clip_rect().expand(4.0)).rect_filled(r, 0.0, head_bg);
        under(ui);
    };
    // Blank row at the end: clicking it starts a new record.
    let mut star = None;
    let mut measured: Vec<(usize, f32)> = Vec::new();

    egui::ScrollArea::horizontal().id_salt(id.with("h")).auto_shrink([false, false]).show(ui, |ui| {
        let names: Vec<&str> = rs.columns.iter().map(|c| c.name.as_str()).collect();
        let mut table = TableBuilder::new(ui)
            .id_salt(id.with((&names, &state.hidden)))
            .striped(false)
            .resizable(true)
            .auto_shrink([false, false])
            .sense(Sense::click())
            .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
            .column(Column::exact(26.0));
        // Size columns from the header and the data (monospace ≈ 0.6 em),
        // unless a width was set by hand before.
        let char_w = mono.size * 0.62;
        let fit = std::mem::take(&mut state.fit);
        if fit {
            table.reset();
            state.widths.clear();
            prefs::update(|p| {
                for k in opts.width_keys {
                    p.widths.remove(k);
                }
            });
        }
        let saved: Vec<Option<f32>> = prefs::get(|p| opts.width_keys.iter().map(|k| p.widths.get(k).copied()).collect());
        for &i in &cols {
            let c = &rs.columns[i];
            let kind = opts.kind(rs, i);
            let marks = 2 + usize::from(c.primary_key) * 2 + usize::from(opts.foreign_key(i).is_some()) * 3;
            let longest = rs
                .rows
                .iter()
                .take(if fit { 5000 } else { 200 })
                .map(|r| r.get(i).map(|v| cells::label(v, &kind).chars().count()).unwrap_or(0))
                .max()
                .unwrap_or(0)
                .max(c.name.chars().count() + marks);
            let limit = if fit { 1200.0 } else { 420.0 };
            let computed = (longest as f32 * char_w + 16.0).clamp(56.0, limit);
            let width = saved.get(i).copied().flatten().filter(|_| !fit).unwrap_or(computed);
            table = table.column(Column::initial(width).at_least(36.0).clip(true));
        }
        if let Some(r) = state.scroll_to.take() {
            if let Some(v) = rows.position(state, r) {
                table = table.scroll_to_row(v, None);
            }
        }

        table
            .header(row_h + 2.0, |mut header| {
                header.col(|ui| {
                    head(ui);
                    let mut all = !state.order.is_empty() && state.order.iter().all(|r| state.checked.contains(r));
                    if ui.add(egui::Checkbox::without_text(&mut all)).on_hover_text(tr("Select all rows")).changed() {
                        state.checked = if all { state.order.iter().copied().collect() } else { BTreeSet::new() };
                    }
                });
                for &ci in &cols {
                    let c = &rs.columns[ci];
                    let fk = opts.foreign_key(ci);
                    let (_, r) = header.col(|ui| {
                        head(ui);
                        measured.push((ci, ui.max_rect().width()));
                        if state.selected.map(|s| s.1) == Some(ci) {
                            ui.painter().rect_filled(ui.max_rect(), 0.0, sel_bg.gamma_multiply(0.6));
                        }
                        let keys: Vec<(bool, bool)> = match opts.server_sort {
                            Some(s) => s.iter().map(|s| (s.0 == c.name, s.1)).collect(),
                            None => state.client_sort.iter().map(|s| (s.0 == ci, s.1)).collect(),
                        };
                        let arrow = match keys.iter().position(|k| k.0) {
                            Some(i) => {
                                let a = if keys[i].1 { " ⏷" } else { " ⏶" };
                                if keys.len() > 1 {
                                    format!("{a}{}", i + 1)
                                } else {
                                    a.to_string()
                                }
                            }
                            None => String::new(),
                        };
                        let key = if c.primary_key { "🔑 " } else { "" };
                        let link = if fk.is_some() { "🔗 " } else { "" };
                        ui.add(
                            egui::Label::new(RichText::new(format!("{key}{link}{}{arrow}", c.name)).strong().font(mono.clone()))
                                .truncate()
                                .selectable(false),
                        );
                    });
                    let r = r.on_hover_ui(|ui| {
                        let mut tip = opts.column(ci).map(|k| k.type_name.clone()).unwrap_or_else(|| c.type_name.clone());
                        if c.not_null {
                            tip.push_str(" NOT NULL");
                        }
                        if !c.org_table.is_empty() {
                            tip.push_str(&format!("\n{}.{}", c.org_table, c.org_name));
                        }
                        if let Some(f) = fk {
                            tip.push_str(&tr!(
                                "\nForeign key to {ref_schema}.{ref_table} ({ref_columns})",
                                ref_schema = f.ref_schema,
                                ref_table = f.ref_table,
                                ref_columns = f.ref_columns.join(", ")
                            ));
                        }
                        tip.push_str(&crate::icons::keys(tr("\nClick to sort, Ctrl+click to sort by several columns")));
                        ui.label(tip);
                    });
                    if r.clicked() {
                        resp.sort_clicked = Some((ci, r.ctx.input(|i| i.modifiers.shift || i.modifiers.command)));
                    }
                    r.context_menu(|ui| {
                        if menu_item(ui, true, None, tr("Sort by this column"), "") {
                            resp.sort_clicked = Some((ci, false));
                        }
                        if menu_item(ui, true, None, tr("Unsort"), "") {
                            resp.action = Some(GridAction::Unsort);
                        }
                        ui.separator();
                        // Documents are filtered in MongoDB's own syntax.
                        if !state.document_mode && menu_item(ui, true, Some(Icon::Filter), tr("Custom filter…"), "") {
                            let f = Filter { column: c.name.clone(), ..Default::default() };
                            resp.action = Some(GridAction::CustomFilter(f));
                        }
                        if menu_item(ui, opts.filtered, None, tr("Reset filter"), "") {
                            resp.action = Some(GridAction::ResetFilter);
                        }
                        ui.separator();
                        if menu_item(ui, true, Some(Icon::Copy), tr("Copy column name"), "") {
                            ui.ctx().copy_text(c.name.clone());
                        }
                        if menu_item(ui, cols.len() > 1, None, tr("Hide column"), "") {
                            state.hidden.insert(ci);
                        }
                        ui.menu_button(crate::icons::indented(tr("Columns")), |ui| columns_menu(ui, rs, state));
                    });
                }
            })
            .body(|body| {
                body.rows(row_h, total_rows + editable as usize, |mut row| {
                    let vis = row.index();
                    if vis == total_rows {
                        row.col(|ui| {
                            under(ui);
                            ui.label(RichText::new("*").strong());
                        });
                        for &c in &cols {
                            let (_, cell) = row.col(|ui| {
                                under(ui);
                                let text = untouched_label(rs, opts, c);
                                ui.add(
                                    egui::Label::new(RichText::new(text).italics().color(muted.gamma_multiply(0.6)))
                                        .truncate()
                                        .selectable(false),
                                );
                            });
                            if cell.on_hover_text(tr("Click to add a row")).clicked() {
                                star = Some(c);
                            }
                        }
                        return;
                    }
                    let is_new = vis >= rows.old;
                    let r = rows.at(state, vis);
                    let deleted = !is_new && edits.deleted.contains(&r);
                    row.col(|ui| {
                        under(ui);
                        if is_new {
                            ui.painter().rect_filled(ui.max_rect(), 0.0, new_bg);
                        } else if deleted {
                            ui.painter().rect_filled(ui.max_rect(), 0.0, deleted_bg);
                        }
                        let mut on = state.checked.contains(&r);
                        if ui.add(egui::Checkbox::without_text(&mut on)).changed() {
                            if on {
                                state.checked.insert(r);
                            } else {
                                state.checked.remove(&r);
                            }
                        }
                    });
                    for &c in &cols {
                        let (_, cell) = row.col(|ui| {
                            under(ui);
                            let is_changed = !is_new && edits.changed.contains_key(&(r, c));
                            let here = state.selected == Some((r, c));
                            let bg = if deleted {
                                Some(deleted_bg)
                            } else if here {
                                Some(sel_bg)
                            } else if is_changed {
                                Some(changed_bg)
                            } else if is_new {
                                Some(new_bg)
                            } else if state.selected_rows.contains(&r) {
                                Some(sel_bg.gamma_multiply(0.4))
                            } else {
                                None
                            };
                            if let Some(bg) = bg {
                                ui.painter().rect_filled(ui.max_rect(), 0.0, bg);
                            }
                            if here {
                                let st = egui::Stroke::new(1.0, theme::ACCENT);
                                ui.painter().rect_stroke(ui.max_rect(), 0.0, st, egui::StrokeKind::Inside);
                                state.cell_rect = Some(ui.max_rect());
                                if std::mem::take(&mut state.reveal) {
                                    ui.scroll_to_rect(ui.max_rect(), None);
                                }
                            }
                            if let Some(e) = state.editing.as_mut().filter(|e| e.row == r && e.col == c) {
                                let edit_id = id.with(("edit", r, c));
                                if e.first {
                                    let end = CCursor::new(e.buf.chars().count());
                                    let from = if e.typed { end } else { CCursor::new(0) };
                                    let mut st = egui::text_edit::TextEditState::default();
                                    st.cursor.set_char_range(Some(CCursorRange::two(from, end)));
                                    st.store(ui.ctx(), edit_id);
                                }
                                let te = ui.add(
                                    egui::TextEdit::singleline(&mut e.buf)
                                        .id(edit_id)
                                        .font(mono.clone())
                                        .margin(egui::Margin::ZERO)
                                        .desired_width(f32::INFINITY),
                                );
                                if e.first {
                                    te.request_focus();
                                    e.first = false;
                                } else if ui.input(|i| i.key_pressed(Key::Escape)) {
                                    commit = Some((false, 0));
                                } else {
                                    let tab = ui.input(|i| i.key_pressed(Key::Tab).then_some(if i.modifiers.shift { -1 } else { 1 }));
                                    if tab.is_some() || te.lost_focus() || ui.input(|i| i.key_pressed(Key::Enter)) {
                                        te.surrender_focus();
                                        commit = Some((true, tab.unwrap_or(0)));
                                    } else {
                                        super::want_tab(ui.ctx());
                                    }
                                }
                                return;
                            }
                            let value = value_at(rs, edits, r, c);
                            let rt = cell_rich(ui, rs, opts, c, value.as_ref(), &mono);
                            let rt = if deleted { rt.strikethrough() } else { rt };
                            let label = egui::Label::new(rt).truncate().selectable(false);
                            let lookup = opts.foreign_key(c).is_some() && opts.can_edit(c) && !deleted;
                            let numeric = rs.columns[c].numeric;
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if lookup {
                                    let b = egui::Button::new("…").small().min_size(egui::vec2(16.0, row_h - 4.0));
                                    if ui.add(b).on_hover_text(crate::icons::keys(tr("Foreign key lookup (Ctrl+Space)"))).clicked() {
                                        state.selected = Some((r, c));
                                        state.cell_rect = Some(ui.max_rect());
                                        local = Some((r, c, Local::Lookup));
                                    }
                                }
                                if numeric {
                                    ui.add(label);
                                } else {
                                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| ui.add(label));
                                }
                            });
                        });
                        if cell.clicked() {
                            let m = cell.ctx.input(|i| i.modifiers);
                            if m.command {
                                if !state.selected_rows.remove(&r) {
                                    state.selected_rows.insert(r);
                                }
                            } else if let (true, Some((sr, _))) = (m.shift, state.selected) {
                                let from = rows.position(state, state.anchor.unwrap_or(sr)).unwrap_or(vis);
                                state.anchor = Some(rows.at(state, from));
                                state.selected_rows = (from.min(vis)..=from.max(vis)).map(|v| rows.at(state, v)).collect();
                            } else {
                                state.selected_rows = [r].into();
                                state.anchor = None;
                            }
                            state.selected = Some((r, c));
                            cell.ctx.memory_mut(|m| {
                                if let Some(f) = m.focused() {
                                    m.surrender_focus(f);
                                }
                            });
                        }
                        if cell.secondary_clicked() {
                            if !state.selected_rows.contains(&r) {
                                state.selected_rows = [r].into();
                            }
                            state.selected = Some((r, c));
                        }
                        if cell.double_clicked() {
                            state.cell_rect = Some(cell.rect);
                            local = Some((r, c, Local::Open));
                        }
                        cell.context_menu(|ui| {
                            let (a, l) = cell_menu(ui, rs, state, edits, opts, (r, c));
                            if a.is_some() {
                                resp.action = a;
                            }
                            if let Some(l) = l {
                                local = Some((r, c, l));
                            }
                        });
                    }
                });
            });
    });
    if let Some(c) = star {
        add_row(rs, state, edits);
        if let Some(sel) = &mut state.selected {
            sel.1 = c;
        }
    }

    // Remember columns the user resized, once the mouse is released.
    for (c, w) in measured {
        if state.widths.insert(c, w).is_some_and(|old| (old - w).abs() > 0.5) {
            state.resized.insert(c);
        }
    }
    if !state.resized.is_empty() && !ui.input(|i| i.pointer.any_down()) {
        let resized = std::mem::take(&mut state.resized);
        prefs::update(|p| {
            for c in resized {
                if let (Some(k), Some(w)) = (opts.width_keys.get(c).filter(|k| !k.is_empty()), state.widths.get(&c)) {
                    p.widths.insert(k.clone(), *w);
                }
            }
        });
    }

    if let Some((ok, tab)) = commit {
        if let Some(e) = state.editing.take() {
            if ok && e.buf != e.initial {
                let v = cells::parse(&e.buf, &opts.kind(rs, e.col), opts.dialect(), true);
                set_value(rs, edits, e.row, e.col, Some(v));
            }
            if let Some(i) = cols.iter().position(|c| *c == e.col).filter(|_| tab != 0) {
                let next = (i as isize + tab).clamp(0, cols.len() as isize - 1) as usize;
                state.select_cell(e.row, cols[next]);
            }
        }
    }
    if let Some((r, c, what)) = local {
        apply_local(ui, rs, state, edits, opts, (r, c), what);
    }
    resp
}

/// The open cell pop-up, value viewer and key lookup.
pub fn overlays(ui: &egui::Ui, rs: &ResultSet, state: &mut GridState, edits: &mut GridEdits, o: &GridOptions) {
    let ctx = ui.ctx().clone();
    if let Some(mut p) = state.popup.take() {
        match p.show(&ctx, o.session) {
            PopupResult::Open => state.popup = Some(p),
            PopupResult::Cancel => {}
            PopupResult::Set(v) => set_value(rs, edits, p.row, p.col, Some(v)),
        }
    }
    if let Some(mut v) = state.viewer.take() {
        match v.show(&ctx) {
            ViewerResult::Open => state.viewer = Some(v),
            ViewerResult::Close => {}
            ViewerResult::Write(cell) => set_value(rs, edits, v.row, v.col, Some(cell)),
        }
    }
    if let Some(mut l) = state.lookup.take() {
        match l.show(&ctx) {
            LookupResult::Open => state.lookup = Some(l),
            LookupResult::Cancel => {}
            LookupResult::Pick(values) => {
                let Some(t) = o.table else { return };
                for (column, v) in values {
                    if let Some(c) = t.names.iter().position(|n| n.as_deref() == Some(column.as_str())) {
                        set_value(rs, edits, l.row, c, Some(v));
                    }
                }
            }
        }
    }
}

fn open_viewer(rs: &ResultSet, state: &mut GridState, edits: &GridEdits, o: &GridOptions, (r, c): (usize, usize), typed: String) {
    let kind = o.kind(rs, c);
    let value = value_at(rs, edits, r, c);
    let setup = Setup {
        title: tr!("Value: {name}", name = rs.columns[c].name),
        editable: o.can_edit(c) && !edits.deleted.contains(&r),
        nullable: o.column(c).map(|k| k.nullable).unwrap_or(!rs.columns[c].not_null),
        binary: matches!(kind, EditKind::Blob | EditKind::Binary | EditKind::Bit(_))
            || (o.column(c).is_none() && matches!(value, Some(Cell::Bytes(_)))),
        typed,
    };
    state.viewer = Some(Viewer::new(r, c, value.as_ref(), setup));
}

/// Start the editor that suits the column.
fn open_editor(
    ui: &egui::Ui,
    rs: &ResultSet,
    state: &mut GridState,
    edits: &GridEdits,
    o: &GridOptions,
    (r, c): (usize, usize),
    how: Local,
) {
    state.selected = Some((r, c));
    // A double click there edits the document or element, not one cell.
    if state.document_mode && how == Local::Open {
        return;
    }
    let typed = match &how {
        Local::Type(t) => Some(t.clone()),
        _ => None,
    };
    if !o.can_edit(c) || edits.deleted.contains(&r) {
        if how == Local::Open {
            open_viewer(rs, state, edits, o, (r, c), String::new());
        }
        return;
    }
    let kind = o.kind(rs, c);
    let value = value_at(rs, edits, r, c);
    let nullable = o.column(c).map(|k| k.nullable).unwrap_or(!rs.columns[c].not_null);
    let anchor = state.cell_rect.unwrap_or_else(|| ui.max_rect());
    if let Some(p) = Popup::choice((r, c), anchor, nullable, &kind, value.as_ref()) {
        state.popup = Some(p);
        return;
    }
    if how == Local::Open && matches!(kind, EditKind::Date | EditKind::DateTime) {
        state.popup = Some(Popup::calendar((r, c), anchor, nullable, &kind, value.as_ref()));
        return;
    }
    let text = cells::edit_text(value.as_ref(), &kind);
    let long = match &value {
        Some(Cell::Bytes(b)) => b.len() > 64,
        _ => text.contains(['\n', '\r']) || text.chars().count() > 400,
    };
    if kind.is_long() || long {
        open_viewer(rs, state, edits, o, (r, c), typed.unwrap_or_default());
        return;
    }
    let buf = typed.clone().unwrap_or_else(|| text.clone());
    state.editing = Some(Editing { row: r, col: c, initial: text, buf, first: true, typed: typed.is_some() });
}

/// Views without inline editors show the value viewer instead.
pub fn inline_to_viewer(rs: &ResultSet, state: &mut GridState, edits: &GridEdits, o: &GridOptions) {
    if let Some(e) = state.editing.take() {
        let typed = if e.typed { e.buf } else { String::new() };
        open_viewer(rs, state, edits, o, (e.row, e.col), typed);
    }
}

pub fn apply_local(
    ui: &egui::Ui,
    rs: &ResultSet,
    state: &mut GridState,
    edits: &mut GridEdits,
    o: &GridOptions,
    (r, c): (usize, usize),
    what: Local,
) {
    match what {
        Local::CopyCell => ui.ctx().copy_text(value_at(rs, edits, r, c).map(|v| copy_text(&v)).unwrap_or_default()),
        Local::CopyRows(header) => {
            let t = state.targets();
            let rows: Vec<usize> = state.order.iter().copied().filter(|x| t.contains(x) || (t.is_empty() && *x == r)).collect();
            ui.ctx().copy_text(rows_to_tsv(rs, &rows, header));
        }
        Local::View => open_viewer(rs, state, edits, o, (r, c), String::new()),
        how @ (Local::Open | Local::Edit | Local::Type(_)) => open_editor(ui, rs, state, edits, o, (r, c), how),
        Local::Set(v) => set_value(rs, edits, r, c, v),
        Local::Delete => delete_rows(rs, state, edits, r),
        Local::Duplicate => duplicate_row(rs, state, edits, o, r),
        Local::Lookup => {
            let (Some(fk), Some(session), Some(t)) = (o.foreign_key(c), o.session, o.table) else { return };
            let column = t.names.get(c).cloned().flatten().unwrap_or_default();
            // Narrow the parent rows by what is already in the other columns.
            let fixed = fk
                .columns
                .iter()
                .zip(&fk.ref_columns)
                .filter(|(child, _)| **child != column)
                .filter_map(|(child, parent)| {
                    let i = t.names.iter().position(|n| n.as_deref() == Some(child.as_str()))?;
                    let v = value_at(rs, edits, r, i)?;
                    Some((parent.clone(), v.as_text()?))
                })
                .collect();
            let search = value_at(rs, edits, r, c).and_then(|v| v.as_text()).unwrap_or_default();
            state.lookup = Some(Lookup::new(ui.ctx(), r, fk.clone(), session.clone(), search, fixed));
        }
        Local::Paste(text) => {
            let new = std::mem::take(&mut state.paste_new);
            paste(rs, state, edits, o, (r, c), &text, new);
        }
    }
}

/// Toggle the deletion mark of the target rows; unsaved new rows are removed.
pub fn delete_rows(rs: &ResultSet, state: &mut GridState, edits: &mut GridEdits, r: usize) {
    let mut targets = state.targets();
    if targets.is_empty() {
        targets.insert(r);
    }
    let undelete = targets.iter().filter(|t| **t < rs.rows.len()).all(|t| edits.deleted.contains(t));
    for t in targets.iter().rev() {
        if *t >= rs.rows.len() {
            let i = t - rs.rows.len();
            if i < edits.new_rows.len() {
                edits.new_rows.remove(i);
            }
        } else if undelete {
            edits.deleted.remove(t);
        } else {
            edits.deleted.insert(*t);
        }
    }
    state.checked.clear();
}

pub fn duplicate_row(rs: &ResultSet, state: &mut GridState, edits: &mut GridEdits, o: &GridOptions, r: usize) {
    let row = rs
        .columns
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let skip = o.column(i).map(|k| k.auto || k.generated).unwrap_or(c.auto_increment);
            if skip {
                None
            } else {
                value_at(rs, edits, r, i)
            }
        })
        .collect();
    edits.new_rows.push(row);
    state.select_row(rs.rows.len() + edits.new_rows.len() - 1);
}

pub fn add_row(rs: &ResultSet, state: &mut GridState, edits: &mut GridEdits) {
    edits.new_rows.push(vec![None; rs.columns.len()]);
    state.select_row(rs.rows.len() + edits.new_rows.len() - 1);
}

/// Read-only grid with in-memory sorting and filtering.
pub fn simple_grid(ui: &mut egui::Ui, id: egui::Id, rs: &ResultSet, state: &mut GridState, font_size: f32) {
    let filtered = !state.client_filters.is_empty();
    let opts = GridOptions { editable: &[], font_size, server_sort: None, filtered, table: None, session: None, width_keys: &[] };
    let mut edits = GridEdits::default();
    let r = result_grid(ui, id, rs, state, &mut edits, &opts);
    overlays(ui, rs, state, &mut edits, &opts);
    if let Some((c, _)) = r.sort_clicked {
        state.client_sort = match state.client_sort.first() {
            Some((k, false)) if *k == c => vec![(c, true)],
            Some((k, true)) if *k == c => Vec::new(),
            _ => vec![(c, false)],
        };
    }
    match r.action {
        Some(GridAction::Unsort) => state.client_sort.clear(),
        Some(GridAction::Filter(f)) => state.client_filters.push(f),
        Some(GridAction::ResetFilter) => state.client_filters.clear(),
        Some(GridAction::Export | GridAction::CopyDialog { .. }) => ui.ctx().copy_text(rows_to_tsv(rs, &state.order, true)),
        _ => {}
    }
}

/// Current value of a cell; `None` = untouched cell of a new row.
pub fn value_at(rs: &ResultSet, edits: &GridEdits, r: usize, c: usize) -> Option<Cell> {
    if r >= rs.rows.len() {
        return edits.new_rows.get(r - rs.rows.len()).and_then(|row| row.get(c)).cloned().flatten();
    }
    edits.changed.get(&(r, c)).or_else(|| rs.rows[r].get(c)).cloned()
}

pub fn set_value(rs: &ResultSet, e: &mut GridEdits, r: usize, c: usize, v: Option<Cell>) {
    if r >= rs.rows.len() {
        if let Some(cell) = e.new_rows.get_mut(r - rs.rows.len()).and_then(|row| row.get_mut(c)) {
            *cell = v;
        }
        return;
    }
    let Some(v) = v else { return };
    let original = &rs.rows[r][c];
    // Typed text equals a number the server sent as such; bytes must match.
    let plain = |c: &Cell| !matches!(c, Cell::Null | Cell::Bytes(_) | Cell::Expr(_));
    if v == *original || (plain(&v) && plain(original) && v.as_text() == original.as_text()) {
        e.changed.remove(&(r, c));
    } else {
        e.changed.insert((r, c), v);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlvanta_core::db::ColumnMeta;

    fn f(op: FilterOp, v: &str) -> Filter {
        Filter { column: "c".into(), op, value: v.into() }
    }

    fn rs() -> ResultSet {
        let col = |n: &str, numeric, auto_increment| ColumnMeta {
            name: n.into(),
            org_name: n.into(),
            table: String::new(),
            org_table: String::new(),
            schema: String::new(),
            type_name: String::new(),
            numeric,
            binary: false,
            primary_key: auto_increment,
            not_null: auto_increment,
            auto_increment,
            unsigned: false,
        };
        ResultSet {
            columns: vec![col("id", true, true), col("name", false, false), col("n", true, false)],
            rows: vec![vec![Cell::Int(1), Cell::Text("a".into()), Cell::Null]],
            truncated: false,
            total_rows: 1,
        }
    }

    fn options() -> GridOptions<'static> {
        GridOptions { editable: &[], font_size: 14.0, server_sort: None, filtered: false, table: None, session: None, width_keys: &[] }
    }

    /// Tab and the arrow keys walk the cells and never end up in the menu.
    #[test]
    fn arrows_stay_in_the_grid() {
        let ctx = egui::Context::default();
        let mut rs = rs();
        rs.rows = (1..=3).map(|n| vec![Cell::Int(n), Cell::Text("a".into()), Cell::Null]).collect();
        let (mut state, mut edits, opts) = (GridState::default(), GridEdits::default(), options());
        let mut frame = |state: &mut GridState, key: Option<Key>| {
            let events =
                key.map(|key| egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: Default::default() });
            let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(600.0, 400.0));
            let input = egui::RawInput { events: events.into_iter().collect(), screen_rect: Some(rect), ..Default::default() };
            let mut out = ctx.run_ui(input, |ui| {
                crate::widgets::keep_tab(ui.ctx());
                let _ = ui.button("File");
                result_grid(ui, egui::Id::unique("grid-under-test"), &rs, state, &mut edits, &opts);
                let _ = ui.button("Below");
            });
            out.textures_delta.clear();
            assert_eq!(ctx.memory(|m| m.focused()), None, "{key:?} moved the focus");
        };
        frame(&mut state, None);
        state.select_cell(0, 0);
        frame(&mut state, None);
        for (key, cell) in [
            (Key::ArrowDown, (1, 0)),
            (Key::ArrowDown, (2, 0)),
            (Key::ArrowRight, (2, 1)),
            (Key::ArrowUp, (1, 1)),
            (Key::ArrowUp, (0, 1)),
            (Key::ArrowUp, (0, 1)),
            (Key::ArrowLeft, (0, 0)),
            (Key::Tab, (0, 1)),
            (Key::Tab, (0, 2)),
            (Key::Tab, (1, 0)),
            (Key::ArrowDown, (2, 0)),
        ] {
            frame(&mut state, Some(key));
            assert_eq!(state.selected, Some(cell), "after {key:?}");
        }
    }

    #[test]
    fn client_filters() {
        let c = Cell::Text("Akron".into());
        assert!(cell_matches(&c, &f(FilterOp::StartsWith, "ak")));
        assert!(!cell_matches(&c, &f(FilterOp::Equals, "ak")));
        assert!(cell_matches(&Cell::Text("10".into()), &f(FilterOp::Greater, "9")));
        assert!(cell_matches(&Cell::Null, &f(FilterOp::IsNull, "")));
        assert!(!cell_matches(&Cell::Null, &f(FilterOp::NotEquals, "x")));
    }

    #[test]
    fn pasting_a_spreadsheet_block() {
        let rs = rs();
        let (mut state, mut edits) = (GridState::default(), GridEdits::default());
        let editable = [true, true, true];
        let o = GridOptions {
            editable: &editable,
            font_size: 13.0,
            server_sort: None,
            filtered: false,
            table: None,
            session: None,
            width_keys: &[],
        };
        paste(&rs, &mut state, &mut edits, &o, (0, 1), "b\t5\r\n\"two\nlines\"\t\r\n", false);
        assert_eq!(edits.changed[&(0, 1)], Cell::Text("b".into()));
        assert_eq!(edits.changed[&(0, 2)], Cell::Text("5".into()));
        assert_eq!(edits.new_rows, [vec![None, Some(Cell::Text("two\nlines".into())), Some(Cell::Null)]]);
        // A copied header row is skipped; `(Auto)` leaves the column to the server.
        let mut edits = GridEdits::default();
        paste(&rs, &mut state, &mut edits, &o, (0, 0), "id\tname\tn\n\tNULL\tnow()\n", true);
        assert_eq!(edits.new_rows, [vec![None, Some(Cell::Null), Some(Cell::Text("now()".into()))]]);
    }

    #[test]
    fn unchanged_values_are_not_edits() {
        let rs = rs();
        let mut e = GridEdits::default();
        set_value(&rs, &mut e, 0, 0, Some(Cell::Text("1".into())));
        assert!(e.is_empty());
        set_value(&rs, &mut e, 0, 1, Some(Cell::Bytes(b"a".to_vec())));
        assert_eq!(e.changed.len(), 1);
        assert!(e.touches(0, 1) && !e.touches(1, 1));
    }
}
