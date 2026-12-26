//! Data search tab: find text in the data of the whole connection, a
//! database, a table or a column; click a hit to edit its row below.

use crate::i18n::tr;
use std::sync::{Arc, Mutex};

use egui::{Key, RichText};
use egui_extras::{Column, TableBuilder};
use serde::{Deserialize, Serialize};
use sqlvanta_core::db::{CancelToken, Cell};
use sqlvanta_core::engine::{Dialect, Session};
use sqlvanta_core::search::{self, Pattern, Scope, TableHits, Target, TypeGroup, PER_TABLE};
use uuid::Uuid;

use super::table::TableTab;
use super::{AppCtx, Cmd, Selection, ServerHandle, TabStatus, TabView};
use crate::runtime::{self, Task};
use crate::theme;

const PAGE: usize = 20;
/// Hits kept in the list; a search finding more stops there.
const MAX_HITS: usize = 10_000;
const FILE: &str = "search.json";

/// The persisted data type filter.
#[derive(Default, Serialize, Deserialize)]
struct Prefs {
    #[serde(default)]
    skip_types: Vec<TypeGroup>,
}

/// One matching value.
#[derive(Clone)]
struct Hit {
    database: String,
    table: String,
    column: String,
    value: String,
    /// Condition selecting the found rows of this table.
    where_sql: String,
    /// Key (or all) values identifying the row.
    row: Vec<(String, Cell)>,
}

#[derive(Default)]
struct Progress {
    hits: Vec<Hit>,
    done: usize,
    total: usize,
    current: String,
    errors: Vec<String>,
    notes: Vec<String>,
    conn_id: Option<u64>,
}

/// Where to search, as the user restricted it.
#[derive(Clone, Default, PartialEq)]
struct Root {
    database: Option<String>,
    table: Option<String>,
    column: Option<String>,
}

impl Root {
    fn of(s: &Selection) -> Self {
        // A view cannot be searched: take its database.
        let table = s.table.as_ref().filter(|t| !t.1).map(|t| t.0.clone());
        Root { database: s.database.clone(), column: table.as_ref().and(s.column.clone()), table }
    }

    fn label(&self) -> String {
        match (&self.database, &self.table, &self.column) {
            (Some(d), Some(t), Some(c)) => tr!("column {d}.{t}.{c}", d = d, t = t, c = c),
            (Some(d), Some(t), None) => tr!("table {d}.{t}", d = d, t = t),
            (Some(d), None, _) => tr!("database {d}", d = d),
            _ => tr("the whole connection").into(),
        }
    }

    fn scope(&self, picked: &[String], skip: &[TypeGroup]) -> Scope {
        let mut s = Scope { skip_types: skip.to_vec(), ..Default::default() };
        match (&self.database, &self.table) {
            (None, _) => s.databases = picked.to_vec(),
            (Some(d), None) if picked.is_empty() => s.databases = vec![d.clone()],
            (Some(d), None) => s.tables = picked.iter().map(|t| (d.clone(), t.clone())).collect(),
            (Some(d), Some(t)) => {
                s.tables = vec![(d.clone(), t.clone())];
                s.columns = self.column.clone().map(|c| vec![c]).unwrap_or_else(|| picked.to_vec());
            }
        }
        s
    }
}

/// The "click to change" dialog.
struct FilterDialog {
    names: Option<Vec<String>>,
    task: Task<Result<Vec<String>, String>>,
    checked: Vec<bool>,
    types: Vec<bool>,
}

pub struct SearchTab {
    id: Uuid,
    server: ServerHandle,
    text: String,
    regex: bool,
    /// Scope of the last or next search.
    root: Root,
    /// Chosen databases, tables or columns inside `root`; empty = all.
    picked: Vec<String>,
    prefs: Option<Prefs>,
    filter: Option<FilterDialog>,
    progress: Arc<Mutex<Progress>>,
    task: Task<Result<(), String>>,
    cancel: CancelToken,
    searched: bool,
    error: Option<String>,
    page: usize,
    /// Sort column (0..4) and descending.
    sort: Option<(usize, bool)>,
    order: Vec<usize>,
    order_key: (usize, Option<(usize, bool)>),
    selected: Option<usize>,
    grid: Option<TableTab>,
    focus_box: bool,
}

