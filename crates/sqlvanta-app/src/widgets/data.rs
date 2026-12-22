//! Data view shared by query results and table data: toolbar, grid / form /
//! text modes, filters, paging and pending edits.

use egui::RichText;
use sqlvanta_core::db::data::{Filter, FilterOp, RowChange};
use sqlvanta_core::db::{Cell, ResultSet};

use super::grid::{self, GridAction, GridEdits, GridOptions, GridState};
use crate::icons::{self, Icon};
use crate::theme;

#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub enum ViewMode {
    #[default]
    Grid,
    Form,
    Text,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Paging {
    pub limit: bool,
    pub first: u64,
    pub rows: u64,
}

#[derive(Default)]
pub struct DataView {
    pub grid: GridState,
    pub edits: GridEdits,
    pub mode: ViewMode,
    paging_draft: Option<(Paging, Paging)>,
    custom: Option<Vec<Filter>>,
    text: Option<(usize, String)>,
}

/// What the owner has to do.
#[derive(Debug, Clone, PartialEq)]
pub enum DataAct {
    Save,
    Refresh,
    Page(Paging),
    Filters(Vec<Filter>),
    /// New server-side sort.
    Sort(Vec<(String, bool)>),
    PickSource(Option<usize>),
    PreviewSql,
    ExportAll,
}

/// Sort order and filters applied by the server.
pub type ServerState<'a> = (&'a [(String, bool)], &'a [Filter]);

pub struct DataOpts<'a> {
    pub id: egui::Id,
    pub font_size: f32,
    /// Editable columns of the chosen source (all false = read only).
    pub editable: &'a [bool],
    /// Tables a result can be saved to; empty hides the picker.
    pub sources: &'a [String],
    pub source: Option<usize>,
    /// Sort and filters are done by the server with these values.
    pub server: Option<ServerState<'a>>,
    pub paging: Option<Paging>,
    /// Rows matching on the server, when known.
    pub total: Option<u64>,
    pub busy: bool,
}

impl DataView {
    pub fn dirty(&self) -> bool {
        !self.edits.is_empty()
    }

    /// Forget selections and edits after new data arrived; keep the mode.
    pub fn reset(&mut self) {
        *self = Self { mode: self.mode, ..Default::default() };
    }

    fn filters(&self, o: &DataOpts) -> Vec<Filter> {
        o.server.map(|s| s.1.to_vec()).unwrap_or_else(|| self.grid.client_filters.clone())
    }

    fn set_filters(&mut self, o: &DataOpts, acts: &mut Vec<DataAct>, f: Vec<Filter>) {
        if o.server.is_some() {
            acts.push(DataAct::Filters(f));
        } else {
            self.grid.client_filters = f;
            self.grid.checked.clear();
            self.text = None;
        }
    }

