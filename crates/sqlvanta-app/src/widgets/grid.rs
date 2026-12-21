//! Virtualized result grid with selection, copy, sorting and inline editing.

use std::collections::{BTreeSet, HashMap};

use egui::{Color32, Key, RichText, Sense};
use egui_extras::{Column, TableBuilder};
use sqlvanta_core::db::{Cell, ResultSet};

use crate::theme;

/// Pending edits on a grid backed by a table.
#[derive(Default, Clone)]
pub struct GridEdits {
    /// (row, column) ➡ new value, for existing rows.
    pub changed: HashMap<(usize, usize), Cell>,
    pub deleted: BTreeSet<usize>,
    /// Rows appended by the user (not in the database yet).
    pub new_rows: Vec<Vec<Cell>>,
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

#[derive(Default)]
pub struct GridState {
    pub selected: Option<(usize, usize)>,
    pub selected_rows: BTreeSet<usize>,
    editing: Option<(usize, usize, String, bool)>,
    /// Client-side sort for ad-hoc results: (column, descending).
    pub client_sort: Option<(usize, bool)>,
    order: Vec<usize>,
    order_len: usize,
    order_key: Option<(usize, bool)>,
    /// Full-text value shown in the side viewer.
    pub inspect: Option<String>,
}

#[derive(Default)]
pub struct GridResponse {
    /// Header clicked: column index (server-side sorting for table views).
    pub sort_clicked: Option<usize>,
    pub edited: bool,
}

pub struct GridOptions {
    pub editable: bool,
    pub font_size: f32,
    /// Use server-side sorting (header clicks are reported) instead of
    /// sorting the rows in memory.
    pub server_sort: Option<(String, bool)>,
}

fn cell_text(c: &Cell) -> String {
    let s = c.display();
    let one_line: String = s.chars().take(300).map(|c| if c == '\n' || c == '\r' || c == '\t' { ' ' } else { c }).collect();
    one_line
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

pub fn result_grid(
    ui: &mut egui::Ui,
    id: egui::Id,
    rs: &ResultSet,
    state: &mut GridState,
    mut edits: Option<&mut GridEdits>,
    opts: &GridOptions,
) -> GridResponse {
    let mut resp = GridResponse::default();
    let ncols = rs.columns.len();
    if ncols == 0 {
        ui.label(RichText::new("The statement returned no columns.").color(theme::muted(ui)));
        return resp;
    }
    let editable = opts.editable && edits.is_some();
    let new_count = edits.as_ref().map(|e| e.new_rows.len()).unwrap_or(0);
    let total_rows = rs.rows.len() + new_count;

    // Row order (client-side sort).
    if state.order_len != rs.rows.len() || state.order_key != state.client_sort || state.order.len() != rs.rows.len() {
        state.order = (0..rs.rows.len()).collect();
        if let Some((col, desc)) = state.client_sort {
            let numeric = rs.columns.get(col).map(|c| c.numeric).unwrap_or(false);
            state.order.sort_by(|&a, &b| {
                let ca = &rs.rows[a][col];
                let cb = &rs.rows[b][col];
                let ord = match (ca, cb) {
                    (Cell::Null, Cell::Null) => std::cmp::Ordering::Equal,
                    (Cell::Null, _) => std::cmp::Ordering::Less,
                    (_, Cell::Null) => std::cmp::Ordering::Greater,
                    _ if numeric => {
                        let fa = ca.display().parse::<f64>().unwrap_or(f64::NAN);
                        let fb = cb.display().parse::<f64>().unwrap_or(f64::NAN);
                        fa.partial_cmp(&fb).unwrap_or(std::cmp::Ordering::Equal)
                    }
                    _ => ca.display().cmp(&cb.display()),
                };
                if desc {
                    ord.reverse()
                } else {
                    ord
                }
            });
        }
        state.order_len = rs.rows.len();
        state.order_key = state.client_sort;
    }

    // Keyboard: copy, navigation, delete, F2 to edit.
    let has_focus = ui.memory(|m| m.focused().is_none());
    if has_focus && state.editing.is_none() {
        let (copy, up, down, left, right, f2, del) = ui.input(|i| {
            (
                i.events.iter().any(|e| matches!(e, egui::Event::Copy)),
                i.key_pressed(Key::ArrowUp),
                i.key_pressed(Key::ArrowDown),
                i.key_pressed(Key::ArrowLeft),
                i.key_pressed(Key::ArrowRight),
                i.key_pressed(Key::F2),
                i.key_pressed(Key::Delete),
            )
        });
        if let Some((r, c)) = state.selected {
            if copy {
                if state.selected_rows.len() > 1 {
                    let rows: Vec<usize> = state.selected_rows.iter().copied().filter(|r| *r < rs.rows.len()).collect();
                    ui.ctx().copy_text(rows_to_tsv(rs, &rows, false));
                } else if let Some(cell) = rs.rows.get(r).and_then(|row| row.get(c)) {
                    ui.ctx().copy_text(cell.as_text().unwrap_or_else(|| "NULL".into()));
                }
            }
            let mut nr = r as isize;
            let mut nc = c as isize;
            if up {
                nr -= 1;
            }
            if down {
                nr += 1;
            }
            if left {
                nc -= 1;
            }
            if right {
                nc += 1;
            }
            if up || down || left || right {
                let nr = nr.clamp(0, total_rows.saturating_sub(1) as isize) as usize;
                let nc = nc.clamp(0, ncols as isize - 1) as usize;
                state.selected = Some((nr, nc));
                state.selected_rows = [nr].into();
            }
            if f2 && editable {
                let cur = current_value(rs, edits.as_deref(), r, c);
                state.editing = Some((r, c, cur.as_text().unwrap_or_default(), true));
            }
            if del && editable {
                if let Some(e) = edits.as_deref_mut() {
                    for &row in &state.selected_rows {
                        if row < rs.rows.len() {
                            e.deleted.insert(row);
                        }
                    }
                    resp.edited = true;
                }
            }
        }
    }

    let row_h = opts.font_size + 8.0;
    let mono = egui::FontId::monospace(opts.font_size);
    let muted = theme::muted(ui);
    let changed_bg = theme::WARNING.gamma_multiply(0.25);
    let deleted_bg = theme::DANGER.gamma_multiply(0.25);
    let new_bg = theme::SUCCESS.gamma_multiply(0.25);
    let sel_bg = ui.visuals().selection.bg_fill;

    let mut table = TableBuilder::new(ui)
        .id_salt(id)
        .striped(true)
        .resizable(true)
        .auto_shrink([false, false])
        .sense(Sense::click())
        .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
        .column(Column::exact(48.0));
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
        let w = (longest as f32 * char_w + 18.0).clamp(64.0, 420.0);
        table = table.column(Column::initial(w).at_least(40.0).clip(true));
    }

    let mut start_edit: Option<(usize, usize)> = None;
    let mut ctx_action: Option<(usize, usize, &'static str)> = None;
    table
        .header(row_h + 2.0, |mut header| {
            header.col(|ui| {
                ui.label(RichText::new("#").color(muted));
            });
            for (ci, c) in rs.columns.iter().enumerate() {
                header.col(|ui| {
                    let arrow = match (&opts.server_sort, state.client_sort) {
                        (Some((name, desc)), _) if *name == c.name => {
                            if *desc {
                                " ⏷"
                            } else {
                                " ⏶"
                            }
                        }
                        (None, Some((col, desc))) if col == ci => {
                            if desc {
                                " ⏷"
                            } else {
                                " ⏶"
                            }
                        }
                        _ => "",
                    };
                    let key = if c.primary_key { "🔑 " } else { "" };
                    let r = ui
                        .add(egui::Label::new(RichText::new(format!("{key}{}{arrow}", c.name)).strong()).sense(Sense::click()))
                        .on_hover_text(format!(
                            "{}{}{}",
                            c.type_name,
                            if c.not_null { " NOT NULL" } else { "" },
                            if c.org_table.is_empty() { String::new() } else { format!("\n{}.{}", c.org_table, c.org_name) }
                        ));
                    if r.clicked() {
                        if opts.server_sort.is_some() {
                            resp.sort_clicked = Some(ci);
                        } else {
                            state.client_sort = match state.client_sort {
                                Some((col, false)) if col == ci => Some((ci, true)),
                                Some((col, true)) if col == ci => None,
                                _ => Some((ci, false)),
                            };
                        }
                    }
                });
            }
        })
        .body(|body| {
            body.rows(row_h, total_rows, |mut row| {
                let vis = row.index();
                let is_new = vis >= rs.rows.len();
                let r = if is_new { vis } else { state.order[vis] };
                let deleted = !is_new && edits.as_ref().map(|e| e.deleted.contains(&r)).unwrap_or(false);
                row.col(|ui| {
                    let bg = if is_new {
                        Some(new_bg)
                    } else if deleted {
                        Some(deleted_bg)
                    } else {
                        None
                    };
                    if let Some(bg) = bg {
                        ui.painter().rect_filled(ui.max_rect(), 0.0, bg);
                    }
                    ui.label(RichText::new(if is_new { "➕".to_string() } else { (vis + 1).to_string() }).color(muted).small());
                });
                for c in 0..ncols {
                    let (_, cell_resp) = row.col(|ui| {
                        let value = current_value(rs, edits.as_deref(), r, c);
                        let is_changed = !is_new && edits.as_ref().map(|e| e.changed.contains_key(&(r, c))).unwrap_or(false);
                        let selected = state.selected == Some((r, c)) || state.selected_rows.contains(&r);
                        let bg = if deleted {
                            Some(deleted_bg)
                        } else if is_new {
                            Some(new_bg)
                        } else if is_changed {
                            Some(changed_bg)
                        } else if state.selected == Some((r, c)) {
                            Some(sel_bg)
                        } else if selected {
                            Some(sel_bg.gamma_multiply(0.4))
                        } else {
                            None
                        };
                        if let Some(bg) = bg {
                            ui.painter().rect_filled(ui.max_rect(), 0.0, bg);
                        }
                        if let Some((er, ec, buf, first)) = &mut state.editing {
                            if *er == r && *ec == c {
                                let te = ui.add(egui::TextEdit::singleline(buf).font(mono.clone()).desired_width(f32::INFINITY));
                                if *first {
                                    te.request_focus();
                                    *first = false;
                                }
                                let enter = ui.input(|i| i.key_pressed(Key::Enter));
                                let esc = ui.input(|i| i.key_pressed(Key::Escape));
                                if esc {
                                    ctx_action = Some((r, c, "cancel_edit"));
                                } else if enter || te.lost_focus() {
                                    ctx_action = Some((r, c, "commit_edit"));
                                }
                                return;
                            }
                        }
                        let text = cell_text(&value);
                        let rt = if value.is_null() {
                            RichText::new("NULL").italics().color(muted)
                        } else {
                            RichText::new(text).font(mono.clone())
                        };
                        let rt = if deleted { rt.strikethrough() } else { rt };
                        let align = rs.columns[c].numeric;
                        if align {
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                ui.add(egui::Label::new(rt).truncate().selectable(false));
                            });
                        } else {
                            ui.add(egui::Label::new(rt).truncate().selectable(false));
                        }
                    });
                    if cell_resp.clicked() {
                        let shift = cell_resp.ctx.input(|i| i.modifiers.shift);
                        let cmd = cell_resp.ctx.input(|i| i.modifiers.command);
                        if cmd {
                            if !state.selected_rows.remove(&r) {
                                state.selected_rows.insert(r);
                            }
                        } else if shift {
                            if let Some((sr, _)) = state.selected {
                                let (a, b) = (sr.min(r), sr.max(r));
                                state.selected_rows = (a..=b).collect();
                            }
                        } else {
                            state.selected_rows = [r].into();
                        }
                        state.selected = Some((r, c));
                    }
                    if cell_resp.double_clicked() {
                        if editable && !deleted {
                            start_edit = Some((r, c));
                        } else {
                            state.inspect = Some(current_value(rs, edits.as_deref(), r, c).as_text().unwrap_or_else(|| "NULL".into()));
                        }
                    }
                    cell_resp.context_menu(|ui| {
                        state.selected = Some((r, c));
                        if ui.button("📋 Copy value").clicked() {
                            ctx_action = Some((r, c, "copy"));
                            ui.close();
                        }
                        if ui.button("📋 Copy row(s)").clicked() {
                            ctx_action = Some((r, c, "copy_rows"));
                            ui.close();
                        }
                        if ui.button("📋 Copy with header").clicked() {
                            ctx_action = Some((r, c, "copy_rows_header"));
                            ui.close();
                        }
                        if ui.button("🔍 View value").clicked() {
                            ctx_action = Some((r, c, "inspect"));
                            ui.close();
                        }
                        if editable {
                            ui.separator();
                            if ui.button("✏ Edit cell (F2)").clicked() {
                                start_edit = Some((r, c));
                                ui.close();
                            }
                            if ui.button("Ø Set NULL").clicked() {
                                ctx_action = Some((r, c, "null"));
                                ui.close();
                            }
                            if ui.button("🗐 Duplicate row").clicked() {
                                ctx_action = Some((r, c, "duplicate"));
                                ui.close();
                            }
                            if !is_new && ui.button(if deleted { "↺ Undelete row" } else { "🗑 Delete row(s)" }).clicked() {
                                ctx_action = Some((r, c, "delete"));
                                ui.close();
                            }
                            if is_new && ui.button("🗑 Remove new row").clicked() {
                                ctx_action = Some((r, c, "remove_new"));
                                ui.close();
                            }
                        }
                    });
                }
            });
        });

