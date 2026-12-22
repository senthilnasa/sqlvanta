//! Virtualized result grid: check boxes, selection, copy, sorting, filtering
//! and inline editing, with one context menu for table data and results.

use std::collections::{BTreeSet, HashMap};

use egui::{Key, RichText, Sense};
use egui_extras::{Column, TableBuilder};
use sqlvanta_core::db::data::{Filter, FilterOp};
use sqlvanta_core::db::{Cell, ResultSet};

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
}

struct Editing {
    row: usize,
    col: usize,
    buf: String,
    /// Text when the editor opened: leaving it untouched changes nothing.
    initial: String,
    first: bool,
}

#[derive(Default)]
pub struct GridState {
    pub selected: Option<(usize, usize)>,
    /// Highlighted rows (click, Shift+click, Ctrl+click).
    pub selected_rows: BTreeSet<usize>,
    /// Rows ticked in the check box column; bulk actions use these first.
    pub checked: BTreeSet<usize>,
    editing: Option<Editing>,
    /// In-memory sort of query results: (column, descending), first key first.
    pub client_sort: Vec<(usize, bool)>,
    /// In-memory filters of query results.
    pub client_filters: Vec<Filter>,
    order: Vec<usize>,
    order_key: Option<OrderKey>,
    /// Full-text value shown in the viewer.
    pub inspect: Option<String>,
    scroll_to: Option<usize>,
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
    Export,
}

#[derive(Default)]
pub struct GridResponse {
    /// Header clicked: column index and whether Shift was held.
    pub sort_clicked: Option<(usize, bool)>,
    pub action: Option<GridAction>,
}

pub struct GridOptions<'a> {
    /// Editable columns (empty = read only).
    pub editable: &'a [bool],
    pub font_size: f32,
    /// Sort done by the server; `None` sorts the rows in memory.
    pub server_sort: Option<&'a [(String, bool)]>,
    /// A filter is active (enables "Reset filter").
    pub filtered: bool,
}

impl GridState {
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

    pub fn select_row(&mut self, r: usize) {
        let c = self.selected.map(|s| s.1).unwrap_or(0);
        self.selected = Some((r, c));
        self.selected_rows = [r].into();
        self.scroll_to = Some(r);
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

fn cell_text(c: &Cell) -> String {
    c.display().chars().take(300).map(|c| if c == '\n' || c == '\r' || c == '\t' { ' ' } else { c }).collect()
}

fn tsv_escape(s: &str) -> String {
    if s.contains('\t') || s.contains('\n') || s.contains('"') {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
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
            out.push_str(&row.iter().map(|c| tsv_escape(&c.as_text().unwrap_or_else(|| "NULL".into()))).collect::<Vec<_>>().join("\t"));
            out.push('\n');
        }
    }
    out
}

/// Filter entries offered for a value, as in `col` = 'value'.
fn quick_filters(col: &str, value: &Cell) -> Vec<Option<(String, Filter)>> {
    let mk = |op, label: String, v: &str| Some((label, Filter { column: col.into(), op, value: v.into() }));
    let Some(v) = value.as_text() else {
        return vec![mk(FilterOp::IsNull, format!("{col} IS NULL"), ""), mk(FilterOp::IsNotNull, format!("{col} IS NOT NULL"), "")];
    };
    let mut s: String = v.chars().take(40).collect();
    if s.len() < v.len() {
        s.push('…');
    }
    vec![
        mk(FilterOp::Equals, format!("{col} = '{s}'"), &v),
        mk(FilterOp::NotEquals, format!("{col} <> '{s}'"), &v),
        None,
        mk(FilterOp::Greater, format!("{col} > '{s}'"), &v),
        mk(FilterOp::Less, format!("{col} < '{s}'"), &v),
        None,
        mk(FilterOp::EndsWith, format!("{col} LIKE '%{s}'"), &v),
        mk(FilterOp::StartsWith, format!("{col} LIKE '{s}%'"), &v),
        mk(FilterOp::Contains, format!("{col} LIKE '%{s}%'"), &v),
    ]
}

/// What the context menu asked for inside the grid.
enum Local {
    CopyCell,
    CopyRows(bool),
    CopyAll,
    View,
    Edit,
    Set(Option<Cell>),
    Delete,
    Duplicate,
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
        ui.label(RichText::new("The statement returned no columns.").color(theme::muted(ui)));
        return resp;
    }
    let can_edit = |c: usize| opts.editable.get(c).copied().unwrap_or(false);
    let editable = opts.editable.iter().any(|e| *e);
    state.update_order(rs);
    let old_rows = state.order.len();
    let total_rows = old_rows + edits.new_rows.len();
    let row_at = |state: &GridState, vis: usize| if vis >= old_rows { rs.rows.len() + vis - old_rows } else { state.order[vis] };