    pub fn ui(
        &mut self,
        ui: &mut egui::Ui,
        rs: &ResultSet,
        o: &DataOpts,
        copy_menu: &mut dyn FnMut(&mut egui::Ui, &GridState),
    ) -> Vec<DataAct> {
        let mut acts = Vec::new();
        self.toolbar(ui, rs, o, &mut acts, copy_menu);
        let mut action = None;
        match self.mode {
            ViewMode::Grid => {
                let filtered = !self.filters(o).is_empty();
                let opts = GridOptions { editable: o.editable, font_size: o.font_size, server_sort: o.server.map(|s| s.0), filtered };
                let r = grid::result_grid(ui, o.id.with("grid"), rs, &mut self.grid, &mut self.edits, &opts);
                if let Some((c, multi)) = r.sort_clicked {
                    match o.server {
                        Some((s, _)) => acts.push(DataAct::Sort(toggle_sort(s, rs.columns[c].name.clone(), multi))),
                        None => self.grid.client_sort = toggle_sort(&self.grid.client_sort, c, multi),
                    }
                }
                action = r.action;
            }
            ViewMode::Form => self.form(ui, rs, o),
            ViewMode::Text => self.text_view(ui, rs),
        }
        match action {
            Some(GridAction::InsertRow) => grid::add_row(rs, &mut self.grid, &mut self.edits),
            Some(GridAction::Save) => acts.push(DataAct::Save),
            Some(GridAction::Discard) => self.edits.clear(),
            Some(GridAction::Unsort) => {
                if o.server.is_some() {
                    acts.push(DataAct::Sort(Vec::new()));
                } else {
                    self.grid.client_sort.clear();
                }
            }
            Some(GridAction::Filter(f)) => {
                // Narrow an existing filter further, replacing the same column.
                let mut all = self.filters(o);
                all.retain(|x| x.column != f.column);
                all.push(f);
                self.set_filters(o, &mut acts, all);
            }
            Some(GridAction::CustomFilter(f)) => {
                let mut all = self.filters(o);
                all.push(f);
                self.custom = Some(all);
            }
            Some(GridAction::ResetFilter) => self.set_filters(o, &mut acts, Vec::new()),
            Some(GridAction::Export) => acts.push(DataAct::ExportAll),
            None => {}
        }
        self.custom_dialog(ui, rs, o, &mut acts);
        acts
    }

