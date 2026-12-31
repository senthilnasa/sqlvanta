//! Data view shared by query results and table data: toolbar, grid / form /
//! text modes, filters, find, copying, paging and pending edits.

use crate::i18n::tr;
use std::sync::Arc;

use egui::containers::menu::{MenuButton, MenuConfig};
use egui::{Key, Modifiers, PopupCloseBehavior, RichText, Sense};
use sqlvanta_core::db::data::{BrowseRequest, Filter, FilterOp, RowChange};
use sqlvanta_core::db::edit::{EditKind, TableMeta};
use sqlvanta_core::db::{Cell, ResultSet};
use sqlvanta_core::engine::Session;
use sqlvanta_core::io::export::{export_result, ExportOptions};

use super::cells::{self, Popup};
use super::chart::{self, ChartView};
use super::grid::{self, GridAction, GridEdits, GridOptions, GridState, Local, Rows, TableCtx};
use super::prefs;
use crate::icons::{self, Icon};
use crate::runtime::{self, Task};
use crate::theme;

/// Room the paging controls, refresh and filter need in the toolbar, besides
/// their words.
const PAGING_WIDTH: f32 = 225.0;

/// Width of the words of the paging controls in the language on screen.
fn paging_words(ui: &egui::Ui) -> f32 {
    [tr("Limit rows"), tr("First row"), tr("# of rows")]
        .into_iter()
        .map(|t| {
            egui::WidgetText::from(t).into_galley(ui, Some(egui::TextWrapMode::Extend), f32::INFINITY, egui::TextStyle::Button).size().x
        })
        .sum()
}

#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub enum ViewMode {
    #[default]
    Grid,
    Form,
    Text,
    Chart,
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
    /// The custom filter dialog, and whether it shows its SQL.
    custom: Option<(Vec<Filter>, bool)>,
    /// Text view column widths, for this many rows and columns.
    text: Option<((usize, usize), Vec<usize>)>,
    /// Where the rows can be read about and written to.
    pub session: Option<Arc<Session>>,
    pub target: Option<(String, String)>,
    /// The owner can stop a running load.
    pub stoppable: bool,
    meta: Option<TableMeta>,
    meta_for: Option<(String, String)>,
    meta_task: Task<Result<TableMeta, String>>,
    find: Option<FindBar>,
    copy: Option<(bool, ExportOptions)>,
    sql: Option<String>,
    /// Text being typed in the form view: (row, column, text).
    form_edit: Option<(usize, usize, String)>,
    form_focus: Option<usize>,
    last_row: Option<usize>,
    /// A row with changes was left and waits to be saved.
    due: bool,
    /// What the running save writes.
    sent: Option<GridEdits>,
    /// No editing until the rows are fetched again: the running save moves
    /// rows, or changes what identifies them.
    frozen: bool,
    /// Saved rows are shown as typed; the server's version is to be fetched.
    pub stale: bool,
    /// Choices and picture of the chart view.
    chart: ChartView,
}

#[derive(Default)]
struct FindBar {
    needle: String,
    focus: bool,
    search: bool,
    missed: bool,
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
    /// Stop loading.
    Stop,
    /// Tell the user how an export went.
    Notice(chart::Notice),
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
    /// Why a table of the result is not offered.
    pub locked: Option<&'a str>,
    /// Sort and filters are done by the server with these values.
    pub server: Option<ServerState<'a>>,
    pub paging: Option<Paging>,
    /// Why the paging controls are disabled.
    pub paging_off: Option<&'a str>,
    /// Rows matching on the server, when known.
    pub total: Option<u64>,
    pub busy: bool,
}

impl DataView {
    pub fn dirty(&self) -> bool {
        !self.edits.is_empty()
    }

    /// Nothing is typed or pending that new rows would throw away.
    pub fn idle(&self) -> bool {
        !self.dirty() && !self.grid.busy() && self.form_edit.is_none()
    }

    /// The pending edits are being written. `keyed`: rows are found by key.
    pub fn saving(&mut self, keyed: bool) {
        let e = &self.edits;
        let plain = e.deleted.is_empty() && e.new_rows.is_empty() && !e.changed.values().any(|v| matches!(v, Cell::Expr(_)));
        self.frozen = !(keyed && plain);
        self.sent = Some(e.clone());
    }

    /// The save went through: show it in the rows and keep what was typed
    /// since. False when only fetching the rows again can show it.
    pub fn saved(&mut self, rs: &mut ResultSet) -> bool {
        let sent = self.sent.take().unwrap_or_default();
        self.stale = true;
        if self.frozen {
            return false;
        }
        for (at, value) in sent.changed {
            let Some(cell) = rs.rows.get_mut(at.0).and_then(|r| r.get_mut(at.1)) else { continue };
            let before = std::mem::replace(cell, value);
            match self.edits.changed.get(&at) {
                Some(now) if now == cell => drop(self.edits.changed.remove(&at)),
                Some(_) => {}
                // Set back to the old value in the meantime.
                None => drop(self.edits.changed.insert(at, before)),
            }
        }
        true
    }

    /// Saving or fetching failed: the edits stay as they are.
    pub fn save_failed(&mut self) {
        (self.sent, self.frozen, self.stale) = (None, false, false);
    }

    /// Save after a row with changes was left, unless another one is being
    /// filled in; then once that one is left too.
    fn save_due(&mut self, row: Option<usize>, rows: usize, auto: bool, busy: bool) -> bool {
        if self.last_row.is_some_and(|left| Some(left) != row && self.edits.touches(left, rows)) {
            self.due = true;
        }
        self.last_row = row;
        self.due &= auto && self.dirty();
        let open = row.is_some_and(|r| r >= rows || self.edits.touches(r, rows));
        let now = self.due && !open && !busy && !self.grid.busy() && self.form_edit.is_none();
        self.due &= !now;
        now
    }

