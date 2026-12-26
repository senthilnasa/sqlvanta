//! Visual data compare: source and target rows side by side, page by page,
//! with the differing cells highlighted and a direction chosen per row.

use crate::i18n::tr;
use std::collections::BTreeMap;
use std::sync::Arc;

use egui::{Color32, RichText};
use egui_extras::{Column, TableBuilder};
use sqlvanta_core::compare::data::{apply_both, prepare, Direction, Range, RowDiff, RowState, TablePlan};
use sqlvanta_core::compare::sync::{self, JobEnd, SyncJob, SyncReport};
use sqlvanta_core::compare::TableSpec;
use sqlvanta_core::db::CancelToken;
use sqlvanta_core::engine::Session;
use uuid::Uuid;

use super::{confirm, save_text, Ends};
use crate::runtime::{self, Task};
use crate::tabs::AppCtx;
use crate::theme;

/// Where a page starts: after this key (`None` = the beginning).
type Bound = Option<Vec<String>>;

struct Page {
    plan: TablePlan,
    rows: Vec<RowDiff>,
    same: u64,
    /// Starts of this page and of the pages skipped on the way to it.
    bounds: Vec<Bound>,
    next: Bound,
}

struct Request {
    source: Arc<Session>,
    target: Arc<Session>,
    sdb: String,
    tdb: String,
    table: String,
    after: Bound,
    rows: usize,
    hide_similar: bool,
    /// Go on to the next page that has differences.
    skip_identical: bool,
}

async fn load(q: Request) -> Result<Page, String> {
    let e = |e: sqlvanta_core::Error| e.to_string();
    let mut s = q.source.dedicated(0).await.map_err(e)?;
    let mut t = q.target.dedicated(0).await.map_err(e)?;
    prepare(&mut s).await.map_err(e)?;
    prepare(&mut t).await.map_err(e)?;
    s.backslash_escapes().await.map_err(e)?;
    t.backslash_escapes().await.map_err(e)?;
    let spec = TableSpec { table: q.table.clone(), ..Default::default() };
    let plan = TablePlan::load(&mut s, &q.sdb, &mut t, &q.tdb, &spec).await.map_err(e)?;
    let mut after = q.after;
    let mut bounds = Vec::new();
    loop {
        bounds.push(after.clone());
        let upto = plan.next_bound(&mut s, &after, q.rows).await.map_err(e)?;
        let range = Range { after: after.clone(), upto: upto.clone() };
        let chunk = plan.chunk(&mut s, &mut t, &range, true, !q.hide_similar).await.map_err(e)?;
        let differs = chunk.rows.iter().any(|r| r.state != RowState::Same);
        if differs || !q.skip_identical || upto.is_none() {
            return Ok(Page { plan, rows: chunk.rows, same: chunk.same, bounds, next: upto });
        }
        after = upto;
    }
}

pub struct VisualPane {
    tables: Vec<String>,
    tables_task: Task<Result<Vec<String>, String>>,
    tables_for: Option<(Uuid, String)>,
    table: String,
    hide_similar: bool,
    page_rows: usize,
    bounds: Vec<Bound>,
    page: usize,
    current: Option<Page>,
    task: Task<Result<Page, String>>,
    choices: BTreeMap<String, (RowDiff, Direction)>,
    preview: bool,
    ask_apply: bool,
    ask_table: Option<Direction>,
    apply: Task<Result<(), String>>,
    whole: Task<Result<SyncReport, String>>,
    message: Option<Result<String, String>>,
    refresh: Option<(Uuid, String)>,
    reload: bool,
}

impl Default for VisualPane {
    fn default() -> Self {
        Self {
            tables: Vec::new(),
            tables_task: Task::idle(),
            tables_for: None,
            table: String::new(),
            hide_similar: true,
            page_rows: 200,
            bounds: vec![None],
            page: 0,
            current: None,
            task: Task::idle(),
            choices: BTreeMap::new(),
            preview: false,
            ask_apply: false,
            ask_table: None,
            apply: Task::idle(),
            whole: Task::idle(),
            message: None,
            refresh: None,
            reload: false,
        }
    }
}

/// What the arrows mean for a row, as shown in the grid.
fn action_label(d: Option<Direction>) -> &'static str {
    match d {
        None => tr("skip"),
        Some(Direction::ToTarget) => tr("-> target"),
        Some(Direction::ToSource) => tr("<- source"),
    }
}