    fn toolbar(
        &mut self,
        ui: &mut egui::Ui,
        rs: &ResultSet,
        o: &DataOpts,
        acts: &mut Vec<DataAct>,
        copy_menu: &mut dyn FnMut(&mut egui::Ui, &GridState),
    ) {
        let editable = o.editable.iter().any(|e| *e);
        let dirty = self.dirty();
        let has_row = self.grid.selected.is_some() || !self.grid.checked.is_empty();
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            if icons::button(ui, Icon::Export, 16.0, true, false, "Export all rows as… (Ctrl+Shift+E)").clicked() {
                acts.push(DataAct::ExportAll);
            }
            ui.menu_button("Copy ⏷", |ui| copy_menu(ui, &self.grid));
            if !o.sources.is_empty() {
                let label = o.source.and_then(|i| o.sources.get(i)).map(String::as_str).unwrap_or("(Read only)");
                egui::ComboBox::from_id_salt(o.id.with("source")).selected_text(label).width(150.0).show_ui(ui, |ui| {
                    if ui.selectable_label(o.source.is_none(), "(Read only)").clicked() {
                        acts.push(DataAct::PickSource(None));
                    }
                    for (i, s) in o.sources.iter().enumerate() {
                        if ui.selectable_label(o.source == Some(i), s).clicked() {
                            acts.push(DataAct::PickSource(Some(i)));
                        }
                    }
                });
            }
            ui.separator();
            if icons::button(ui, Icon::RowAdd, 16.0, editable, false, "Insert a new row").clicked() {
                grid::add_row(rs, &mut self.grid, &mut self.edits);
            }
            if icons::button(ui, Icon::RowCopy, 16.0, editable && has_row, false, "Duplicate the current row").clicked() {
                if let Some((r, _)) = self.grid.selected {
                    grid::duplicate_row(rs, &mut self.grid, &mut self.edits, r);
                }
            }
            if icons::button(ui, Icon::Save, 16.0, dirty && !o.busy, false, "Save changes in one transaction (Ctrl+S)").clicked() {
                acts.push(DataAct::Save);
            }
            if icons::button(ui, Icon::Trash, 16.0, editable && has_row, false, "Delete the selected rows (Del)").clicked() {
                let r = self.grid.selected.map(|s| s.0).unwrap_or(usize::MAX);
                grid::delete_rows(rs, &mut self.grid, &mut self.edits, r);
            }
            if icons::button(ui, Icon::Undo, 16.0, dirty, false, "Cancel all changes").clicked() {
                self.edits.clear();
            }
            if dirty && ui.small_button("SQL").on_hover_text("Show the statements that Save will run").clicked() {
                acts.push(DataAct::PreviewSql);
            }
            ui.separator();
            for (m, i, t) in [
                (ViewMode::Grid, Icon::Grid, "Grid view (Ctrl+L)"),
                (ViewMode::Form, Icon::Form, "Form view (Ctrl+L)"),
                (ViewMode::Text, Icon::Text, "Text view (Ctrl+L)"),
            ] {
                if icons::button(ui, i, 16.0, true, self.mode == m, t).clicked() {
                    self.mode = m;
                }
            }
            if dirty {
                ui.label(RichText::new(format!("{} unsaved change(s)", self.edits.count())).small().color(theme::WARNING));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if let Some(p) = o.paging {
                    self.paging(ui, p, o, rs.rows.len() as u64, acts);
                }
                if o.busy {
                    ui.spinner();
                }
                if icons::button(ui, Icon::Refresh, 16.0, !o.busy, false, "Refresh (Alt+F5)").clicked() {
                    acts.push(DataAct::Refresh);
                }
                let filters = self.filters(o);
                let tip = if filters.is_empty() {
                    "Filter…".to_string()
                } else {
                    let f: Vec<String> = filters.iter().map(|f| format!("{} {} {}", f.column, f.op.label(), f.value)).collect();
                    format!("Filter: {}\nClick to change, right-click to reset", f.join(" and "))
                };
                let b = icons::button(ui, Icon::Filter, 16.0, true, !filters.is_empty(), &tip);
                if b.clicked() {
                    let mut f = filters.clone();
                    if f.is_empty() {
                        let c = self.grid.selected.and_then(|(_, c)| rs.columns.get(c)).or(rs.columns.first());
                        f.push(Filter { column: c.map(|c| c.name.clone()).unwrap_or_default(), ..Default::default() });
                    }
                    self.custom = Some(f);
                }
                if b.secondary_clicked() {
                    self.set_filters(o, acts, Vec::new());
                }
            });
        });
    }

    /// "Limit rows / First row / # of rows", drawn right to left.
    fn paging(&mut self, ui: &mut egui::Ui, p: Paging, o: &DataOpts, shown: u64, acts: &mut Vec<DataAct>) {
        let mut d = match self.paging_draft {
            Some((base, d)) if base == p => d,
            _ => p,
        };
        let mut go = None;
        let done = |r: &egui::Response| r.lost_focus() || r.drag_stopped();
        ui.add_enabled_ui(d.limit, |ui| {
            let r = ui.add(egui::DragValue::new(&mut d.rows).range(1..=1_000_000));
            if done(&r) && d.rows != p.rows {
                go = Some(d);
            }
            ui.label("# of rows");
            let more = o.total.map(|t| p.first + p.rows < t).unwrap_or(shown >= p.rows);
            if ui.add_enabled(more, egui::Button::new("▶").small()).on_hover_text("Next rows").clicked() {
                go = Some(Paging { first: p.first + p.rows, ..p });
            }
            let r = ui.add(egui::DragValue::new(&mut d.first).range(0..=u64::MAX));
            if done(&r) && d.first != p.first {
                go = Some(d);
            }
            if ui.add_enabled(p.first > 0, egui::Button::new("◀").small()).on_hover_text("Previous rows").clicked() {
                go = Some(Paging { first: p.first.saturating_sub(p.rows), ..p });
            }
            ui.label("First row");
        });
        if ui.checkbox(&mut d.limit, "Limit rows").changed() {
            go = Some(Paging { first: 0, ..d });
        }
        self.paging_draft = Some((p, d));
        if let Some(g) = go {
            acts.push(DataAct::Page(g));
        }
    }

    fn custom_dialog(&mut self, ui: &egui::Ui, rs: &ResultSet, o: &DataOpts, acts: &mut Vec<DataAct>) {
        let Some(mut list) = self.custom.take() else { return };
        list.resize_with(5.max(list.len()), Filter::default);
        let mut result = None;
        egui::Modal::new(o.id.with("custom-filter")).show(ui.ctx(), |ui| {
            ui.heading("Custom filter");
            ui.add_space(6.0);
            egui::Grid::new("cf").num_columns(3).spacing([8.0, 6.0]).show(ui, |ui| {
                for h in ["Field name", "Condition", "Value"] {
                    ui.label(h);
                }
                ui.end_row();
                for (i, f) in list.iter_mut().enumerate() {
                    egui::ComboBox::from_id_salt(("cf-c", i)).selected_text(&f.column).width(170.0).show_ui(ui, |ui| {
                        ui.selectable_value(&mut f.column, String::new(), " ");
                        for c in &rs.columns {
                            ui.selectable_value(&mut f.column, c.name.clone(), &c.name);
                        }
                    });
                    egui::ComboBox::from_id_salt(("cf-o", i)).selected_text(f.op.label()).width(100.0).show_ui(ui, |ui| {
                        for op in FilterOp::ALL {
                            ui.selectable_value(&mut f.op, op, op.label());
                        }
                    });
                    ui.add_enabled(f.op.needs_value(), egui::TextEdit::singleline(&mut f.value).desired_width(190.0));
                    ui.end_row();
                }
            });
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button("OK").clicked() || ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    result = Some(true);
                }
                if ui.button("Cancel").clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                    result = Some(false);
                }
            });
        });
        match result {
            Some(true) => {
                list.retain(|f| !f.column.is_empty());
                self.set_filters(o, acts, list);
            }
            Some(false) => {}
            None => self.custom = Some(list),
        }
    }

    fn form(&mut self, ui: &mut egui::Ui, rs: &ResultSet, o: &DataOpts) {
        self.grid.update_order(rs);
        let n_old = self.grid.order().len();
        let total = n_old + self.edits.new_rows.len();
        if total == 0 {
            ui.label(RichText::new("No rows.").color(theme::muted(ui)));
            return;
        }
        let real = |g: &GridState, v: usize| if v >= n_old { rs.rows.len() + v - n_old } else { g.order()[v] };
        let mut vis = self.grid.selected.and_then(|(r, _)| (0..total).find(|v| real(&self.grid, *v) == r)).unwrap_or(0).min(total - 1);
        let r = real(&self.grid, vis);
        let deleted = self.edits.deleted.contains(&r);
        let nav_h = 28.0;
        egui::ScrollArea::vertical().id_salt(o.id.with("form")).auto_shrink([false, false]).max_height(ui.available_height() - nav_h).show(
            ui,
            |ui| {
                if deleted {
                    ui.colored_label(theme::DANGER, "This row will be deleted when you save.");
                }
                egui::Grid::new(o.id.with("form-grid")).num_columns(4).striped(true).spacing([8.0, 4.0]).show(ui, |ui| {
                    for (c, col) in rs.columns.iter().enumerate() {
                        if col.primary_key {
                            icons::show(ui, Icon::Key, 14.0);
                        } else {
                            ui.label("");
                        }
                        ui.label(&col.name).on_hover_text(&col.type_name);
                        let v = grid::value_at(rs, &self.edits, r, c);
                        let ed = o.editable.get(c).copied().unwrap_or(false) && !deleted && !matches!(v, Some(Cell::Bytes(_)));
                        let null = v.as_ref().map(Cell::is_null).unwrap_or(true);
                        let mut s = match &v {
                            Some(b @ Cell::Bytes(_)) => b.display(),
                            v => v.as_ref().and_then(|v| v.as_text()).unwrap_or_default(),
                        };
                        let hint = if v.is_none() { "(default)" } else { "(NULL)" };
                        let te = if s.contains('\n') || s.len() > 120 {
                            egui::TextEdit::multiline(&mut s).desired_rows(3)
                        } else {
                            egui::TextEdit::singleline(&mut s)
                        };
                        let te =
                            te.font(egui::FontId::monospace(o.font_size)).desired_width((ui.available_width() - 90.0).clamp(120.0, 620.0));
                        let te = if null { te.hint_text(hint) } else { te };
                        if ui.add_enabled(ed, te).changed() {
                            grid::set_value(rs, &mut self.edits, r, c, Some(Cell::Text(s)));
                        }
                        let mut is_null = null;
                        if ui.add_enabled(ed && !col.not_null, egui::Checkbox::new(&mut is_null, "NULL")).changed() {
                            let v = if is_null { Cell::Null } else { Cell::Text(String::new()) };
                            grid::set_value(rs, &mut self.edits, r, c, Some(v));
                        }
                        ui.end_row();
                    }
                });
            },
        );
        ui.horizontal(|ui| {
            let mut to = None;
            for (label, target, on) in [
                ("⏮", 0, vis > 0),
                ("◀", vis.saturating_sub(1), vis > 0),
                ("▶", vis + 1, vis + 1 < total),
                ("⏭", total - 1, vis + 1 < total),
            ] {
                if ui.add_enabled(on, egui::Button::new(label)).clicked() {
                    to = Some(target);
                }
            }
            if let Some(t) = to {
                vis = t;
                let r = real(&self.grid, t);
                self.grid.select_row(r);
            }
            ui.label(format!("Record {} of {total}", vis + 1));
        });
    }

    fn text_view(&mut self, ui: &mut egui::Ui, rs: &ResultSet) {
        self.grid.update_order(rs);
        let n = self.grid.order().len();
        if self.text.as_ref().map(|t| t.0) != Some(n) {
            self.text = Some((n, text_table(rs, &self.grid.order()[..n.min(5000)])));
        }
        let t = &self.text.as_ref().unwrap().1;
        egui::ScrollArea::both().auto_shrink([false, false]).show(ui, |ui| {
            ui.add(egui::Label::new(RichText::new(t).monospace()).wrap_mode(egui::TextWrapMode::Extend).selectable(true));
        });
    }
}