fn literal(d: Dialect, c: &Cell) -> Option<String> {
    let hex = |b: &[u8]| b.iter().map(|b| format!("{b:02X}")).collect::<String>();
    Some(match c {
        // Expressions only occur in pending changes, never in search results.
        Cell::Null | Cell::Expr(_) => return None,
        Cell::Int(i) => i.to_string(),
        Cell::UInt(u) => u.to_string(),
        Cell::Double(f) => f.to_string(),
        Cell::Text(s) => d.text_literal(s),
        Cell::Bytes(b) if d == Dialect::SqlServer => format!("0x{}", hex(b)),
        Cell::Bytes(b) if d == Dialect::Oracle => format!("HEXTORAW('{}')", hex(b)),
        Cell::Bytes(b) => format!("X'{}'", hex(b)),
    })
}

/// Condition selecting one row, for engines where the search expression
/// could not be sent to the server.
fn row_condition(d: Dialect, row: &[(String, Cell)]) -> String {
    let parts: Vec<String> = row
        .iter()
        .map(|(c, v)| match literal(d, v) {
            Some(l) => format!("{} = {l}", d.quote_ident(c)),
            None => format!("{} IS NULL", d.quote_ident(c)),
        })
        .collect();
    parts.join(" AND ")
}

fn hits_of(d: Dialect, t: &Target, keys: &[String], found: TableHits, out: &mut Vec<Hit>) {
    let identity: Vec<usize> = match t.columns.iter().enumerate().filter(|(_, c)| keys.contains(&c.name)).map(|(i, _)| i).collect() {
        v if Vec::is_empty(&v) => (0..t.columns.len()).collect(),
        v => v,
    };
    for r in found.rows {
        let row: Vec<(String, Cell)> =
            identity.iter().filter_map(|&i| Some((t.columns[i].name.clone(), r.values.get(i)?.clone()))).collect();
        let where_sql = found.where_sql.clone().unwrap_or_else(|| row_condition(d, &row));
        for &m in &r.matched {
            if out.len() >= MAX_HITS {
                return;
            }
            let value: String = r.values.get(m).map(|c| c.display()).unwrap_or_default().chars().take(300).collect();
            out.push(Hit {
                database: t.database.clone(),
                table: t.table.clone(),
                column: t.columns[m].name.clone(),
                value: value.replace(['\n', '\r'], " "),
                where_sql: where_sql.clone(),
                row: row.clone(),
            });
        }
    }
}

async fn search_all(
    session: Arc<Session>,
    scope: Scope,
    pattern: Pattern,
    cancel: CancelToken,
    progress: Arc<Mutex<Progress>>,
    repaint: egui::Context,
) -> Result<(), String> {
    let lock = |p: &Arc<Mutex<Progress>>, f: &mut dyn FnMut(&mut Progress)| {
        if let Ok(mut g) = p.lock() {
            f(&mut g);
        }
        repaint.request_repaint();
    };
    // Its own connection, so Stop can interrupt it without hurting others.
    let mut conn = session.dedicated(0).await.map_err(|e| e.to_string())?;
    let id = conn.id();
    lock(&progress, &mut |p| p.conn_id = Some(id));
    let targets = search::plan(&mut conn, &scope).await.map_err(|e| e.to_string())?;
    lock(&progress, &mut |p| p.total = targets.len());
    let d = session.dialect();
    for t in &targets {
        let full = progress.lock().map(|p| p.hits.len() >= MAX_HITS).unwrap_or(true);
        if cancel.is_cancelled() || full {
            break;
        }
        let name = format!("{}.{}", t.database, t.table);
        lock(&progress, &mut |p| p.current = name.clone());
        match search::search_table(&mut conn, t, &pattern, PER_TABLE, &cancel).await {
            Ok(found) => {
                let keys =
                    if found.rows.is_empty() { Vec::new() } else { conn.primary_key(&t.database, &t.table).await.unwrap_or_default() };
                let truncated = found.truncated;
                let mut new = Vec::new();
                hits_of(d, t, &keys, found, &mut new);
                lock(&progress, &mut |p| {
                    let room = MAX_HITS.saturating_sub(p.hits.len());
                    p.hits.extend(new.drain(..).take(room));
                    if truncated {
                        p.notes.push(tr!(
                            "{name}: only the first {PER_TABLE} matching rows are listed",
                            name = name,
                            PER_TABLE = PER_TABLE
                        ));
                    }
                });
            }
            Err(_) if cancel.is_cancelled() => break,
            Err(e) => lock(&progress, &mut |p| p.errors.push(format!("{name}: {e}"))),
        }
        lock(&progress, &mut |p| p.done += 1);
    }
    Ok(())
}

