//! Foreign key lookup: pick the parent row of a foreign key cell. What is in
//! the cell is searched exactly first, then anywhere in the shown columns.

use crate::i18n::tr;
use std::sync::Arc;

use egui::{Key, RichText, Sense};
use egui_extras::{Column, TableBuilder};
use sqlvanta_core::db::data::{BrowseRequest, Filter, FilterOp, Page};
use sqlvanta_core::db::meta::ForeignKeyInfo;
use sqlvanta_core::db::Cell;
use sqlvanta_core::engine::Session;

use super::prefs;
use crate::runtime::{self, Task};
use crate::theme;

const PAGE: u64 = 50;

struct Found {
    page: Page,
    /// The rows match the search term exactly.
    exact: bool,
}

pub struct Lookup {
    pub row: usize,
    fk: ForeignKeyInfo,
    session: Arc<Session>,
    /// Values already entered in the other columns of the key: `(parent
    /// column, value)`.
    fixed: Vec<(String, String)>,
    search: String,
    /// What the rows on screen were searched with.
    searched: String,
    offset: u64,
    task: Task<Result<Found, String>>,
    result: Option<Result<Found, String>>,
    selected: usize,
    focus: bool,
    scroll: bool,
}

pub enum LookupResult {
    Open,
    Cancel,
    /// Values for the child columns.
    Pick(Vec<(String, Cell)>),
}

impl Lookup {
    pub fn new(
        ctx: &egui::Context,
        row: usize,
        fk: ForeignKeyInfo,
        session: Arc<Session>,
        search: String,
        fixed: Vec<(String, String)>,
    ) -> Self {
        let mut l = Lookup {
            row,
            fk,
            session,
            fixed,
            searched: String::new(),
            search,
            offset: 0,
            task: Task::idle(),
            result: None,
            selected: 0,
            focus: true,
            scroll: false,
        };
        l.load(ctx);
        l
    }

    fn load(&mut self, ctx: &egui::Context) {
        let session = self.session.clone();
        let (db, table) = (self.fk.ref_schema.clone(), self.fk.ref_table.clone());
        let term = self.search.trim().to_string();
        self.searched = self.search.clone();
        let key = self.fk.ref_columns.iter().zip(&self.fk.columns).nth(self.key_index()).map(|c| c.0.clone());
        let filter = |column: String, op, value: String| Filter { column, op, value };
        let fixed: Vec<Filter> = self.fixed.iter().map(|(c, v)| filter(c.clone(), FilterOp::Equals, v.clone())).collect();
        let hidden = prefs::get(|p| p.lookup_hidden.get(&self.memory_key()).cloned().unwrap_or_default());
        let offset = self.offset;
        self.task = runtime::spawn(ctx, async move {
            let mut c = session.conn().await.map_err(|e| e.to_string())?;
            let req = BrowseRequest { db: db.clone(), table: table.clone(), filters: fixed, offset, limit: PAGE, ..Default::default() };
            if !term.is_empty() {
                if let Some(key) = key {
                    let mut exact = req.clone();
                    exact.filters.push(filter(key, FilterOp::Equals, term.clone()));
                    // A term that does not fit the key's type is not an exact match.
                    if let Ok(page) = c.browse(&exact).await {
                        if page.total > 0 {
                            return Ok(Found { page, exact: true });
                        }
                    }
                }
            }
            let mut fuzzy = req;
            if !term.is_empty() {
                let columns = c.columns(&db, &table).await.map_err(|e| e.to_string())?;
                fuzzy.any = columns
                    .iter()
                    .filter(|c| !hidden.contains(&c.name))
                    .filter(|c| !matches!(c.data_type.as_str(), "xml" | "geometry" | "geography" | "image"))
                    .map(|c| filter(c.name.clone(), FilterOp::Contains, term.clone()))
                    .collect();
            }
            let page = c.browse(&fuzzy).await.map_err(|e| e.to_string())?;
            Ok(Found { page, exact: false })
        });
    }