fn toggle_sort<K: PartialEq + Clone>(cur: &[(K, bool)], k: K, multi: bool) -> Vec<(K, bool)> {
    let old = cur.iter().find(|s| s.0 == k).map(|s| s.1);
    let mut v: Vec<(K, bool)> = if multi { cur.to_vec() } else { Vec::new() };
    match (old, v.iter().position(|s| s.0 == k)) {
        (None, _) => v.push((k, false)),
        (Some(false), Some(i)) => v[i].1 = true,
        (Some(false), None) => v.push((k, true)),
        (Some(true), Some(i)) => {
            v.remove(i);
        }
        (Some(true), None) => {}
    }
    v
}

/// Fixed-width text, like the command line client without the frame.
pub fn text_table(rs: &ResultSet, rows: &[usize]) -> String {
    let cell = |r: usize, c: usize| rs.rows[r][c].display().replace(['\n', '\r', '\t'], " ");
    let widths: Vec<usize> = (0..rs.columns.len())
        .map(|c| rows.iter().map(|&r| cell(r, c).chars().count()).max().unwrap_or(0).max(rs.columns[c].name.chars().count()).min(200))
        .collect();
    let mut out = String::new();
    let mut push = |vals: Vec<String>, right: bool| {
        let line: Vec<String> = vals
            .iter()
            .enumerate()
            .map(|(c, v)| {
                let w = widths[c];
                if right && rs.columns[c].numeric {
                    format!("{v:>w$}")
                } else {
                    format!("{v:<w$}")
                }
            })
            .collect();
        out.push_str(line.join("  ").trim_end());
        out.push('\n');
    };
    push(rs.columns.iter().map(|c| c.name.clone()).collect(), true);
    push(widths.iter().map(|w| "-".repeat(*w)).collect(), false);
    for &r in rows {
        push((0..rs.columns.len()).map(|c| cell(r, c)).collect(), true);
    }
    out
}