    /// Forget edits after new data arrived; keep the cursor, mode and view.
    pub fn reset(&mut self) {
        let old = std::mem::take(self);
        *self = Self {
            grid: old.grid.refreshed(),
            mode: old.mode,
            session: old.session,
            target: old.target,
            stoppable: old.stoppable,
            meta: old.meta,
            meta_for: old.meta_for,
            meta_task: old.meta_task,
            find: old.find,
            chart: old.chart,
            ..Default::default()
        };
    }

    /// Take over the chart of the result this one replaces.
    pub fn carry_chart(&mut self, old: DataView) {
        self.chart = old.chart;
        if old.mode == ViewMode::Chart {
            self.mode = ViewMode::Chart;
        }
    }

    /// Ctrl+F opens the find bar, F3 (`next`) goes to the next match.
    pub fn find(&mut self, next: bool) {
        if let Some(v) = &mut self.grid.viewer {
            v.find(next);
            return;
        }
        let bar = self.find.get_or_insert_with(Default::default);
        if next && !bar.needle.is_empty() {
            bar.search = true;
        } else {
            bar.focus = true;
        }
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
        rs: &Arc<ResultSet>,
        o: &DataOpts,
        copy_menu: &mut dyn FnMut(&mut egui::Ui, &GridState),
    ) -> Vec<DataAct> {
        let mut acts = Vec::new();
        self.load_meta(ui.ctx());
        // The table facts are borrowed by the grid options below.
        let meta = self.meta.take();
        let names = self.names(rs, o);
        let editable: Vec<bool> = (0..rs.columns.len())
            .map(|c| {
                let generated = meta.as_ref().zip(names[c].as_deref()).and_then(|(m, n)| m.column(n)).is_some_and(|k| k.generated);
                o.editable.get(c).copied().unwrap_or(false) && !generated && !self.frozen
            })
            .collect();
        let width_keys: Vec<String> = match (&self.session, &self.target) {
            (Some(s), Some((db, t))) => rs.columns.iter().map(|c| format!("{}|{db}|{t}|{}", s.profile().id, c.name)).collect(),
            _ => Vec::new(),
        };
        let session = self.session.clone();
        let filtered = !self.filters(o).is_empty();
        let opts = GridOptions {
            editable: &editable,
            font_size: o.font_size,
            server_sort: o.server.map(|s| s.0),
            filtered,
            table: meta.as_ref().map(|meta| TableCtx { meta, names: &names }),
            session: session.as_ref(),
            width_keys: &width_keys,
        };
        // A refresh may have left the cursor past the last row.
        let count = rs.rows.len() + self.edits.new_rows.len();
        if let Some((r, c)) = self.grid.selected.filter(|s| s.0 >= count) {
            self.grid.selected = count.checked_sub(1).map(|last| (r.min(last), c));
        }
        self.toolbar(ui, rs, &opts, o, &mut acts, copy_menu);
        self.find_bar(ui, rs, &opts);
        let mut action = None;
        match self.mode {
            ViewMode::Grid => {
                let r = grid::result_grid(ui, o.id.with("grid"), rs, &mut self.grid, &mut self.edits, &opts);
                if let Some((c, multi)) = r.sort_clicked {
                    match o.server {
                        Some((s, _)) => acts.push(DataAct::Sort(toggle_sort(s, rs.columns[c].name.clone(), multi))),
                        None => self.grid.client_sort = toggle_sort(&self.grid.client_sort, c, multi),
                    }
                }
                action = r.action;
            }
            ViewMode::Form => self.form(ui, rs, &opts, o.id, &mut action),
            ViewMode::Text => self.text_view(ui, rs, &opts, &mut action),
            ViewMode::Chart => self.chart_view(ui, rs, o, &mut acts),
        }
        grid::overlays(ui, rs, &mut self.grid, &mut self.edits, &opts);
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
                self.custom = Some((all, false));
            }
            Some(GridAction::ResetFilter) => self.set_filters(o, &mut acts, Vec::new()),
            Some(GridAction::ShowSql) => self.sql = Some(self.filter_sql(o, &self.filters(o))),
            Some(GridAction::Find) => self.find(false),
            Some(GridAction::Export) => acts.push(DataAct::ExportAll),
            Some(GridAction::CopyDialog { selected }) => {
                let remembered = prefs::get(|p| p.copy.clone());
                let start = ExportOptions { csv_delimiter: '\t', ..Default::default() };
                self.copy = Some((selected, remembered.unwrap_or(start)));
            }
            None => {}
        }
        self.custom_dialog(ui, rs, o, &mut acts);
        self.copy_dialog(ui, rs, o.id);
        self.sql_window(ui, o.id);
        self.meta = meta;

        // Save on leaving a row that has changes.
        let row = self.grid.selected.map(|s| s.0);
        if self.save_due(row, rs.rows.len(), prefs::get(|p| p.auto_save), o.busy) {
            acts.push(DataAct::Save);
        }
        acts
    }

    /// The chart of the rows as the grid sorts and filters them.
    fn chart_view(&mut self, ui: &mut egui::Ui, rs: &Arc<ResultSet>, o: &DataOpts, acts: &mut Vec<DataAct>) {
        let order = (self.grid.client_sort.clone(), self.grid.client_filters.clone());
        let mut notes = Vec::new();
        let loaded = rs.rows.len() as u64;
        if o.total.is_some_and(|t| t > loaded) {
            notes.push(tr!(
                "Charts the {loaded} rows of this page, not all {total} of the table.",
                loaded = loaded,
                total = o.total.unwrap_or(0)
            ));
        }
        if self.dirty() {
            notes.push(tr("Unsaved changes are not in the chart.").into());
        }
        let grid = &mut self.grid;
        let edits = GridEdits::default();
        let rows = move || {
            if grid.client_sort.is_empty() && grid.client_filters.is_empty() {
                return None;
            }
            grid.update_order(rs);
            let rows = Rows::new(rs, grid, &edits);
            Some((0..rows.total).map(|v| rows.at(grid, v)).collect())
        };
        let source = chart::Source { rs, order, notes };
        if let Some(n) = self.chart.ui(ui, o.id.with("chart"), source, rows) {
            acts.push(DataAct::Notice(n));
        }
    }

    fn load_meta(&mut self, ctx: &egui::Context) {
        if let Some(r) = self.meta_task.take() {
            // Without the facts the plain text editors still work.
            self.meta = r.ok();
        }
        if self.meta_for != self.target {
            self.meta_for = self.target.clone();
            self.meta = None;
            self.meta_task = Task::idle();
            if let (Some(s), Some((db, t))) = (&self.session, &self.target) {
                let (s, db, t) = (s.clone(), db.clone(), t.clone());
                self.meta_task = runtime::spawn(ctx, async move {
                    let mut c = s.conn().await.map_err(|e| e.to_string())?;
                    c.table_meta(&db, &t).await.map_err(|e| e.to_string())
                });
            }
        }
    }

    /// Table column behind each result column of the target table.
    fn names(&self, rs: &ResultSet, o: &DataOpts) -> Vec<Option<String>> {
        let Some((db, table)) = &self.target else { return vec![None; rs.columns.len()] };
        rs.columns
            .iter()
            .map(|c| {
                if o.server.is_some() {
                    Some(c.name.clone())
                } else {
                    let ours = c.org_table == *table && (c.schema.is_empty() || c.schema == *db);
                    (ours && !c.org_name.is_empty()).then(|| c.org_name.clone())
                }
            })
            .collect()
    }

    /// The statement behind a filtered view, for showing and copying.
    fn filter_sql(&self, o: &DataOpts, filters: &[Filter]) -> String {
        let dialect = self.session.as_ref().map(|s| s.dialect()).unwrap_or_default();
        let filters: Vec<Filter> = filters.iter().filter(|f| !f.column.is_empty()).cloned().collect();
        match (o.server, &self.target) {
            (Some((order, _)), Some((db, table))) => {
                let p = o.paging.filter(|p| p.limit);
                BrowseRequest {
                    db: db.clone(),
                    table: table.clone(),
                    filters,
                    order_by: order.to_vec(),
                    offset: p.map(|p| p.first).unwrap_or(0),
                    limit: p.map(|p| p.rows).unwrap_or(0),
                    ..Default::default()
                }
                .display_sql(dialect)
            }
            _ => {
                let conds: Vec<String> = filters.iter().map(|f| f.condition(dialect)).collect();
                if conds.is_empty() {
                    "-- No filter".into()
                } else {
                    format!("WHERE {}", conds.join("\n  AND "))
                }
            }
        }
    }

    fn sql_window(&mut self, ui: &egui::Ui, id: egui::Id) {
        let Some(sql) = self.sql.clone() else { return };
        let mut open = true;
        egui::Window::new(tr("SQL of the filter")).id(id.with("filter-sql")).open(&mut open).default_size([520.0, 180.0]).show(
            ui.ctx(),
            |ui| {
                if ui.button(tr("Copy")).clicked() {
                    ui.ctx().copy_text(sql.clone());
                }
                egui::ScrollArea::both().show(ui, |ui| {
                    ui.add(egui::Label::new(RichText::new(&sql).monospace()).selectable(true));
                });
            },
        );
        if !open {
            self.sql = None;
        }
    }

    fn find_bar(&mut self, ui: &mut egui::Ui, rs: &ResultSet, opts: &GridOptions) {
        let Some(mut bar) = self.find.take() else { return };
        let mut close = false;
        ui.horizontal(|ui| {
            ui.label(tr("Find in grid"));
            let r = ui.add(egui::TextEdit::singleline(&mut bar.needle).desired_width(220.0));
            if std::mem::take(&mut bar.focus) {
                r.request_focus();
            }
            let enter = r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
            if enter {
                r.request_focus();
            }
            bar.search |= enter || ui.button(tr("Find next")).on_hover_text("F3").clicked();
            close = ui.button(tr("Close")).clicked() || (r.lost_focus() && ui.input(|i| i.key_pressed(Key::Escape)));
            if bar.missed {
                ui.colored_label(theme::warning(), tr("Not found"));
            }
        });
        if std::mem::take(&mut bar.search) {
            bar.missed = !grid::find_next(rs, &mut self.grid, &self.edits, opts, &bar.needle);
        }
        self.find = (!close).then_some(bar);
    }

    fn copy_dialog(&mut self, ui: &egui::Ui, rs: &ResultSet, id: egui::Id) {
        let Some((selected, mut opts)) = self.copy.take() else { return };
        self.grid.update_order(rs);
        let targets = self.grid.targets();
        let all = Rows::new(rs, &self.grid, &self.edits);
        let rows: Vec<usize> = (0..all.total).map(|v| all.at(&self.grid, v)).filter(|r| !selected || targets.contains(r)).collect();
        let mut done = None;
        egui::Modal::new(id.with("copy-dialog")).show(ui.ctx(), |ui| {
            ui.set_width(420.0);
            ui.heading(if selected { tr("Copy selected row(s)") } else { tr("Copy all rows") });
            ui.add_space(6.0);
            crate::export::delimited_ui(ui, &mut opts);
            ui.add_space(8.0);
            ui.label(
                RichText::new(trn!("{count} row(s) to the clipboard", "{count} row(s) to the clipboard", rows.len(), count = rows.len()))
                    .color(theme::muted(ui)),
            );
            ui.horizontal(|ui| {
                if ui.add_enabled(!rows.is_empty(), egui::Button::new(tr("Copy"))).clicked() {
                    done = Some(true);
                }
                if ui.button(tr("Cancel")).clicked() || ui.input(|i| i.key_pressed(Key::Escape)) {
                    done = Some(false);
                }
            });
        });
        match done {
            Some(true) => {
                let keep: Vec<usize> = (0..rs.columns.len()).filter(|c| !self.grid.hidden.contains(c)).collect();
                let data = ResultSet {
                    columns: keep.iter().map(|&c| rs.columns[c].clone()).collect(),
                    rows: rows
                        .iter()
                        .map(|&r| keep.iter().map(|&c| grid::value_at(rs, &self.edits, r, c).unwrap_or(Cell::Null)).collect())
                        .collect(),
                    truncated: false,
                    total_rows: rows.len() as u64,
                };
                let mut out = Vec::new();
                let clip = ExportOptions { charset: "utf-8".into(), csv_bom: false, ..opts.clone() };
                if export_result(&data, &clip, &mut out).is_ok() {
                    ui.ctx().copy_text(String::from_utf8_lossy(&out).into_owned());
                }
                prefs::update(|p| p.copy = Some(opts));
            }
            Some(false) => {}
            None => self.copy = Some((selected, opts)),
        }
    }

    fn toolbar(
        &mut self,
        ui: &mut egui::Ui,
        rs: &ResultSet,
        opts: &GridOptions,
        o: &DataOpts,
        acts: &mut Vec<DataAct>,
        copy_menu: &mut dyn FnMut(&mut egui::Ui, &GridState),
    ) {
        let editable = opts.editable_any();
        let dirty = self.dirty();
        let has_row = self.grid.selected.is_some() || !self.grid.checked.is_empty();
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            if icons::button(ui, Icon::Export, 16.0, true, false, tr("Export all rows as… (Ctrl+Shift+E)")).clicked() {
                acts.push(DataAct::ExportAll);
            }
            ui.menu_button(tr("Copy ⏷"), |ui| copy_menu(ui, &self.grid));
            if !o.sources.is_empty() && self.mode != ViewMode::Chart {
                let label = o.source.and_then(|i| o.sources.get(i)).map(String::as_str).unwrap_or(tr("(Read only)"));
                let list = egui::ComboBox::from_id_salt(o.id.with("source")).selected_text(label).width(150.0).show_ui(ui, |ui| {
                    if ui.selectable_label(o.source.is_none(), tr("(Read only)")).clicked() {
                        acts.push(DataAct::PickSource(None));
                    }
                    for (i, s) in o.sources.iter().enumerate() {
                        if ui.selectable_label(o.source == Some(i), s).clicked() {
                            acts.push(DataAct::PickSource(Some(i)));
                        }
                    }
                });
                if let Some(why) = o.locked {
                    list.response.on_hover_text(why);
                }
            } else if let Some(why) = o.locked.filter(|_| self.mode != ViewMode::Chart) {
                ui.add_enabled(false, egui::Button::new(tr("(Read only)"))).on_disabled_hover_text(why);
            }
            // Row editing belongs to the views that show rows.
            if self.mode != ViewMode::Chart {
                ui.separator();
                if icons::button(ui, Icon::RowAdd, 16.0, editable, false, tr("Insert a new row")).clicked() {
                    grid::add_row(rs, &mut self.grid, &mut self.edits);
                }
                if icons::button(ui, Icon::RowCopy, 16.0, editable && has_row, false, tr("Duplicate the current row")).clicked() {
                    if let Some((r, _)) = self.grid.selected {
                        grid::duplicate_row(rs, &mut self.grid, &mut self.edits, opts, r);
                    }
                }
                if icons::button(ui, Icon::Save, 16.0, dirty && !o.busy, false, tr("Save changes in one transaction (Ctrl+S)")).clicked() {
                    acts.push(DataAct::Save);
                }
                if icons::button(ui, Icon::Trash, 16.0, editable && has_row, false, tr("Delete the selected rows (Del)")).clicked() {
                    let r = self.grid.selected.map(|s| s.0).unwrap_or(usize::MAX);
                    grid::delete_rows(rs, &mut self.grid, &mut self.edits, r);
                }
                if icons::button(ui, Icon::Undo, 16.0, dirty, false, tr("Cancel all changes")).clicked() {
                    self.edits.clear();
                }
                if dirty && ui.small_button("SQL").on_hover_text(tr("Show the statements that Save will run")).clicked() {
                    acts.push(DataAct::PreviewSql);
                }
            }
            ui.separator();
            for (m, i, t) in [
                (ViewMode::Grid, Icon::Grid, tr("Grid view (Ctrl+L)")),
                (ViewMode::Form, Icon::Form, tr("Form view (Ctrl+L)")),
                (ViewMode::Text, Icon::Text, tr("Text view (Ctrl+L)")),
                (ViewMode::Chart, Icon::Chart, tr("Chart view (Ctrl+Shift+G)")),
            ] {
                if icons::button(ui, i, 16.0, true, self.mode == m, t).clicked() {
                    self.mode = m;
                    self.grid.stop_editing();
                }
            }
            if dirty {
                ui.label(
                    RichText::new(trn!(
                        "{edits} unsaved change(s)",
                        "{edits} unsaved change(s)",
                        self.edits.count(),
                        edits = self.edits.count()
                    ))
                    .small()
                    .color(theme::warning()),
                );
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if let Some(p) = o.paging {
                    let shown = rs.rows.len() as u64;
                    // In a narrow window the controls would cover the buttons.
                    if ui.available_width() >= PAGING_WIDTH + paging_words(ui) {
                        self.paging(ui, p, o, shown, acts);
                    } else {
                        let stay = MenuConfig::new().close_behavior(PopupCloseBehavior::CloseOnClickOutside);
                        MenuButton::new(tr("Rows ⏷")).config(stay).ui(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| self.paging(ui, p, o, shown, acts))
                            });
                        });
                    }
                }
                if o.busy {
                    if self.stoppable && ui.small_button(tr("Stop")).on_hover_text(tr("Stop loading")).clicked() {
                        acts.push(DataAct::Stop);
                    }
                    ui.spinner();
                }
                if icons::button(ui, Icon::Refresh, 16.0, !o.busy, false, tr("Refresh (Alt+F5)")).clicked() {
                    acts.push(DataAct::Refresh);
                }
                let filters = self.filters(o);
                let tip = if filters.is_empty() {
                    tr("Filter…").to_string()
                } else {
                    let f: Vec<String> =
                        filters.iter().map(|f| format!("{} {} {}", f.column, crate::i18n::tr_or(f.op.label()), f.value)).collect();
                    tr!("Filter: {tr}\nClick to change, right-click to reset", tr = f.join(tr(" and ")))
                };
                let b = icons::button(ui, Icon::Filter, 16.0, true, !filters.is_empty(), &tip);
                if b.clicked() {
                    let mut f = filters.clone();
                    if f.is_empty() {
                        let c = self.grid.selected.and_then(|(_, c)| rs.columns.get(c)).or(rs.columns.first());
                        f.push(Filter { column: c.map(|c| c.name.clone()).unwrap_or_default(), ..Default::default() });
                    }
                    self.custom = Some((f, false));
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
        let off = o.paging_off.unwrap_or_default();
        let on = off.is_empty();
        ui.add_enabled_ui(on && d.limit, |ui| {
            let r = ui.add(egui::DragValue::new(&mut d.rows).range(1..=1_000_000));
            if done(&r) && d.rows != p.rows {
                go = Some(d);
            }
            ui.label(tr("# of rows"));
            let more = o.total.map(|t| p.first + p.rows < t).unwrap_or(shown >= p.rows);
            if ui.add_enabled(more, egui::Button::new("▶").small()).on_hover_text(tr("Next rows")).clicked() {
                go = Some(Paging { first: p.first + p.rows, ..p });
            }
            let r = ui.add(egui::DragValue::new(&mut d.first).range(0..=u64::MAX));
            if done(&r) && d.first != p.first {
                go = Some(d);
            }
            if ui.add_enabled(p.first > 0, egui::Button::new("◀").small()).on_hover_text(tr("Previous rows")).clicked() {
                go = Some(Paging { first: p.first.saturating_sub(p.rows), ..p });
            }
            ui.label(tr("First row"));
        });
        if ui.add_enabled(on, egui::Checkbox::new(&mut d.limit, tr("Limit rows"))).on_disabled_hover_text(off).changed() {
            go = Some(Paging { first: 0, ..d });
        }
        self.paging_draft = Some((p, d));
        if let Some(g) = go {
            acts.push(DataAct::Page(g));
        }
    }

    fn custom_dialog(&mut self, ui: &egui::Ui, rs: &ResultSet, o: &DataOpts, acts: &mut Vec<DataAct>) {
        let Some((mut list, mut show_sql)) = self.custom.take() else { return };
        list.resize_with(5.max(list.len()), Filter::default);
        let mut result = None;
        egui::Modal::new(o.id.with("custom-filter")).show(ui.ctx(), |ui| {
            ui.heading(tr("Custom filter"));
            ui.add_space(6.0);
            egui::Grid::new("cf").num_columns(3).spacing([8.0, 6.0]).show(ui, |ui| {
                for h in [tr("Field name"), tr("Condition"), tr("Value")] {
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
                    egui::ComboBox::from_id_salt(("cf-o", i)).selected_text(crate::i18n::tr_or(f.op.label())).width(100.0).show_ui(
                        ui,
                        |ui| {
                            for op in FilterOp::ALL {
                                ui.selectable_value(&mut f.op, op, crate::i18n::tr_or(op.label()));
                            }
                        },
                    );
                    ui.add_enabled_ui(f.op.needs_value(), |ui| {
                        ui.add_sized([190.0, ui.spacing().interact_size.y], egui::TextEdit::singleline(&mut f.value));
                    });
                    ui.end_row();
                }
            });
            ui.add_space(8.0);
            ui.checkbox(&mut show_sql, tr("Show the SQL of the filter"));
            if show_sql {
                let sql = self.filter_sql(o, &list);
                ui.add(egui::Label::new(RichText::new(&sql).monospace()).wrap().selectable(true));
                if ui.small_button(tr("Copy SQL")).clicked() {
                    ui.ctx().copy_text(sql);
                }
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button("OK").clicked() || ui.input(|i| i.key_pressed(Key::Enter)) {
                    result = Some(true);
                }
                if ui.button(tr("Cancel")).clicked() || ui.input(|i| i.key_pressed(Key::Escape)) {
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
            None => self.custom = Some((list, show_sql)),
        }
    }

    fn form(&mut self, ui: &mut egui::Ui, rs: &ResultSet, opts: &GridOptions, id: egui::Id, action: &mut Option<GridAction>) {
        self.grid.update_order(rs);
        let rows = Rows::new(rs, &self.grid, &self.edits);
        let shown: Vec<usize> = (0..rs.columns.len()).filter(|c| !self.grid.hidden.contains(c)).collect();
        if rows.total == 0 || shown.is_empty() {
            ui.label(RichText::new(tr("No rows.")).color(theme::muted(ui)));
            if opts.editable_any() && ui.button(tr("Insert new row")).clicked() {
                grid::add_row(rs, &mut self.grid, &mut self.edits);
            }
            return;
        }
        let vis = self.grid.selected.and_then(|(r, _)| rows.position(&self.grid, r)).unwrap_or(0).min(rows.total - 1);
        let r = rows.at(&self.grid, vis);
        let c = self.grid.selected.map(|s| s.1).filter(|c| shown.contains(c)).unwrap_or(shown[0]);
        self.grid.selected = Some((r, c));

        // Keys, when no field is being typed in.
        let mut local = None;
        let mut to = None;
        if ui.memory(|m| m.focused().is_none()) && !self.grid.busy() && ui.is_enabled() {
            let field = shown.iter().position(|x| *x == c).unwrap_or(0);
            let mut go = None;
            ui.input_mut(|i| {
                let mut k = |m, k| i.consume_key(m, k);
                if k(Modifiers::COMMAND, Key::Home) {
                    to = Some(0);
                } else if k(Modifiers::COMMAND, Key::End) {
                    to = Some(rows.total - 1);
                } else if k(Modifiers::NONE, Key::PageUp) || k(Modifiers::NONE, Key::ArrowLeft) {
                    to = Some(vis.saturating_sub(1));
                } else if k(Modifiers::NONE, Key::PageDown) || k(Modifiers::NONE, Key::ArrowRight) {
                    to = Some((vis + 1).min(rows.total - 1));
                } else if k(Modifiers::SHIFT, Key::Tab) || k(Modifiers::NONE, Key::ArrowUp) {
                    go = Some(field.saturating_sub(1));
                } else if k(Modifiers::NONE, Key::Tab) || k(Modifiers::NONE, Key::ArrowDown) {
                    go = Some((field + 1).min(shown.len() - 1));
                } else if k(Modifiers::NONE, Key::Home) {
                    go = Some(0);
                } else if k(Modifiers::NONE, Key::End) {
                    go = Some(shown.len() - 1);
                }
            });
            if let Some(f) = go {
                self.grid.selected = Some((r, shown[f]));
            }
            local = grid::keyboard(ui, rs, &mut self.grid, &mut self.edits, opts).map(|(r, c, w)| ((r, c), w));
        }

        let deleted = self.edits.deleted.contains(&r);
        let height = ui.available_height() - 28.0;
        egui::ScrollArea::vertical().id_salt(id.with("form")).auto_shrink([false, false]).max_height(height).show(ui, |ui| {
            if deleted {
                ui.colored_label(theme::danger(), tr("This row will be deleted when you save."));
            }
            egui::Grid::new(id.with("form-grid")).num_columns(3).striped(true).spacing([8.0, 4.0]).show(ui, |ui| {
                for &c in &shown {
                    let col = &rs.columns[c];
                    ui.label(match (col.primary_key, opts.foreign_key(c).is_some()) {
                        (true, _) => "🔑",
                        (false, true) => "🔗",
                        _ => "",
                    });
                    let here = self.grid.selected == Some((r, c));
                    let tip = opts.column(c).map(|k| k.type_name.clone()).unwrap_or_else(|| col.type_name.clone());
                    let name = ui.selectable_label(here, &col.name).on_hover_text(tip);
                    if name.clicked() || name.secondary_clicked() {
                        self.grid.selected = Some((r, c));
                    }
                    name.context_menu(|ui| {
                        let (a, l) = grid::cell_menu(ui, rs, &mut self.grid, &self.edits, opts, (r, c));
                        *action = a.or(action.take());
                        local = l.map(|l| ((r, c), l)).or(local.take());
                    });
                    ui.horizontal(|ui| self.field(ui, rs, opts, (r, c), &mut local));
                    ui.end_row();
                }
            });
        });
        ui.horizontal(|ui| {
            for (label, target, on, tip) in [
                ("⏮", 0, vis > 0, tr("First record (Ctrl+Home)")),
                ("◀", vis.saturating_sub(1), vis > 0, tr("Previous record (PageUp)")),
                ("▶", vis + 1, vis + 1 < rows.total, tr("Next record (PageDown)")),
                ("⏭", rows.total - 1, vis + 1 < rows.total, tr("Last record (Ctrl+End)")),
            ] {
                if ui.add_enabled(on, egui::Button::new(label)).on_hover_text(crate::icons::keys(tip)).clicked() {
                    to = Some(target);
                }
            }
            ui.label(tr!("Record {vis} of {total}", vis = vis + 1, total = rows.total));
        });
        if let Some(t) = to.filter(|t| *t != vis) {
            let r = rows.at(&self.grid, t);
            self.grid.select_row(r);
        }
        if let Some((at, what)) = local {
            let kind = opts.kind(rs, at.1);
            let plain = !kind.is_long() && !matches!(kind, EditKind::Enum(_) | EditKind::Set(_));
            if plain && matches!(what, Local::Edit | Local::Type(_)) && opts.can_edit(at.1) {
                // The fields of the form are the inline editors.
                let text = match what {
                    Local::Type(t) => t,
                    _ => cells::edit_text(grid::value_at(rs, &self.edits, at.0, at.1).as_ref(), &kind),
                };
                self.form_edit = Some((at.0, at.1, text));
                self.form_focus = Some(at.1);
            } else {
                grid::apply_local(ui, rs, &mut self.grid, &mut self.edits, opts, at, what);
            }
        }
    }

    /// The editor of one field of the form.
    fn field(
        &mut self,
        ui: &mut egui::Ui,
        rs: &ResultSet,
        opts: &GridOptions,
        (r, c): (usize, usize),
        local: &mut Option<((usize, usize), Local)>,
    ) {
        let kind = opts.kind(rs, c);
        let value = grid::value_at(rs, &self.edits, r, c);
        let ed = opts.can_edit(c) && !self.edits.deleted.contains(&r);
        let nullable = opts.column(c).map(|k| k.nullable).unwrap_or(!rs.columns[c].not_null);
        let null = value.as_ref().map(Cell::is_null).unwrap_or(true);
        let hint = match value {
            None => grid::untouched_label(rs, opts, c),
            _ => "(NULL)".into(),
        };
        let width = (ui.available_width() - 130.0).clamp(120.0, 620.0);
        let shown = value.as_ref().filter(|v| !v.is_null()).map(|v| cells::label(v, &kind)).unwrap_or_else(|| hint.clone());
        let mut set = None;
        match &kind {
            EditKind::Enum(values) => {
                ui.add_enabled_ui(ed, |ui| {
                    egui::ComboBox::from_id_salt(("form-enum", c)).width(width.min(260.0)).selected_text(shown).show_ui(ui, |ui| {
                        if nullable && ui.selectable_label(null, "(NULL)").clicked() {
                            set = Some(Cell::Null);
                        }
                        let now = value.as_ref().and_then(Cell::as_text);
                        for v in values {
                            if ui.selectable_label(now.as_ref() == Some(v), v).clicked() {
                                set = Some(Cell::Text(v.clone()));
                            }
                        }
                    });
                });
            }
            EditKind::Set(values) => {
                let now = value.as_ref().and_then(Cell::as_text).unwrap_or_default();
                for v in values {
                    let mut on = now.split(',').any(|x| x == v);
                    if ui.add_enabled(ed, egui::Checkbox::new(&mut on, v)).changed() {
                        let picked: Vec<&str> = values
                            .iter()
                            .filter(|x| if *x == v { on } else { now.split(',').any(|n| n == x.as_str()) })
                            .map(String::as_str)
                            .collect();
                        set = Some(Cell::Text(picked.join(",")));
                    }
                }
            }
            _ if kind.is_long() || matches!(&value, Some(Cell::Bytes(b)) if b.len() > 64) => {
                let preview: String = shown.chars().take(80).collect();
                ui.label(RichText::new(preview).monospace());
                if ui.button(if ed { tr("Edit value…") } else { tr("View value…") }).clicked() {
                    *local = Some(((r, c), Local::View));
                }
            }
            _ => {
                let typing = self.form_edit.as_ref().is_some_and(|e| (e.0, e.1) == (r, c));
                let original = cells::edit_text(value.as_ref(), &kind);
                let mut buf = match &self.form_edit {
                    Some(e) if typing => e.2.clone(),
                    _ => original.clone(),
                };
                let te = if buf.contains('\n') || buf.len() > 120 {
                    egui::TextEdit::multiline(&mut buf).desired_rows(3)
                } else {
                    egui::TextEdit::singleline(&mut buf)
                };
                let te = te.id(egui::Id::unique("form-field").with((r, c))).font(egui::FontId::monospace(opts.font_size));
                let te = te.desired_width(width).interactive(ed);
                let te = if null { te.hint_text(hint) } else { te };
                let resp = ui.add(te);
                if self.form_focus == Some(c) {
                    self.form_focus = None;
                    resp.request_focus();
                }
                if resp.has_focus() || resp.gained_focus() {
                    self.grid.selected = Some((r, c));
                }
                // Kept as typed while the field has the keyboard; the value
                // follows, so that Ctrl+S saves what is on screen.
                if ed && (resp.changed() || (resp.lost_focus() && typing && buf != original)) {
                    let v = cells::parse(&buf, &kind, opts.dialect(), true);
                    grid::set_value(rs, &mut self.edits, r, c, Some(v));
                    self.form_edit = Some((r, c, buf.clone()));
                }
                if resp.lost_focus() {
                    self.form_edit = None;
                }
                resp.context_menu(|ui| {
                    let (_, l) = grid::cell_menu(ui, rs, &mut self.grid, &self.edits, opts, (r, c));
                    *local = l.map(|l| ((r, c), l)).or(local.take());
                });
                if matches!(kind, EditKind::Date | EditKind::DateTime)
                    && ui.add_enabled(ed, egui::Button::new("⏷")).on_hover_text(tr("Calendar")).clicked()
                {
                    self.grid.popup = Some(Popup::calendar((r, c), resp.rect, nullable, &kind, value.as_ref()));
                }
            }
        }
        if opts.foreign_key(c).is_some()
            && ui.add_enabled(ed, egui::Button::new("…")).on_hover_text(crate::icons::keys(tr("Foreign key lookup (Ctrl+Space)"))).clicked()
        {
            *local = Some(((r, c), Local::Lookup));
        }
        if nullable {
            let mut is_null = null && value.is_some();
            if ui.add_enabled(ed, egui::Checkbox::new(&mut is_null, "NULL")).changed() {
                set = Some(if is_null { Cell::Null } else { Cell::Text(String::new()) });
            }
        }
        if let Some(v) = set {
            self.form_edit = None;
            grid::set_value(rs, &mut self.edits, r, c, Some(v));
        }
    }

    fn text_view(&mut self, ui: &mut egui::Ui, rs: &ResultSet, opts: &GridOptions, action: &mut Option<GridAction>) {
        self.grid.update_order(rs);
        let rows = Rows::new(rs, &self.grid, &self.edits);
        let columns: Vec<usize> = (0..rs.columns.len()).filter(|c| !self.grid.hidden.contains(c)).collect();
        if columns.is_empty() {
            return;
        }
        let text = |g: &GridState, e: &GridEdits, v: usize, c: usize| {
            let value = grid::value_at(rs, e, rows.at(g, v), c);
            let s = match value {
                None => grid::untouched_label(rs, opts, c),
                Some(Cell::Null) => "NULL".into(),
                Some(x) => cells::label(&x, &opts.kind(rs, c)),
            };
            s.replace(['\n', '\r', '\t'], " ")
        };
        let key = (rows.total, columns.len());
        if self.text.as_ref().map(|t| t.0) != Some(key) || !self.edits.is_empty() {
            let widths = columns
                .iter()
                .map(|&c| {
                    let longest = (0..rows.total.min(5000)).map(|v| text(&self.grid, &self.edits, v, c).chars().count()).max();
                    longest.unwrap_or(0).max(rs.columns[c].name.chars().count()).min(200)
                })
                .collect();
            self.text = Some((key, widths));
        }
        let widths = self.text.as_ref().map(|t| t.1.clone()).unwrap_or_default();
        let mut local = grid::keyboard(ui, rs, &mut self.grid, &mut self.edits, opts).map(|(r, c, w)| ((r, c), w));
        let font = egui::FontId::monospace(opts.font_size);
        let char_w = ui.fonts_mut(|f| f.glyph_width(&font, '0'));
        let row_h = opts.font_size + 5.0;
        let width = widths.iter().map(|w| w + 2).sum::<usize>() as f32 * char_w + 8.0;
        let color = ui.visuals().text_color();
        egui::ScrollArea::horizontal().id_salt("text-h").auto_shrink([false, false]).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            let names = columns.iter().map(|&c| rs.columns[c].name.clone()).collect();
            let rules = widths.iter().map(|w| "-".repeat(*w)).collect();
            for header in [names, rules] {
                let (rect, _) = ui.allocate_exact_size(egui::vec2(width, row_h), Sense::hover());
                let line = fixed_line(header, &widths, &[]);
                ui.painter().text(rect.left_center(), egui::Align2::LEFT_CENTER, line, font.clone(), color);
            }
            let numeric: Vec<bool> = columns.iter().map(|&c| rs.columns[c].numeric).collect();
            let mut area = egui::ScrollArea::vertical().id_salt("text-v").auto_shrink([false, false]);
            if let Some(v) = self.grid.take_scroll().and_then(|r| rows.position(&self.grid, r)) {
                let height = ui.available_height();
                area = area.vertical_scroll_offset((v as f32 * row_h - height / 2.0).max(0.0));
            }
            area.show_rows(ui, row_h, rows.total, |ui, range| {
                for v in range {
                    let r = rows.at(&self.grid, v);
                    let (rect, resp) = ui.allocate_exact_size(egui::vec2(width.max(ui.available_width()), row_h), Sense::click());
                    let selection = ui.visuals().selection.bg_fill;
                    if self.grid.selected_rows.contains(&r) {
                        ui.painter().rect_filled(rect, 0.0, selection.gamma_multiply(0.3));
                    }
                    let at = resp.interact_pointer_pos().or(resp.hover_pos());
                    let mut x = rect.left();
                    let mut hit = columns[0];
                    for (i, &c) in columns.iter().enumerate() {
                        let w = (widths[i] + 2) as f32 * char_w;
                        if at.is_some_and(|p| p.x >= x) {
                            hit = c;
                        }
                        if self.grid.selected == Some((r, c)) {
                            let cell = egui::Rect::from_min_size(egui::pos2(x, rect.top()), egui::vec2(w - char_w * 2.0, row_h));
                            ui.painter().rect_filled(cell, 0.0, selection);
                            self.grid.cell_rect = Some(cell);
                        }
                        x += w;
                    }
                    let values = columns.iter().map(|&c| text(&self.grid, &self.edits, v, c)).collect();
                    let tint = match () {
                        _ if self.edits.deleted.contains(&r) => theme::danger(),
                        _ if self.edits.touches(r, rs.rows.len()) => theme::warning(),
                        _ => color,
                    };
                    let line = fixed_line(values, &widths, &numeric);
                    ui.painter().text(rect.left_center(), egui::Align2::LEFT_CENTER, line, font.clone(), tint);
                    if resp.clicked() || resp.secondary_clicked() {
                        if resp.clicked() || !self.grid.selected_rows.contains(&r) {
                            self.grid.selected_rows = [r].into();
                        }
                        self.grid.selected = Some((r, hit));
                        if let Some(f) = ui.memory(|m| m.focused()) {
                            ui.memory_mut(|m| m.surrender_focus(f));
                        }
                    }
                    if resp.double_clicked() {
                        local = Some(((r, hit), Local::Open));
                    }
                    resp.context_menu(|ui| {
                        let c = self.grid.selected.map(|s| s.1).unwrap_or(hit);
                        let (a, l) = grid::cell_menu(ui, rs, &mut self.grid, &self.edits, opts, (r, c));
                        *action = a.or(action.take());
                        local = l.map(|l| ((r, c), l)).or(local.take());
                    });
                }
            });
        });
        if let Some((at, what)) = local {
            grid::apply_local(ui, rs, &mut self.grid, &mut self.edits, opts, at, what);
            // There is no inline editor here.
            grid::inline_to_viewer(rs, &mut self.grid, &self.edits, opts);
        }
    }
}