impl SearchTab {
    pub fn new(server: ServerHandle) -> Self {
        Self {
            id: Uuid::new_v4(),
            server,
            text: String::new(),
            regex: false,
            root: Root::default(),
            picked: Vec::new(),
            prefs: None,
            filter: None,
            progress: Arc::default(),
            task: Task::idle(),
            cancel: CancelToken::new(),
            searched: false,
            error: None,
            page: 0,
            sort: None,
            order: Vec::new(),
            order_key: (0, None),
            selected: None,
            grid: None,
            focus_box: true,
        }
    }

    fn search(&mut self, egui_ctx: &egui::Context) {
        if self.task.is_running() {
            return;
        }
        let pattern = match Pattern::new(&self.text, self.regex) {
            Ok(p) => p,
            Err(e) => {
                self.error = Some(e.to_string());
                return;
            }
        };
        let skip = self.prefs.as_ref().map(|p| p.skip_types.clone()).unwrap_or_default();
        let scope = self.root.scope(&self.picked, &skip);
        self.error = None;
        self.searched = true;
        self.progress = Arc::default();
        self.cancel = CancelToken::new();
        self.order.clear();
        self.order_key = (0, None);
        self.page = 0;
        self.selected = None;
        self.grid = None;
        self.task = runtime::spawn(
            egui_ctx,
            search_all(self.server.session.clone(), scope, pattern, self.cancel.clone(), self.progress.clone(), egui_ctx.clone()),
        );
    }

    fn stop(&mut self) {
        self.cancel.cancel();
        let id = self.progress.lock().ok().and_then(|p| p.conn_id);
        if let Some(id) = id {
            let session = self.server.session.clone();
            runtime::detach(async move {
                let _ = session.cancel(id).await;
            });
        }
    }

    fn open_filter(&mut self, egui_ctx: &egui::Context) {
        let session = self.server.session.clone();
        let root = self.root.clone();
        let task = runtime::spawn(egui_ctx, async move {
            let mut c = session.conn().await.map_err(|e| e.to_string())?;
            let names = match (&root.database, &root.table) {
                (None, _) => c.list_databases().await.map(|d| d.into_iter().map(|d| d.name).collect()),
                (Some(d), None) => c.list_objects(d).await.map(|o| o.tables.into_iter().map(|t| t.name).collect()),
                (Some(d), Some(t)) => c.columns(d, t).await.map(|v| v.into_iter().map(|c| c.name).collect()),
            };
            names.map_err(|e| e.to_string())
        });
        let skip = self.prefs.as_ref().map(|p| p.skip_types.clone()).unwrap_or_default();
        self.filter =
            Some(FilterDialog { names: None, task, checked: Vec::new(), types: TypeGroup::ALL.map(|t| !skip.contains(&t)).to_vec() });
    }