/// Turn pending edits into row changes. `names[c]` is the table column behind
/// result column `c` (`None` = not from this table); `keys` the key columns.
/// With `whole_row` every column identifies the row.
pub fn build_changes(rs: &ResultSet, e: &GridEdits, names: &[Option<String>], keys: &[String], whole_row: bool) -> Vec<RowChange> {
    let key_of = |r: usize| -> Vec<(String, Cell)> {
        names
            .iter()
            .enumerate()
            .filter_map(|(i, n)| n.as_ref().map(|n| (i, n)))
            .filter(|(_, n)| whole_row || keys.contains(n))
            .map(|(i, n)| (n.clone(), rs.rows[r][i].clone()))
            .collect()
    };
    let mut out = Vec::new();
    let mut cells: Vec<(&(usize, usize), &Cell)> = e.changed.iter().filter(|((r, _), _)| !e.deleted.contains(r)).collect();
    cells.sort_by_key(|(k, _)| **k);
    let mut i = 0;
    while i < cells.len() {
        let r = cells[i].0 .0;
        let mut set = Vec::new();
        while i < cells.len() && cells[i].0 .0 == r {
            if let Some(Some(n)) = names.get(cells[i].0 .1) {
                set.push((n.clone(), cells[i].1.clone()));
            }
            i += 1;
        }
        if !set.is_empty() {
            out.push(RowChange::Update { key: key_of(r), set });
        }
    }
    out.extend(e.deleted.iter().map(|&r| RowChange::Delete { key: key_of(r) }));
    for row in &e.new_rows {
        // Untouched cells are left out so the server applies the defaults.
        let values = names.iter().zip(row).filter_map(|(n, v)| Some((n.clone()?, v.clone()?))).collect();
        out.push(RowChange::Insert { values });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlvanta_core::db::ColumnMeta;

    fn rs() -> ResultSet {
        let col = |n: &str, numeric| ColumnMeta {
            name: n.into(),
            org_name: n.into(),
            table: String::new(),
            org_table: String::new(),
            schema: String::new(),
            type_name: String::new(),
            numeric,
            binary: false,
            primary_key: numeric,
            not_null: false,
            auto_increment: false,
            unsigned: false,
        };
        ResultSet {
            columns: vec![col("id", true), col("name", false)],
            rows: vec![vec![Cell::Text("1".into()), Cell::Text("a".into())], vec![Cell::Text("22".into()), Cell::Null]],
            truncated: false,
            total_rows: 2,
        }
    }

    #[test]
    fn untouched_cells_use_defaults() {
        let e = GridEdits { new_rows: vec![vec![None, Some(Cell::Text("x".into()))]], ..Default::default() };
        let names = [Some("id".to_string()), Some("name".to_string())];
        let c = build_changes(&rs(), &e, &names, &["id".into()], false);
        assert_eq!(c, vec![RowChange::Insert { values: vec![("name".into(), Cell::Text("x".into()))] }]);
    }

    #[test]
    fn updates_are_keyed_and_grouped() {
        let mut e = GridEdits::default();
        e.changed.insert((1, 1), Cell::Text("z".into()));
        e.deleted.insert(0);
        let names = [Some("id".to_string()), Some("name".to_string())];
        let c = build_changes(&rs(), &e, &names, &["id".into()], false);
        assert_eq!(c.len(), 2);
        assert!(matches!(&c[0], RowChange::Update { key, set } if key.len() == 1 && set.len() == 1));
        assert!(matches!(&c[1], RowChange::Delete { key } if key[0].1 == Cell::Text("1".into())));
    }

    #[test]
    fn text_and_sort() {
        assert_eq!(text_table(&rs(), &[0, 1]), "id  name\n--  ----\n 1  a\n22  NULL\n");
        assert_eq!(toggle_sort(&[], 1, false), vec![(1, false)]);
        assert_eq!(toggle_sort(&[(1, false)], 1, false), vec![(1, true)]);
        assert_eq!(toggle_sort(&[(1, true)], 1, false), vec![]);
        assert_eq!(toggle_sort(&[(1, true)], 2, true), vec![(1, true), (2, false)]);
    }
}