    if let Some((r, c)) = start_edit {
        let cur = current_value(rs, edits.as_deref(), r, c);
        state.editing = Some((r, c, cur.as_text().unwrap_or_default(), true));
        state.selected = Some((r, c));
    }

    if let Some((r, c, action)) = ctx_action {
        match action {
            "copy" => {
                let v = current_value(rs, edits.as_deref(), r, c);
                ui.ctx().copy_text(v.as_text().unwrap_or_else(|| "NULL".into()));
            }
            "copy_rows" | "copy_rows_header" => {
                let mut rows: Vec<usize> = state.selected_rows.iter().copied().filter(|x| *x < rs.rows.len()).collect();
                if rows.is_empty() && r < rs.rows.len() {
                    rows.push(r);
                }
                ui.ctx().copy_text(rows_to_tsv(rs, &rows, action == "copy_rows_header"));
            }
            "inspect" => {
                state.inspect = Some(current_value(rs, edits.as_deref(), r, c).as_text().unwrap_or_else(|| "NULL".into()));
            }
            "cancel_edit" => state.editing = None,
            "commit_edit" => {
                if let (Some((_, _, buf, _)), Some(e)) = (state.editing.take(), edits.as_deref_mut()) {
                    set_value(rs, e, r, c, Cell::Text(buf));
                    resp.edited = true;
                }
            }
            "null" => {
                if let Some(e) = edits.as_deref_mut() {
                    set_value(rs, e, r, c, Cell::Null);
                    resp.edited = true;
                }
            }
            "duplicate" => {
                if let Some(e) = edits.as_deref_mut() {
                    let mut row: Vec<Cell> = (0..ncols).map(|ci| current_value(rs, Some(e), r, ci)).collect();
                    for (ci, col) in rs.columns.iter().enumerate() {
                        if col.auto_increment {
                            row[ci] = Cell::Null;
                        }
                    }
                    e.new_rows.push(row);
                    resp.edited = true;
                }
            }
            "delete" => {
                if let Some(e) = edits.as_deref_mut() {
                    let targets: Vec<usize> =
                        if state.selected_rows.contains(&r) { state.selected_rows.iter().copied().collect() } else { vec![r] };
                    for t in targets.into_iter().filter(|t| *t < rs.rows.len()) {
                        if !e.deleted.remove(&t) {
                            e.deleted.insert(t);
                        }
                    }
                    resp.edited = true;
                }
            }
            "remove_new" => {
                if let Some(e) = edits {
                    let idx = r - rs.rows.len();
                    if idx < e.new_rows.len() {
                        e.new_rows.remove(idx);
                    }
                    resp.edited = true;
                }
            }
            _ => {}
        }
    }