/// skip, then to the target, then to the source.
fn next_direction(d: Option<Direction>) -> Option<Direction> {
    match d {
        None => Some(Direction::ToTarget),
        Some(Direction::ToTarget) => Some(Direction::ToSource),
        Some(Direction::ToSource) => None,
    }
}

impl VisualPane {
    pub fn take_refresh(&mut self) -> Option<(Uuid, String)> {
        self.refresh.take()
    }

    pub fn working(&mut self) -> bool {
        self.apply.working() || self.whole.working()
    }

    /// Show a table (from the data sync wizard).
    pub fn open(&mut self, table: &str) {
        self.table = table.to_string();
        self.restart();
        self.reload = true;
    }

    fn restart(&mut self) {
        self.bounds = vec![None];
        self.page = 0;
        self.current = None;
        self.choices.clear();
        self.message = None;
    }

    fn load_page(&mut self, egui_ctx: &egui::Context, ctx: &AppCtx, ends: &Ends, page: usize, skip_identical: bool) {
        let Some((source, target)) = ends.sessions(ctx) else { return };
        if self.table.is_empty() {
            return;
        }
        self.page = page.min(self.bounds.len() - 1);
        let q = Request {
            source,
            target,
            sdb: ends.source.db.clone(),
            tdb: ends.target.db.clone(),
            table: self.table.clone(),
            after: self.bounds[self.page].clone(),
            rows: self.page_rows,
            hide_similar: self.hide_similar,
            skip_identical,
        };
        self.current = None;
        self.task = runtime::spawn(egui_ctx, load(q));
    }

    fn poll(&mut self, ends: &Ends) {
        if let Some(r) = self.tables_task.take() {
            match r {
                Ok(t) => self.tables = t,
                Err(e) => self.message = Some(Err(e)),
            }
        }
        if let Some(r) = self.task.take() {
            match r {
                Ok(p) => {
                    self.bounds.truncate(self.page + 1);
                    self.page += p.bounds.len() - 1;
                    self.bounds.extend(p.bounds.iter().skip(1).cloned());
                    if p.next.is_some() {
                        self.bounds.push(p.next.clone());
                    }
                    self.current = Some(p);
                }
                Err(e) => self.message = Some(Err(e)),
            }
        }
        if let Some(r) = self.apply.take() {
            self.message = Some(r.map(|()| {
                trn!("{count} row(s) synchronized.", "{count} row(s) synchronized.", self.choices.len(), count = self.choices.len())
            }));
            if matches!(self.message, Some(Ok(_))) {
                self.choices.clear();
                self.reload = true;
                self.refresh = Some((ends.target.server, ends.target.db.clone()));
            }
        }
        if let Some(r) = self.whole.take() {
            self.message = Some(r.and_then(|r| {
                let t = r.tables.into_iter().next().ok_or_else(|| tr("Nothing was done").to_string())?;
                match t.errors.first() {
                    Some(e) => Err(e.clone()),
                    None => Ok(tr!(
                        "{table}: {inserted} inserted, {updated} updated, {deleted} deleted. {note}",
                        table = t.table,
                        inserted = t.inserted,
                        updated = t.updated,
                        deleted = t.deleted,
                        note = t.note
                    )),
                }
            }));
            self.choices.clear();
            self.reload = true;
            self.refresh = Some((ends.target.server, ends.target.db.clone()));
        }
    }