/// One line of the text view: padded columns, numbers to the right.
fn fixed_line(values: Vec<String>, widths: &[usize], numeric: &[bool]) -> String {
    let parts: Vec<String> = values
        .iter()
        .zip(widths)
        .enumerate()
        .map(|(i, (v, &w))| {
            let v: String = v.chars().take(w).collect();
            if numeric.get(i) == Some(&true) {
                format!("{v:>w$}")
            } else {
                format!("{v:<w$}")
            }
        })
        .collect();
    parts.join("  ")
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

    /// Leaving a changed row saves it once, and never while the next row is
    /// being filled in or another save runs.
    #[test]
    fn leaving_a_row_saves_it() {
        let text = |s: &str| Cell::Text(s.into());
        let mut v = DataView::default();
        assert!(!v.save_due(Some(0), 2, true, false));
        v.edits.changed.insert((0, 1), text("x"));
        assert!(!v.save_due(Some(0), 2, true, false), "still in the row");
        assert!(!v.save_due(Some(1), 2, true, true), "a save is running");
        v.edits.changed.insert((1, 1), text("y"));
        assert!(!v.save_due(Some(1), 2, true, false), "the next row is being changed");
        assert!(v.save_due(None, 2, true, false), "both rows left");
        assert!(!v.save_due(None, 2, true, false), "only once");

        let mut off = DataView::default();
        off.edits.changed.insert((0, 1), text("x"));
        off.save_due(Some(0), 2, false, false);
        assert!(!off.save_due(Some(1), 2, false, false), "switched off");
    }

    /// What is typed while a save runs is neither lost nor saved twice.
    #[test]
    fn typing_during_a_save_is_kept() {
        let text = |s: &str| Cell::Text(s.into());
        let (mut v, mut rs) = (DataView::default(), rs());
        v.edits.changed.insert((0, 1), text("sent"));
        v.saving(true);
        v.edits.changed.insert((1, 1), text("later"));
        assert!(v.saved(&mut rs));
        assert_eq!(rs.rows[0][1], text("sent"));
        assert_eq!(v.edits.changed, [((1, 1), text("later"))].into());
        assert!(v.stale && !v.idle());

        // Undone while it was being saved: the old value is an edit again.
        let mut v = DataView::default();
        v.edits.changed.insert((0, 1), text("other"));
        v.saving(true);
        v.edits.clear();
        v.saved(&mut rs);
        assert_eq!(v.edits.changed, [((0, 1), text("sent"))].into());

        // Rows without a key or new rows: nothing may be typed until reloaded.
        let mut v = DataView::default();
        v.edits.new_rows.push(vec![None, Some(text("n"))]);
        v.saving(true);
        assert!(v.frozen && !v.saved(&mut rs));
        v.reset();
        assert!(!v.frozen && !v.stale);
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
    fn text_lines_and_sort() {
        assert_eq!(fixed_line(vec!["1".into(), "abcdef".into()], &[2, 4], &[true, false]), " 1  abcd");
        assert_eq!(toggle_sort(&[], 1, false), vec![(1, false)]);
        assert_eq!(toggle_sort(&[(1, false)], 1, false), vec![(1, true)]);
        assert_eq!(toggle_sort(&[(1, true)], 1, false), vec![]);
        assert_eq!(toggle_sort(&[(1, true)], 2, true), vec![(1, true), (2, false)]);
    }
}