    // Value viewer for long text / JSON.
    let mut close = false;
    if let Some(v) = &mut state.inspect {
        egui::Window::new("Value").id(id.with("inspect")).default_size([520.0, 360.0]).collapsible(false).show(ui.ctx(), |ui| {
            ui.horizontal(|ui| {
                if ui.button("📋 Copy").clicked() {
                    ui.ctx().copy_text(v.clone());
                }
                if ui.button("{ } Pretty JSON").clicked() {
                    if let Ok(j) = serde_json::from_str::<serde_json::Value>(v) {
                        if let Ok(p) = serde_json::to_string_pretty(&j) {
                            *v = p;
                        }
                    }
                }
                if ui.button("Close").clicked() {
                    close = true;
                }
            });
            egui::ScrollArea::both().show(ui, |ui| {
                ui.add(egui::TextEdit::multiline(v).code_editor().desired_width(f32::INFINITY));
            });
        });
    }
    if close {
        state.inspect = None;
    }
    let _ = Color32::WHITE;
    resp
}

fn current_value(rs: &ResultSet, edits: Option<&GridEdits>, r: usize, c: usize) -> Cell {
    if r >= rs.rows.len() {
        return edits.and_then(|e| e.new_rows.get(r - rs.rows.len())).and_then(|row| row.get(c)).cloned().unwrap_or(Cell::Null);
    }
    if let Some(v) = edits.and_then(|e| e.changed.get(&(r, c))) {
        return v.clone();
    }
    rs.rows[r][c].clone()
}

fn set_value(rs: &ResultSet, e: &mut GridEdits, r: usize, c: usize, v: Cell) {
    if r >= rs.rows.len() {
        if let Some(row) = e.new_rows.get_mut(r - rs.rows.len()) {
            if c < row.len() {
                row[c] = v;
            }
        }
        return;
    }
    let original = &rs.rows[r][c];
    let same = match (&v, original) {
        (Cell::Null, Cell::Null) => true,
        (Cell::Null, _) | (_, Cell::Null) => false,
        (a, b) => a.as_text() == b.as_text(),
    };
    if same {
        e.changed.remove(&(r, c));
    } else {
        e.changed.insert((r, c), v);
    }
}