    fn busy(&self) -> bool {
        self.task.is_running() || self.apply.is_running() || self.whole.is_running()
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx, ends: &mut Ends, autorun: bool) {
        let egui_ctx = ui.ctx().clone();
        self.poll(ends);
        if ends.ui(ui, ctx, |_| true) {
            self.restart();
        }
        let source = (ends.source.server, ends.source.db.clone());
        if !ends.source.db.is_empty() && self.tables_for.as_ref() != Some(&source) && !self.tables_task.is_running() {
            if let Some((s, _)) = ends.sessions(ctx) {
                self.tables_for = Some(source);
                let db = ends.source.db.clone();
                self.tables_task = runtime::spawn(&egui_ctx, async move {
                    let mut c = s.conn().await.map_err(|e| e.to_string())?;
                    let o = c.list_objects(&db).await.map_err(|e| e.to_string())?;
                    Ok(o.tables.into_iter().map(|t| t.name).collect())
                });
            }
        }
        if autorun && self.table.is_empty() {
            self.table = "items".into();
            self.reload = true;
        }
        let at = self.tables.iter().position(|t| *t == self.table);
        ui.horizontal(|ui| {
            ui.label(RichText::new(tr("Table")).strong());
            let text = if self.table.is_empty() { tr("Choose table…") } else { self.table.as_str() };
            let mut picked = None;
            egui::ComboBox::from_id_salt("vc_table").selected_text(text).width(220.0).show_ui(ui, |ui| {
                for t in &self.tables {
                    if ui.selectable_label(*t == self.table, t).clicked() {
                        picked = Some(t.clone());
                    }
                }
            });
            if ui.add_enabled(at.is_some_and(|i| i > 0), egui::Button::new(tr("< Previous table"))).clicked() {
                picked = at.map(|i| self.tables[i - 1].clone());
            }
            if ui.add_enabled(at.is_some_and(|i| i + 1 < self.tables.len()), egui::Button::new(tr("Next table >"))).clicked() {
                picked = at.map(|i| self.tables[i + 1].clone());
            }
            if let Some(t) = picked {
                self.open(&t);
            }
            let changed = ui.checkbox(&mut self.hide_similar, tr("Hide similar rows")).changed();
            ui.label(tr("Rows per page"));
            let size = ui.add(egui::DragValue::new(&mut self.page_rows).range(20..=2000));
            if changed || size.drag_stopped() || size.lost_focus() && size.changed() {
                self.bounds = vec![None];
                self.page = 0;
                self.reload = self.current.is_some();
            }
            if ui.add_enabled(ends.ready() && !self.table.is_empty() && !self.busy(), egui::Button::new(tr("⬌ Compare"))).clicked() {
                self.restart();
                self.reload = true;
            }
            if self.busy() {
                ui.spinner();
            }
        });
        if self.reload && ends.ready() && !self.busy() {
            self.reload = false;
            self.load_page(&egui_ctx, ctx, ends, self.page, false);
        }
        match &self.message {
            Some(Ok(m)) => {
                ui.colored_label(theme::success(), m);
            }
            Some(Err(e)) => {
                ui.colored_label(theme::danger(), e);
            }
            None => {}
        }
        if self.current.is_none() {
            return;
        }
        egui::Panel::bottom(egui::Id::unique("vc_actions")).show(ui, |ui| self.actions_ui(ui, ctx, ends));
        egui::CentralPanel::default().show(ui, |ui| self.grid_ui(ui, ctx.dark));
        self.dialogs(&egui_ctx, ctx, ends);
    }

    fn set_page(&mut self, d: Option<Direction>) {
        let Some(p) = &self.current else { return };
        for r in p.rows.iter().filter(|r| r.state != RowState::Same) {
            match d {
                Some(d) => {
                    self.choices.insert(r.key.clone(), (r.clone(), d));
                }
                None => {
                    self.choices.remove(&r.key);
                }
            }
        }
    }