    let mut local: Option<(usize, usize, Local)> = None;
    let mut commit: Option<bool> = None;

    // Keyboard: copy, navigation, delete, F2 / Enter to edit.
    if ui.memory(|m| m.focused().is_none()) && state.editing.is_none() && ui.is_enabled() {
        if let Some((r, c)) = state.selected {
            let (copy, keys) = ui.input(|i| {
                let k = |k| i.key_pressed(k) && i.modifiers.is_none();
                (
                    i.events.iter().any(|e| matches!(e, egui::Event::Copy)),
                    [
                        k(Key::ArrowUp),
                        k(Key::ArrowDown),
                        k(Key::ArrowLeft),
                        k(Key::ArrowRight),
                        k(Key::PageUp),
                        k(Key::PageDown),
                        k(Key::Home),
                        k(Key::End),
                        k(Key::F2) || k(Key::Enter),
                        k(Key::Delete),
                    ],
                )
            });
            if copy {
                let what = if state.targets().len() > 1 { Local::CopyRows(false) } else { Local::CopyCell };
                local = Some((r, c, what));
            }
            let vis = if r >= rs.rows.len() { old_rows + r - rs.rows.len() } else { state.order.iter().position(|x| *x == r).unwrap_or(0) };
            let (mut nv, mut nc) = (vis as isize, c as isize);
            for (on, dr, dc) in [(keys[0], -1, 0), (keys[1], 1, 0), (keys[2], 0, -1), (keys[3], 0, 1), (keys[4], -20, 0), (keys[5], 20, 0)]
            {
                if on {
                    nv += dr;
                    nc += dc;
                }
            }
            if keys[6] {
                nc = 0;
            }
            if keys[7] {
                nc = ncols as isize - 1;
            }
            let nv = nv.clamp(0, total_rows.saturating_sub(1) as isize) as usize;
            let nc = nc.clamp(0, ncols as isize - 1) as usize;
            if (nv, nc) != (vis, c) && total_rows > 0 {
                let nr = row_at(state, nv);
                state.selected = Some((nr, nc));
                state.selected_rows = [nr].into();
                state.scroll_to = Some(nr);
            }
            if keys[8] && can_edit(c) {
                local = Some((r, c, Local::Edit));
            }
            if keys[9] && editable {
                local = Some((r, c, Local::Delete));
            }
        }
    }

    let row_h = opts.font_size + 7.0;
    let mono = egui::FontId::monospace(opts.font_size);
    let muted = theme::muted(ui);
    let changed_bg = theme::WARNING.gamma_multiply(0.25);
    let deleted_bg = theme::DANGER.gamma_multiply(0.25);
    let new_bg = theme::SUCCESS.gamma_multiply(0.20);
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

    let mut table = TableBuilder::new(ui)
        .id_salt(id)
        .striped(false)
        .resizable(true)
        .auto_shrink([false, false])
        .sense(Sense::click())
        .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
        .column(Column::exact(26.0));
    // Size columns from the header and the first rows (monospace ≈ 0.6 em).
    let char_w = opts.font_size * 0.62;
    for (i, c) in rs.columns.iter().enumerate() {
        let longest = rs
            .rows
            .iter()
            .take(200)
            .map(|r| r.get(i).map(|v| cell_text(v).chars().count()).unwrap_or(0))
            .max()
            .unwrap_or(0)
            .max(c.name.chars().count() + 2);
        table = table.column(Column::initial((longest as f32 * char_w + 16.0).clamp(56.0, 420.0)).at_least(36.0).clip(true));
    }
    if let Some(r) = state.scroll_to.take() {
        let vis = if r >= rs.rows.len() { Some(old_rows + r - rs.rows.len()) } else { state.order.iter().position(|x| *x == r) };
        if let Some(v) = vis {
            table = table.scroll_to_row(v, None);
        }
    }