    fn filter_dialog(&mut self, ui: &egui::Ui, ctx: &mut AppCtx) {
        let Some(mut f) = self.filter.take() else { return };
        if let Some(r) = f.task.take() {
            match r {
                Ok(names) => {
                    f.checked = names.iter().map(|n| self.picked.is_empty() || self.picked.contains(n)).collect();
                    f.names = Some(names);
                }
                Err(e) => ctx.toasts.error(e),
            }
        }
        let what = match (&self.root.database, &self.root.table) {
            (None, _) => tr("Databases"),
            (Some(_), None) => tr("Tables"),
            _ => tr("Columns"),
        };
        let (mut ok, mut keep) = (false, true);
        egui::Modal::new(egui::Id::unique(self.id).with("filter")).show(ui.ctx(), |ui| {
            ui.set_width(380.0);
            ui.heading(tr("Search filters"));
            ui.label(RichText::new(tr("Data types")).strong());
            for (on, t) in f.types.iter_mut().zip(TypeGroup::ALL) {
                ui.checkbox(on, crate::i18n::tr_or(t.label()));
            }
            ui.separator();
            ui.label(RichText::new(tr!("{what} in {root}", what = what, root = self.root.label())).strong());
            match &f.names {
                None => {
                    ui.spinner();
                }
                Some(names) => {
                    ui.horizontal(|ui| {
                        if ui.small_button(tr("Select all")).clicked() {
                            f.checked.fill(true);
                        }
                        if ui.small_button(tr("Select none")).clicked() {
                            f.checked.fill(false);
                        }
                    });
                    egui::ScrollArea::vertical().max_height(220.0).auto_shrink([false, true]).show(ui, |ui| {
                        for (on, n) in f.checked.iter_mut().zip(names) {
                            ui.checkbox(on, n);
                        }
                    });
                }
            }
            ui.separator();
            ui.horizontal(|ui| {
                let some = f.types.contains(&true) && (f.names.is_none() || f.checked.contains(&true));
                if ui.add_enabled(some, egui::Button::new("OK")).clicked() {
                    ok = true;
                    keep = false;
                }
                if ui.button(tr("Cancel")).clicked() || ui.input(|i| i.key_pressed(Key::Escape)) {
                    keep = false;
                }
            });
        });
        if ok {
            if let Some(names) = &f.names {
                self.picked = if f.checked.iter().all(|c| *c) {
                    Vec::new()
                } else {
                    names.iter().zip(&f.checked).filter(|(_, on)| **on).map(|(n, _)| n.clone()).collect()
                };
            }
            let skip_types = TypeGroup::ALL.iter().zip(&f.types).filter(|(_, on)| !**on).map(|(t, _)| *t).collect();
            let prefs = Prefs { skip_types };
            if let Ok(json) = serde_json::to_string(&prefs) {
                if let Err(e) = std::fs::write(ctx.data_dir.join(FILE), json) {
                    ctx.toasts.error(tr!("Could not save the search filter: {e}", e = e));
                }
            }
            self.prefs = Some(prefs);
        }
        if keep {
            self.filter = Some(f);
        }
    }