    /// Position in the foreign key of the column the cell belongs to.
    fn key_index(&self) -> usize {
        // The other columns are in `fixed`; the first free one is ours.
        self.fk.ref_columns.iter().position(|c| !self.fixed.iter().any(|f| f.0 == *c)).unwrap_or(0)
    }

    fn memory_key(&self) -> String {
        format!("{}|{}", self.fk.ref_schema, self.fk.ref_table)
    }

    fn pick(&self, i: usize) -> Option<LookupResult> {
        let Some(Ok(found)) = &self.result else { return None };
        let rs = &found.page.result;
        let row = rs.rows.get(i)?;
        let values = self
            .fk
            .columns
            .iter()
            .zip(&self.fk.ref_columns)
            .filter_map(|(child, parent)| {
                let p = rs.columns.iter().position(|c| c.name == *parent)?;
                Some((child.clone(), row[p].clone()))
            })
            .collect();
        Some(LookupResult::Pick(values))
    }

    pub fn show(&mut self, ctx: &egui::Context) -> LookupResult {
        if let Some(r) = self.task.take() {
            self.result = Some(r);
            self.selected = 0;
        }
        let (mut open, mut out) = (true, LookupResult::Open);
        let title = tr!("Foreign key lookup: {ref_schema}.{ref_table}", ref_schema = self.fk.ref_schema, ref_table = self.fk.ref_table);
        egui::Window::new(title)
            .id(egui::Id::unique("fk-lookup"))
            .default_width(620.0)
            .resizable([true, false])
            .collapsible(false)
            .pivot(egui::Align2::CENTER_CENTER)
            .default_pos(ctx.content_rect().center())
            .open(&mut open)
            .show(ctx, |ui| self.ui(ui, &mut out));
        if !open || ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape)) {
            out = LookupResult::Cancel;
        }
        out
    }

    fn ui(&mut self, ui: &mut egui::Ui, out: &mut LookupResult) {
        let ctx = ui.ctx().clone();
        let n = match &self.result {
            Some(Ok(f)) => f.page.result.rows.len(),
            _ => 0,
        };
        let (up, down, enter) = ui.input_mut(|i| {
            let mut k = |k| i.consume_key(egui::Modifiers::NONE, k);
            (k(Key::ArrowUp), k(Key::ArrowDown), k(Key::Enter))
        });
        if n > 0 && (up || down) {
            self.selected = if down { (self.selected + 1).min(n - 1) } else { self.selected.saturating_sub(1) };
            self.scroll = true;
        }
        let mut reload = false;
        let key = self.memory_key();
        let mut hidden = prefs::get(|p| p.lookup_hidden.get(&key).cloned().unwrap_or_default());
        ui.horizontal(|ui| {
            ui.label(tr("Search"));
            let r = ui.add(egui::TextEdit::singleline(&mut self.search).desired_width(240.0));
            if std::mem::take(&mut self.focus) {
                r.request_focus();
            }
            if ui.button(tr("Find")).clicked() || (enter && self.search != self.searched) {
                self.offset = 0;
                reload = true;
                self.focus = true;
            }
            if let Some(Ok(f)) = &self.result {
                ui.menu_button(tr("Columns ⏷"), |ui| {
                    for c in &f.page.result.columns {
                        let mut on = !hidden.contains(&c.name);
                        if ui.checkbox(&mut on, &c.name).changed() {
                            match on {
                                true => hidden.retain(|h| *h != c.name),
                                false => hidden.push(c.name.clone()),
                            }
                            prefs::update(|p| {
                                p.lookup_hidden.insert(key.clone(), hidden.clone());
                            });
                        }
                    }
                });
            }
            if self.task.is_running() {
                ui.spinner();
            }
        });
        let table_height = (ui.ctx().content_rect().height() * 0.4).max(120.0);
        match &self.result {
            None => {
                ui.allocate_space(egui::vec2(ui.available_width(), table_height));
            }
            Some(Err(e)) => {
                ui.colored_label(theme::danger(), e);
            }
            Some(Ok(f)) => {
                let rs = &f.page.result;
                let shown: Vec<usize> = (0..rs.columns.len()).filter(|&i| !hidden.contains(&rs.columns[i].name)).collect();
                let mono = egui::TextStyle::Monospace.resolve(ui.style());
                let mut picked = None;
                ui.allocate_ui(egui::vec2(ui.available_width(), table_height), |ui| {
                    egui::ScrollArea::horizontal().id_salt("fk-h").show(ui, |ui| {
                        let mut table = TableBuilder::new(ui)
                            .id_salt(("fk", &self.fk.ref_table, shown.len()))
                            .striped(true)
                            .resizable(true)
                            .max_scroll_height(table_height - 30.0)
                            .min_scrolled_height(table_height - 30.0)
                            .sense(Sense::click());
                        for &i in &shown {
                            let longest = rs.rows.iter().map(|r| r[i].display().chars().count()).max().unwrap_or(0);
                            let longest = longest.max(rs.columns[i].name.chars().count());
                            table = table.column(Column::initial((longest as f32 * 8.0 + 16.0).clamp(60.0, 300.0)).clip(true));
                        }
                        if std::mem::take(&mut self.scroll) {
                            table = table.scroll_to_row(self.selected, None);
                        }
                        table
                            .header(20.0, |mut h| {
                                for &i in &shown {
                                    h.col(|ui| {
                                        let c = &rs.columns[i];
                                        let key = if self.fk.ref_columns.contains(&c.name) { "🔑 " } else { "" };
                                        ui.label(RichText::new(format!("{key}{}", c.name)).strong());
                                    });
                                }
                            })
                            .body(|body| {
                                body.rows(20.0, rs.rows.len(), |mut row| {
                                    let r = row.index();
                                    row.set_selected(r == self.selected);
                                    for &i in &shown {
                                        row.col(|ui| {
                                            let v = &rs.rows[r][i];
                                            let text = RichText::new(v.display().replace('\n', " ")).font(mono.clone());
                                            let text = if v.is_null() { text.italics().color(theme::muted(ui)) } else { text };
                                            ui.add(egui::Label::new(text).truncate().selectable(false));
                                        });
                                    }
                                    let resp = row.response();
                                    if resp.clicked() {
                                        self.selected = r;
                                    }
                                    if resp.double_clicked() {
                                        picked = Some(r);
                                    }
                                });
                            });
                    });
                });
                if let Some(p) = picked.or((enter && self.search == self.searched).then_some(self.selected)) {
                    if let Some(res) = self.pick(p) {
                        *out = res;
                    }
                }
            }
        }
        ui.horizontal(|ui| {
            let (total, exact, shown) = match &self.result {
                Some(Ok(f)) => (f.page.total, f.exact, f.page.result.rows.len() as u64),
                _ => (0, false, 0),
            };
            if ui.add_enabled(self.offset > 0, egui::Button::new("◀")).on_hover_text(tr("Previous rows")).clicked() {
                self.offset = self.offset.saturating_sub(PAGE);
                reload = true;
            }
            if ui.add_enabled(self.offset + shown < total, egui::Button::new("▶")).on_hover_text(tr("Next rows")).clicked() {
                self.offset += PAGE;
                reload = true;
            }
            let what = if exact {
                tr("exact match")
            } else if self.searched.trim().is_empty() {
                tr("all rows")
            } else {
                tr("rows containing the text")
            };
            let range = if shown == 0 {
                tr("No rows").to_string()
            } else {
                tr!("{offset}-{shown} of {total}", offset = self.offset + 1, shown = self.offset + shown, total = total)
            };
            ui.label(RichText::new(format!("{range}, {what}")).color(theme::muted(ui)));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button(tr("Cancel")).clicked() {
                    *out = LookupResult::Cancel;
                }
                if ui.add_enabled(n > 0, egui::Button::new("OK")).clicked() {
                    if let Some(res) = self.pick(self.selected) {
                        *out = res;
                    }
                }
            });
        });
        if reload {
            self.load(&ctx);
        }
    }
}