    fn actions_ui(&mut self, ui: &mut egui::Ui, ctx: &AppCtx, ends: &Ends) {
        let Some(p) = &self.current else { return };
        let different = p.rows.iter().filter(|r| r.state != RowState::Same).count();
        let (has_next, same) = (p.next.is_some(), p.same);
        let mut go = None;
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            if ui.add_enabled(self.page > 0, egui::Button::new(tr("< Previous page"))).clicked() {
                go = Some((self.page - 1, false));
            }
            ui.label(tr!("Page {page}: {different} different, {same} similar", page = self.page + 1, different = different, same = same));
            if ui.add_enabled(has_next, egui::Button::new(tr("Next page >"))).clicked() {
                go = Some((self.page + 1, false));
            }
            if ui.add_enabled(has_next, egui::Button::new(tr("Next difference >>"))).clicked() {
                go = Some((self.page + 1, true));
            }
            ui.separator();
            if ui.button(tr("Page -> target")).clicked() {
                self.set_page(Some(Direction::ToTarget));
            }
            if ui.button(tr("Page <- source")).clicked() {
                self.set_page(Some(Direction::ToSource));
            }
            if ui.button(tr("Skip page")).clicked() {
                self.set_page(None);
            }
        });
        let ro = |d| match d {
            Direction::ToTarget => ends.read_only(ctx, &ends.target),
            Direction::ToSource => ends.read_only(ctx, &ends.source),
        };
        ui.horizontal_wrapped(|ui| {
            let n = self.choices.len();
            if ui.add_enabled(n > 0, egui::Button::new(tr("Preview SQL"))).clicked() {
                self.preview = true;
            }
            let blocked = self.choices.values().any(|c| ro(c.1));
            let button = egui::Button::new(
                RichText::new(trn!("Synchronize {n} row(s)…", "Synchronize {n} row(s)…", n, n = n)).color(theme::danger()),
            );
            if ui.add_enabled(n > 0 && !blocked && !self.busy(), button).clicked() {
                self.ask_apply = true;
            }
            ui.separator();
            ui.label(tr("Whole table:"));
            for (d, label) in [(Direction::ToTarget, tr("Make target like source…")), (Direction::ToSource, tr("Make source like target…"))]
            {
                if ui.add_enabled(!ro(d) && !self.busy(), egui::Button::new(label)).clicked() {
                    self.ask_table = Some(d);
                }
            }
        });
        if let Some((page, skip)) = go {
            let egui_ctx = ui.ctx().clone();
            self.load_page(&egui_ctx, ctx, ends, page, skip);
        }
    }

    fn grid_ui(&mut self, ui: &mut egui::Ui, dark: bool) {
        let Some(p) = &self.current else { return };
        if p.rows.is_empty() {
            ui.label(RichText::new(tr("This page has no rows to show. Source and target agree here.")).color(theme::muted(ui)));
            return;
        }
        let highlight = if dark { Color32::from_rgb(0x6b, 0x51, 0x14) } else { Color32::from_rgb(0xff, 0xe2, 0x8a) };
        let columns = &p.plan.columns;
        let keys = &p.plan.key;
        let h = ui.spacing().interact_size.y;
        let mut clicked = None;
        egui::ScrollArea::horizontal().id_salt("vc_scroll").auto_shrink([false, false]).show(ui, |ui| {
            let mut table = TableBuilder::new(ui)
                .id_salt(("vc_grid", &self.table))
                .striped(true)
                .column(Column::exact(86.0))
                .column(Column::exact(86.0));
            for _ in 0..2 {
                table = table.columns(Column::initial(110.0).at_least(50.0).clip(true).resizable(true), columns.len());
                table = table.column(Column::exact(10.0));
            }
            table
                .header(h * 1.7, |mut row| {
                    for t in [tr("Action"), tr("Row")] {
                        row.col(|ui| {
                            ui.strong(t);
                        });
                    }
                    for side in [tr("Source"), tr("Target")] {
                        for (i, c) in columns.iter().enumerate() {
                            row.col(|ui| {
                                ui.vertical(|ui| {
                                    ui.spacing_mut().item_spacing.y = 0.0;
                                    ui.label(RichText::new(if i == 0 { side } else { " " }).small().color(theme::muted(ui)));
                                    ui.strong(if keys.contains(&i) { tr!("{c} (key)", c = c) } else { c.clone() });
                                });
                            });
                        }
                        row.col(|_| {});
                    }
                })
                .body(|body| {
                    body.rows(h, p.rows.len(), |mut row| {
                        let r = &p.rows[row.index()];
                        let choice = self.choices.get(&r.key).map(|c| c.1);
                        row.col(|ui| {
                            if r.state != RowState::Same && ui.button(action_label(choice)).clicked() {
                                clicked = Some((r.key.clone(), next_direction(choice)));
                            }
                        });
                        row.col(|ui| {
                            let (text, colour) = match r.state {
                                RowState::OnlySource => ("new", theme::success()),
                                RowState::OnlyTarget => ("extra", theme::danger()),
                                RowState::Different => ("differs", theme::warning()),
                                RowState::Same => ("same", theme::muted(ui)),
                            };
                            ui.colored_label(colour, text);
                        });
                        for side in [&r.source, &r.target] {
                            for i in 0..columns.len() {
                                row.col(|ui| {
                                    let differs = match (&r.source, &r.target) {
                                        (Some(a), Some(b)) => a[i] != b[i],
                                        _ => side.is_some(),
                                    };
                                    if differs && r.state != RowState::Same {
                                        ui.painter().rect_filled(ui.max_rect().expand(1.0), 0.0, highlight);
                                    }
                                    match side.as_ref().map(|v| &v[i]) {
                                        Some(c) if c.is_null() => {
                                            ui.label(RichText::new("NULL").italics().color(theme::muted(ui)));
                                        }
                                        Some(c) => {
                                            let text: String = c.display().chars().take(200).collect();
                                            ui.add(egui::Label::new(text).truncate());
                                        }
                                        None => {}
                                    }
                                });
                            }
                            row.col(|_| {});
                        }
                    });
                });
        });
        if let Some((key, direction)) = clicked {
            match direction {
                Some(d) => {
                    if let Some(r) = p.rows.iter().find(|r| r.key == key) {
                        self.choices.insert(key, (r.clone(), d));
                    }
                }
                None => {
                    self.choices.remove(&key);
                }
            }
        }
    }

    fn statements(&self) -> (Vec<String>, Vec<String>) {
        match &self.current {
            Some(p) => p.plan.statements_for(self.choices.values().map(|c| (&c.0, c.1))),
            None => Default::default(),
        }
    }

    fn dialogs(&mut self, egui_ctx: &egui::Context, ctx: &mut AppCtx, ends: &Ends) {
        if self.preview {
            let (target, source) = self.statements();
            let mut text = String::new();
            let count = |v: &[String], verb: &str| v.iter().filter(|s| s.contains(verb)).count();
            for (name, list) in [(tr("Target"), &target), (tr("Source"), &source)] {
                text.push_str(&format!(
                    "-- {name}: {} insert, {} update, {} delete\n",
                    count(list, "INSERT INTO"),
                    count(list, "UPDATE "),
                    count(list, "DELETE FROM")
                ));
            }
            for (name, list) in [("target", &target), ("source", &source)] {
                if !list.is_empty() {
                    text.push_str(&format!("\n-- Run on the {name}\n{};\n", list.join(";\n")));
                }
            }
            let modal = egui::Modal::new(egui::Id::unique("vc_preview")).show(egui_ctx, |ui| {
                ui.set_width(720.0);
                ui.heading(tr("Preview SQL"));
                egui::ScrollArea::both().max_height(380.0).show(ui, |ui| {
                    let shown: String = text.chars().take(100_000).collect();
                    ui.add(egui::TextEdit::multiline(&mut shown.as_str()).code_editor().desired_width(f32::INFINITY));
                });
                let mut close = false;
                ui.horizontal(|ui| {
                    if ui.button(tr("Copy")).clicked() {
                        ui.ctx().copy_text(text.clone());
                    }
                    if ui.button(tr("Save…")).clicked() {
                        save_text(ctx, "visual_sync.sql", &text);
                    }
                    close = ui.button(tr("Close")).clicked();
                });
                close
            });
            if modal.inner || modal.should_close() {
                self.preview = false;
            }
        }
        if self.ask_apply {
            let (target, source) = self.statements();
            let question = tr!("{count} statement(s) on the target '{db}' and {count2} on the source '{db2}' will be run in a transaction. This cannot be undone.", count = target.len(), db = ends.target.db, count2 = source.len(), db2 = ends.source.db);
            match confirm(egui_ctx, "vc_apply", tr("Synchronize the chosen rows?"), &question, tr("Synchronize")) {
                Some(true) => {
                    self.ask_apply = false;
                    if let Some((s, t)) = ends.sessions(ctx) {
                        self.message = None;
                        self.apply =
                            runtime::spawn(egui_ctx, async move { apply_both(&s, &t, &target, &source).await.map_err(|e| e.to_string()) });
                    }
                }
                Some(false) => self.ask_apply = false,
                None => {}
            }
        }
        if let Some(direction) = self.ask_table {
            let (from, to) = match direction {
                Direction::ToTarget => (&ends.source, &ends.target),
                Direction::ToSource => (&ends.target, &ends.source),
            };
            let question = tr!("Table '{table}' in '{db}' on {name} will be made identical to the one in '{db2}': rows are inserted, updated and DELETED. \
                 This cannot be undone.", table = self.table, db = to.db, name = ends.name(ctx, to), db2 = from.db);
            match confirm(egui_ctx, "vc_table_sync", tr("Synchronize the whole table?"), &question, tr("Synchronize")) {
                Some(true) => {
                    self.ask_table = None;
                    let end = |ep: &super::Endpoint| JobEnd { connection: ends.name(ctx, ep), database: ep.db.clone() };
                    let job = SyncJob {
                        source: end(from),
                        target: end(to),
                        tables: vec![TableSpec { table: self.table.clone(), ..Default::default() }],
                        delete_extra: true,
                        ..Default::default()
                    };
                    if let (Some(a), Some(b)) = (ctx.server(from.server), ctx.server(to.server)) {
                        let (a, b) = (a.session.clone(), b.session.clone());
                        self.message = None;
                        self.whole = runtime::spawn(egui_ctx, async move {
                            sync::run(&a, &b, &job, &CancelToken::new(), |_| {}).await.map_err(|e| e.to_string())
                        });
                    }
                }
                Some(false) => self.ask_table = None,
                None => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_action_cycles() {
        let mut d = None;
        let mut seen = Vec::new();
        for _ in 0..3 {
            d = next_direction(d);
            seen.push(action_label(d));
        }
        assert_eq!(seen, ["-> target", "<- source", "skip"]);
    }
}