    fn top(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        let running = self.task.is_running();
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.label(tr("Search for"));
            let r = ui.add(
                egui::TextEdit::singleline(&mut self.text)
                    .hint_text(tr("snow leopard   \"a phrase\"   a OR b   +exact   -not   NULL   x'4142'"))
                    .desired_width((ui.available_width() - 330.0).max(160.0)),
            );
            if std::mem::take(&mut self.focus_box) {
                r.request_focus();
            }
            let enter = r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
            if ui.add_enabled(!running, egui::Button::new(tr("Search"))).clicked() || enter {
                self.search(ui.ctx());
            }
            if ui.add_enabled(running, egui::Button::new(tr("Stop"))).clicked() {
                self.stop();
            }
            ui.checkbox(&mut self.regex, tr("Regular expression"));
        });
        ui.horizontal_wrapped(|ui| {
            let mut text = tr!("Searching {root}", root = self.root.label());
            if !self.picked.is_empty() {
                text.push_str(&tr!(" ({count} selected)", count = self.picked.len()));
            }
            let skipped = self.prefs.as_ref().map(|p| p.skip_types.len()).unwrap_or(0);
            if skipped == 0 {
                text.push_str(tr(", all data types"));
            } else {
                text.push_str(&tr!(
                    ", {skipped} of {count} data types",
                    skipped = TypeGroup::ALL.len() - skipped,
                    count = TypeGroup::ALL.len()
                ));
            }
            ui.label(text);
            if ui.add_enabled(!running, egui::Button::new(RichText::new(tr("click to change")).underline()).frame(false)).clicked() {
                self.open_filter(ui.ctx());
            }
        });
        if let Some(e) = &self.error {
            ui.colored_label(theme::danger(), e);
        }
        let _ = ctx;
    }

    fn results(&mut self, ui: &mut egui::Ui) -> Option<Hit> {
        let progress = self.progress.clone();
        let Ok(p) = progress.lock() else { return None };
        let running = self.task.is_running();
        if !self.searched {
            ui.add_space(10.0);
            ui.label(
                RichText::new(tr("Select the connection, a database, a table or a column in the object browser, then search."))
                    .color(theme::muted(ui)),
            );
            return None;
        }
        ui.horizontal(|ui| {
            if running {
                ui.spinner();
                ui.label(tr!("Table {done} of {max}: {current}", done = p.done + 1, max = p.total.max(p.done + 1), current = p.current));
            } else {
                let stopped = if self.cancel.is_cancelled() { tr(" (stopped)") } else { "" };
                ui.label(trn!(
                    "Searched {done} of {total} table{stopped}.",
                    "Searched {done} of {total} tables{stopped}.",
                    p.total,
                    done = p.done,
                    total = p.total,
                    stopped = stopped
                ));
            }
            let limit = if p.hits.len() >= MAX_HITS { tr(" (the limit; narrow the search)") } else { "" };
            ui.label(
                RichText::new(trn!("{count} match{limit}", "{count} matches{limit}", p.hits.len(), count = p.hits.len(), limit = limit))
                    .strong(),
            );
            if !p.errors.is_empty() {
                ui.colored_label(
                    theme::danger(),
                    trn!("{count} table(s) failed", "{count} table(s) failed", p.errors.len(), count = p.errors.len()),
                )
                .on_hover_text(p.errors.join("\n"));
            }
            if !p.notes.is_empty() {
                ui.colored_label(theme::warning(), tr("Some tables have more matches")).on_hover_text(p.notes.join("\n"));
            }
        });
        if p.hits.is_empty() {
            return None;
        }
        if self.order_key != (p.hits.len(), self.sort) {
            self.order_key = (p.hits.len(), self.sort);
            self.order = (0..p.hits.len()).collect();
            if let Some((col, desc)) = self.sort {
                let key = |h: &Hit| [&h.database, &h.table, &h.column, &h.value][col].to_lowercase();
                self.order.sort_by_cached_key(|&i| key(&p.hits[i]));
                if desc {
                    self.order.reverse();
                }
            }
        }
        let pages = self.order.len().div_ceil(PAGE);
        self.page = self.page.min(pages.saturating_sub(1));
        ui.horizontal(|ui| {
            if ui.add_enabled(self.page > 0, egui::Button::new(tr("◀ Previous"))).clicked() {
                self.page -= 1;
            }
            ui.label(tr!("Page {page} of {pages}", page = self.page + 1, pages = pages));
            if ui.add_enabled(self.page + 1 < pages, egui::Button::new(tr("Next ▶"))).clicked() {
                self.page += 1;
            }
        });
        let mut picked = None;
        let start = self.page * PAGE;
        let shown: Vec<usize> = self.order.iter().copied().skip(start).take(PAGE).collect();
        let row_h = ui.text_style_height(&egui::TextStyle::Body) + 6.0;
        TableBuilder::new(ui)
            .id_salt(("hits", self.id))
            .striped(true)
            .column(Column::initial(120.0).at_least(60.0).resizable(true).clip(true))
            .column(Column::initial(140.0).at_least(60.0).resizable(true).clip(true))
            .column(Column::initial(120.0).at_least(60.0).resizable(true).clip(true))
            .column(Column::remainder().clip(true))
            .header(row_h, |mut h| {
                for (i, name) in [tr("Database"), tr("Table"), tr("Column"), tr("Value (click to edit the row)")].iter().enumerate() {
                    h.col(|ui| {
                        let mark = match self.sort {
                            Some((c, false)) if c == i => " ⏶",
                            Some((c, true)) if c == i => " ⏷",
                            _ => "",
                        };
                        if ui.add(egui::Button::new(RichText::new(format!("{name}{mark}")).strong()).frame(false)).clicked() {
                            self.sort = Some((i, self.sort == Some((i, false))));
                        }
                    });
                }
            })
            .body(|body| {
                body.rows(row_h, shown.len(), |mut row| {
                    let i = shown[row.index()];
                    let h = &p.hits[i];
                    row.set_selected(self.selected == Some(i));
                    for s in [&h.database, &h.table, &h.column] {
                        row.col(|ui| {
                            ui.label(s);
                        });
                    }
                    row.col(|ui| {
                        if ui.link(&h.value).clicked() {
                            picked = Some((i, h.clone()));
                        }
                    });
                });
            });
        picked.map(|(i, h)| {
            self.selected = Some(i);
            h
        })
    }
}