    table
        .header(row_h + 2.0, |mut header| {
            header.col(|ui| {
                head(ui);
                let mut all = !state.order.is_empty() && state.order.iter().all(|r| state.checked.contains(r));
                if ui.add(egui::Checkbox::without_text(&mut all)).on_hover_text("Select all rows").changed() {
                    state.checked = if all { state.order.iter().copied().collect() } else { BTreeSet::new() };
                }
            });
            for (ci, c) in rs.columns.iter().enumerate() {
                let (_, r) = header.col(|ui| {
                    head(ui);
                    if state.selected.map(|s| s.1) == Some(ci) {
                        ui.painter().rect_filled(ui.max_rect(), 0.0, sel_bg.gamma_multiply(0.6));
                    }
                    let desc = match opts.server_sort {
                        Some(s) => s.iter().find(|s| s.0 == c.name).map(|s| s.1),
                        None => state.client_sort.iter().find(|s| s.0 == ci).map(|s| s.1),
                    };
                    let arrow = match desc {
                        Some(true) => " ⏷",
                        Some(false) => " ⏶",
                        None => "",
                    };
                    let key = if c.primary_key { "🔑 " } else { "" };
                    ui.add(
                        egui::Label::new(RichText::new(format!("{key}{}{arrow}", c.name)).strong().font(mono.clone()))
                            .truncate()
                            .selectable(false),
                    );
                });
                let r = r.on_hover_text(format!(
                    "{}{}{}\nClick to sort, Shift+click to sort by several columns",
                    c.type_name,
                    if c.not_null { " NOT NULL" } else { "" },
                    if c.org_table.is_empty() { String::new() } else { format!("\n{}.{}", c.org_table, c.org_name) }
                ));
                if r.clicked() {
                    resp.sort_clicked = Some((ci, r.ctx.input(|i| i.modifiers.shift)));
                }
                r.context_menu(|ui| {
                    if menu_item(ui, true, None, "Sort by this column", "") {
                        resp.sort_clicked = Some((ci, false));
                    }
                    if menu_item(ui, true, None, "Unsort", "") {
                        resp.action = Some(GridAction::Unsort);
                    }
                    ui.separator();
                    if menu_item(ui, true, Some(Icon::Filter), "Custom filter…", "") {
                        let f = Filter { column: c.name.clone(), ..Default::default() };
                        resp.action = Some(GridAction::CustomFilter(f));
                    }
                    if menu_item(ui, opts.filtered, None, "Reset filter", "") {
                        resp.action = Some(GridAction::ResetFilter);
                    }
                    ui.separator();
                    if menu_item(ui, true, Some(Icon::Copy), "Copy column name", "") {
                        ui.ctx().copy_text(c.name.clone());
                    }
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
                    for c in 0..ncols {
                        let (_, cell) = row.col(|ui| {
                            under(ui);
                            ui.add(
                                egui::Label::new(RichText::new("(default)").italics().color(muted.gamma_multiply(0.6)))
                                    .truncate()
                                    .selectable(false),
                            );
                        });
                        if cell.on_hover_text("Click to add a row").clicked() {
                            star = Some(c);
                        }
                    }
                    return;
                }
                let is_new = vis >= old_rows;
                let r = row_at(state, vis);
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
                for c in 0..ncols {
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
                        }
                        if let Some(e) = state.editing.as_mut().filter(|e| e.row == r && e.col == c) {
                            let te = ui.add(
                                egui::TextEdit::singleline(&mut e.buf)
                                    .font(mono.clone())
                                    .margin(egui::Margin::ZERO)
                                    .desired_width(f32::INFINITY),
                            );
                            if e.first {
                                te.request_focus();
                                e.first = false;
                            } else if ui.input(|i| i.key_pressed(Key::Escape)) {
                                commit = Some(false);
                            } else if te.lost_focus() || ui.input(|i| i.key_pressed(Key::Enter)) {
                                commit = Some(true);
                            }
                            return;
                        }
                        let value = value_at(rs, edits, r, c);
                        let rt = match &value {
                            None => RichText::new("(default)").italics().color(muted),
                            Some(Cell::Null) => RichText::new("(NULL)").italics().color(muted),
                            Some(v) => RichText::new(cell_text(v)).font(mono.clone()),
                        };
                        let rt = if deleted { rt.strikethrough() } else { rt };
                        let label = egui::Label::new(rt).truncate().selectable(false);
                        if rs.columns[c].numeric {
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| ui.add(label));
                        } else {
                            ui.add(label);
                        }
                    });
                    if cell.clicked() {
                        let m = cell.ctx.input(|i| i.modifiers);
                        if m.command {
                            if !state.selected_rows.remove(&r) {
                                state.selected_rows.insert(r);
                            }
                        } else if let (true, Some((sr, _))) = (m.shift, state.selected) {
                            let pos = |x: usize| (0..total_rows).find(|v| row_at(state, *v) == x).unwrap_or(vis);
                            let (a, b) = (pos(sr).min(vis), pos(sr).max(vis));
                            let rows: BTreeSet<usize> = (a..=b).map(|v| row_at(state, v)).collect();
                            state.selected_rows = rows;
                        } else {
                            state.selected_rows = [r].into();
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
                        let binary = matches!(value_at(rs, edits, r, c), Some(Cell::Bytes(_)));
                        let what = if can_edit(c) && !deleted && !binary { Local::Edit } else { Local::View };
                        local = Some((r, c, what));
                    }
                    cell.context_menu(|ui| {
                        let dirty = !edits.is_empty();
                        let ed = can_edit(c) && !deleted;
                        if menu_item(ui, editable, Some(Icon::RowAdd), "Insert new row", "") {
                            resp.action = Some(GridAction::InsertRow);
                        }
                        if menu_item(ui, dirty, Some(Icon::Save), "Save changes", "Ctrl+S") {
                            resp.action = Some(GridAction::Save);
                        }
                        let del = if deleted { "Undelete selected row(s)" } else { "Delete selected row(s)" };
                        if menu_item(ui, editable, Some(Icon::Trash), del, "Del") {
                            local = Some((r, c, Local::Delete));
                        }
                        if menu_item(ui, dirty, Some(Icon::Undo), "Cancel changes", "") {
                            resp.action = Some(GridAction::Discard);
                        }
                        ui.separator();
                        if menu_item(ui, ed, None, "Edit cell", "F2") {
                            local = Some((r, c, Local::Edit));
                        }
                        if menu_item(ui, true, None, "View value…", "") {
                            local = Some((r, c, Local::View));
                        }
                        if menu_item(ui, ed, None, "Set to empty string", "") {
                            local = Some((r, c, Local::Set(Some(Cell::Text(String::new())))));
                        }
                        if menu_item(ui, ed, None, "Set to NULL", "") {
                            local = Some((r, c, Local::Set(Some(Cell::Null))));
                        }
                        if menu_item(ui, ed && is_new, None, "Set to default", "") {
                            local = Some((r, c, Local::Set(None)));
                        }
                        ui.separator();
                        let sorted = opts.server_sort.map(|s| !s.is_empty()).unwrap_or(!state.client_sort.is_empty());
                        if menu_item(ui, sorted, None, "Unsort", "") {
                            resp.action = Some(GridAction::Unsort);
                        }
                        ui.separator();
                        let col = &rs.columns[c].name;
                        ui.menu_button("      Filter", |ui| {
                            let v = value_at(rs, edits, r, c).unwrap_or(Cell::Null);
                            for f in quick_filters(col, &v) {
                                match f {
                                    None => {
                                        ui.separator();
                                    }
                                    Some((label, f)) => {
                                        if menu_item(ui, true, None, &label, "") {
                                            resp.action = Some(GridAction::Filter(f));
                                        }
                                    }
                                }
                            }
                            ui.separator();
                            if menu_item(ui, true, Some(Icon::Filter), "Custom filter…", "") {
                                let value = v.as_text().unwrap_or_default();
                                resp.action = Some(GridAction::CustomFilter(Filter { column: col.clone(), op: FilterOp::Equals, value }));
                            }
                            if menu_item(ui, opts.filtered, None, "Reset filter", "") {
                                resp.action = Some(GridAction::ResetFilter);
                            }
                        });
                        ui.separator();
                        if menu_item(ui, true, Some(Icon::Export), "Export all rows as…", "Ctrl+Shift+E") {
                            resp.action = Some(GridAction::Export);
                        }
                        ui.menu_button("      Copy", |ui| {
                            if menu_item(ui, true, None, "Copy cell data", "Ctrl+C") {
                                local = Some((r, c, Local::CopyCell));
                            }
                            if menu_item(ui, true, None, "Copy selected row(s)", "") {
                                local = Some((r, c, Local::CopyRows(false)));
                            }
                            if menu_item(ui, true, None, "Copy selected row(s) with header", "") {
                                local = Some((r, c, Local::CopyRows(true)));
                            }
                            if menu_item(ui, true, None, "Copy all rows", "") {
                                local = Some((r, c, Local::CopyAll));
                            }
                        });
                        if menu_item(ui, editable, Some(Icon::RowCopy), "Duplicate current row", "") {
                            local = Some((r, c, Local::Duplicate));
                        }
                    });
                }
            });
        });
    if let Some(c) = star {
        add_row(rs, state, edits);
        if let Some(sel) = &mut state.selected {
            sel.1 = c;
        }
    }

    if let Some(ok) = commit {
        if let Some(e) = state.editing.take() {
            if ok && e.buf != e.initial {
                set_value(rs, edits, e.row, e.col, Some(Cell::Text(e.buf)));
            }
        }
    }
    if let Some((r, c, what)) = local {
        apply_local(ui, rs, state, edits, r, c, what);
    }
    viewer(ui, id, state);
    resp
}

/// Read-only grid with in-memory sorting and filtering.
pub fn simple_grid(ui: &mut egui::Ui, id: egui::Id, rs: &ResultSet, state: &mut GridState, font_size: f32) {
    let opts = GridOptions { editable: &[], font_size, server_sort: None, filtered: !state.client_filters.is_empty() };
    let r = result_grid(ui, id, rs, state, &mut GridEdits::default(), &opts);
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
        Some(GridAction::Export) => ui.ctx().copy_text(rows_to_tsv(rs, &state.order, true)),
        _ => {}
    }
}

fn apply_local(ui: &egui::Ui, rs: &ResultSet, state: &mut GridState, edits: &mut GridEdits, r: usize, c: usize, what: Local) {
    let text = |edits: &GridEdits| value_at(rs, edits, r, c).and_then(|v| v.as_text());
    match what {
        Local::CopyCell => ui.ctx().copy_text(text(edits).unwrap_or_else(|| "NULL".into())),
        Local::CopyRows(header) => {
            let t = state.targets();
            let rows: Vec<usize> = state.order.iter().copied().filter(|x| t.contains(x) || (t.is_empty() && *x == r)).collect();
            ui.ctx().copy_text(rows_to_tsv(rs, &rows, header));
        }
        Local::CopyAll => ui.ctx().copy_text(rows_to_tsv(rs, &state.order, true)),
        Local::View => {
            state.inspect = Some(match value_at(rs, edits, r, c) {
                Some(Cell::Bytes(b)) => hex_dump(&b),
                Some(v) => v.as_text().unwrap_or_else(|| "NULL".into()),
                None => String::new(),
            })
        }
        Local::Edit => {
            let buf = text(edits).unwrap_or_default();
            state.editing = Some(Editing { row: r, col: c, initial: buf.clone(), buf, first: true });
            state.selected = Some((r, c));
        }
        Local::Set(v) => set_value(rs, edits, r, c, v),
        Local::Delete => delete_rows(rs, state, edits, r),
        Local::Duplicate => duplicate_row(rs, state, edits, r),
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

pub fn duplicate_row(rs: &ResultSet, state: &mut GridState, edits: &mut GridEdits, r: usize) {
    let row = rs.columns.iter().enumerate().map(|(i, c)| if c.auto_increment { None } else { value_at(rs, edits, r, i) }).collect();
    edits.new_rows.push(row);
    state.select_row(rs.rows.len() + edits.new_rows.len() - 1);
}

pub fn add_row(rs: &ResultSet, state: &mut GridState, edits: &mut GridEdits) {
    edits.new_rows.push(vec![None; rs.columns.len()]);
    state.select_row(rs.rows.len() + edits.new_rows.len() - 1);
}

fn hex_dump(b: &[u8]) -> String {
    let mut out = String::new();
    for (i, chunk) in b.chunks(16).take(4096).enumerate() {
        let hex: Vec<String> = chunk.iter().map(|x| format!("{x:02X}")).collect();
        let asc: String = chunk.iter().map(|x| if (32..127).contains(x) { *x as char } else { '.' }).collect();
        out.push_str(&format!("{:08X}  {:<47}  {asc}\n", i * 16, hex.join(" ")));
    }
    out
}

/// Value viewer for long text, JSON and binary data.
pub fn viewer(ui: &egui::Ui, id: egui::Id, state: &mut GridState) {
    let mut open = state.inspect.is_some();
    if let Some(v) = &mut state.inspect {
        egui::Window::new("Value").id(id.with("inspect")).default_size([560.0, 380.0]).collapsible(false).open(&mut open).show(
            ui.ctx(),
            |ui| {
                ui.horizontal(|ui| {
                    if ui.button("Copy").clicked() {
                        ui.ctx().copy_text(v.clone());
                    }
                    if ui.button("Format JSON").clicked() {
                        if let Some(p) =
                            serde_json::from_str::<serde_json::Value>(v).ok().and_then(|j| serde_json::to_string_pretty(&j).ok())
                        {
                            *v = p;
                        }
                    }
                });
                egui::ScrollArea::both().show(ui, |ui| {
                    ui.add(egui::TextEdit::multiline(v).code_editor().desired_width(f32::INFINITY));
                });
            },
        );
    }
    if !open {
        state.inspect = None;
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
    if v.as_text() == rs.rows[r][c].as_text() {
        e.changed.remove(&(r, c));
    } else {
        e.changed.insert((r, c), v);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(op: FilterOp, v: &str) -> Filter {
        Filter { column: "c".into(), op, value: v.into() }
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
    fn hex() {
        assert!(hex_dump(b"Hi\x00").starts_with("00000000  48 69 00"));
    }
}