impl TabView for SearchTab {
    fn busy(&mut self) -> bool {
        self.task.working()
    }
    fn title(&self) -> String {
        tr("Data Search").into()
    }
    fn tip(&self) -> String {
        tr!("Data search on {name}", name = self.server.name)
    }
    fn icon(&self) -> crate::icons::Icon {
        crate::icons::Icon::Search
    }
    fn server(&self) -> Option<Uuid> {
        Some(self.server.id)
    }
    fn dirty(&self) -> bool {
        self.grid.as_ref().is_some_and(|g| g.dirty())
    }
    fn status(&self) -> TabStatus {
        let message = if self.task.is_running() { tr("Running data search…").into() } else { String::new() };
        TabStatus { message, ..Default::default() }
    }
    fn command(&mut self, cmd: &Cmd, ctx: &mut AppCtx, egui: &egui::Context) -> bool {
        match cmd {
            Cmd::Stop => {
                self.stop();
                true
            }
            Cmd::RunCurrent => {
                self.search(egui);
                true
            }
            Cmd::Save | Cmd::RefreshData | Cmd::NextView | Cmd::ExportResult => {
                self.grid.as_mut().is_some_and(|g| g.command(cmd, ctx, egui))
            }
            _ => false,
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        if self.prefs.is_none() {
            let text = std::fs::read_to_string(ctx.data_dir.join(FILE)).unwrap_or_default();
            self.prefs = Some(serde_json::from_str(&text).unwrap_or_default());
        }
        // The scope follows the object browser until the search starts.
        if !self.task.is_running() {
            let root = Root::of(&ctx.selection);
            if root != self.root {
                self.root = root;
                self.picked.clear();
            }
        }
        if let Some(text) = ui.ctx().data_mut(|d| d.remove_temp::<String>(egui::Id::unique("dev-search"))) {
            self.text = text;
            self.root = Root::of(&ctx.selection);
            self.search(ui.ctx());
        }
        if let Some(Err(e)) = self.task.take() {
            if !self.cancel.is_cancelled() {
                self.error = Some(e);
            }
        }
        self.top(ui, ctx);
        ui.separator();
        if self.grid.is_some() {
            let half = ui.available_height() * 0.45;
            egui::Panel::bottom(ui.scope_id().with(("search-grid", self.id))).resizable(true).default_size(half).min_size(120.0).show(
                ui,
                |ui| {
                    if let Some(g) = &mut self.grid {
                        g.ui(ui, ctx);
                    }
                    ui.allocate_space(ui.available_size());
                },
            );
        }
        let mut clicked = None;
        egui::CentralPanel::default().show(ui, |ui| clicked = self.results(ui));
        if let Some(h) = clicked {
            if self.dirty() {
                ctx.toasts.warn(tr("Save or cancel your changes in the grid first."));
            } else {
                let grid = TableTab::new(self.server.clone(), h.database, h.table, false, PER_TABLE).embedded();
                self.grid = Some(grid.searched(h.where_sql, h.row, h.column, PER_TABLE as u64));
            }
        }
        self.filter_dialog(ui, ctx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_follows_the_selection() {
        let mut s = Selection::default();
        assert_eq!(Root::of(&s).label(), "the whole connection");
        assert_eq!(Root::of(&s).scope(&["a".into()], &[]).databases, ["a"]);
        s.database = Some("d".into());
        assert_eq!(Root::of(&s).scope(&[], &[]).databases, ["d"]);
        assert_eq!(Root::of(&s).scope(&["t".into()], &[]).tables, [("d".into(), "t".into())]);
        s.table = Some(("t".into(), false));
        s.column = Some("c".into());
        assert_eq!(Root::of(&s).scope(&[], &[]).columns, ["c"]);
        s.table = Some(("v".into(), true));
        assert_eq!(Root::of(&s).label(), "database d");
    }

    #[test]
    fn row_conditions_are_escaped() {
        let row = vec![("a".to_string(), Cell::Text("x'y".into())), ("b".into(), Cell::Null), ("c".into(), Cell::Bytes(vec![1, 255]))];
        assert_eq!(row_condition(Dialect::Sqlite, &row), "\"a\" = 'x''y' AND \"b\" IS NULL AND \"c\" = X'01FF'");
        assert!(row_condition(Dialect::SqlServer, &row).ends_with("[c] = 0x01FF"));
    }
}
