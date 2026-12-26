//! The query grid: one column per output field or filter.

use crate::i18n::tr;
use egui::{RichText, Sense};

use super::sqlgen::{Agg, SelectItem, SortDir};
use super::{shown, QbNode, QueryBuilderTab};
use crate::theme;

const WIDTH: f32 = 170.0;
const LABEL: f32 = 80.0;

enum Op {
    Insert(usize),
    Remove(usize),
    Swap(usize, usize),
}

fn cell<R>(ui: &mut egui::Ui, height: f32, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    ui.allocate_ui_with_layout(egui::vec2(WIDTH, height), egui::Layout::left_to_right(egui::Align::Center), |ui| {
        ui.set_min_size(egui::vec2(WIDTH, height));
        add(ui)
    })
    .inner
}

/// Choose `alias.column` (or `*`) among the tables of the canvas.
fn column_combo(ui: &mut egui::Ui, salt: usize, nodes: &[QbNode], node: &mut u32, col: &mut String) {
    let alias = nodes.iter().find(|n| n.id == *node).map_or("?", |n| n.alias.as_str());
    let label = if col == "*" { "*".to_string() } else { format!("{alias}.{col}") };
    egui::ComboBox::from_id_salt(("qb_column", salt)).selected_text(label).width(WIDTH - 8.0).height(300.0).show_ui(ui, |ui| {
        if ui.selectable_label(col == "*", "*").clicked() {
            *col = "*".into();
        }
        for n in nodes {
            for c in &n.cols {
                if ui.selectable_label(n.id == *node && *col == c.name, format!("{}.{}", n.alias, c.name)).clicked() {
                    *node = n.id;
                    col.clone_from(&c.name);
                }
            }
        }
    });
}

impl QueryBuilderTab {
    pub(super) fn columns_grid(&mut self, ui: &mut egui::Ui) {
        let dialect = self.dialect();
        let h = ui.spacing().interact_size.y + 6.0;
        // One empty criteria row below the last used one, at least two.
        let used = |s: &SelectItem| s.criteria.iter().rposition(|c| !c.trim().is_empty()).map_or(0, |i| i + 1);
        let rows = self.select.iter().map(|s| used(&s.1) + 1).max().unwrap_or(0).max(2);
        let mut labels = vec![
            tr("Column"),
            tr("Expression"),
            tr("Alias"),
            tr("Show"),
            tr("Aggregate"),
            tr("Group by"),
            tr("Sort"),
            tr("Sort order"),
            tr("Criteria"),
        ];
        labels.extend(std::iter::repeat_n("Or", rows - 1));

        let nodes = &self.nodes;
        let select = &mut self.select;
        let n = select.len();
        let mut op = None;
        let mut columns = Vec::with_capacity(n);
        let area = egui::ScrollArea::both().id_salt("qb_grid_scroll").auto_shrink([false, false]).show(ui, |ui| {
            ui.horizontal_top(|ui| {
                ui.vertical(|ui| {
                    ui.set_width(LABEL);
                    ui.add_sized([LABEL, h], egui::Label::new(""));
                    for l in &labels {
                        ui.add_sized([LABEL, h], egui::Label::new(RichText::new(*l).strong()));
                    }
                });
                for (i, (node, item)) in select.iter_mut().enumerate() {
                    let r = ui.vertical(|ui| {
                        ui.set_width(WIDTH);
                        // The header: right-click to insert or delete a column.
                        let head = ui
                            .add_sized([WIDTH, h], egui::Button::new(format!("{}", i + 1)).sense(Sense::click()))
                            .on_hover_text(tr("Right-click to insert or delete a column"));
                        head.context_menu(|ui| {
                            let mut pick = |ui: &mut egui::Ui, enabled: bool, label: &str, o: Op| {
                                if ui.add_enabled(enabled, egui::Button::new(label)).clicked() {
                                    op = Some(o);
                                    ui.close();
                                }
                            };
                            pick(ui, true, tr("Insert column"), Op::Insert(i));
                            pick(ui, true, tr("Delete column"), Op::Remove(i));
                            pick(ui, i > 0, tr("Move left"), Op::Swap(i, i.saturating_sub(1)));
                            pick(ui, i + 1 < n, tr("Move right"), Op::Swap(i, i + 1));
                        });
                        cell(ui, h, |ui| column_combo(ui, i, nodes, node, &mut item.column));
                        cell(ui, h, |ui| {
                            let edit = egui::TextEdit::singleline(&mut item.expr).hint_text(tr("function or expression"));
                            ui.add(edit.desired_width(WIDTH - 8.0));
                        });
                        cell(ui, h, |ui| ui.add(egui::TextEdit::singleline(&mut item.alias).desired_width(WIDTH - 8.0)));
                        cell(ui, h, |ui| ui.checkbox(&mut item.show, ""));
                        cell(ui, h, |ui| {
                            egui::ComboBox::from_id_salt(("qb_agg", i)).selected_text(item.agg.label()).width(WIDTH - 8.0).show_ui(
                                ui,
                                |ui| {
                                    for a in Agg::ALL.into_iter().filter(|a| a.supported(dialect)) {
                                        ui.selectable_value(&mut item.agg, a, a.label());
                                    }
                                },
                            );
                        });
                        cell(ui, h, |ui| ui.checkbox(&mut item.group, ""));
                        cell(ui, h, |ui| {
                            egui::ComboBox::from_id_salt(("qb_sort", i)).selected_text(item.sort.label()).width(WIDTH - 8.0).show_ui(
                                ui,
                                |ui| {
                                    for s in SortDir::ALL {
                                        ui.selectable_value(&mut item.sort, s, s.label());
                                    }
                                },
                            );
                        });
                        cell(ui, h, |ui| {
                            ui.add_enabled(item.sort != SortDir::None, egui::DragValue::new(&mut item.sort_order).range(0..=99));
                        });
                        for row in 0..rows {
                            let mut text = item.criteria.get(row).cloned().unwrap_or_default();
                            let changed = cell(ui, h, |ui| {
                                let hint = if row == 0 { tr("= 5, > 0, LIKE 'a%'") } else { "" };
                                ui.add(egui::TextEdit::singleline(&mut text).hint_text(hint).desired_width(WIDTH - 8.0)).changed()
                            });
                            if changed {
                                item.criteria.resize(item.criteria.len().max(row + 1), String::new());
                                item.criteria[row] = text;
                            }
                        }
                    });
                    columns.push(r.response.rect);
                }
                ui.vertical(|ui| {
                    ui.add_space(h);
                    if nodes.is_empty() {
                        ui.label(RichText::new(tr("Add a table first")).color(theme::muted(ui)));
                    } else if ui.button(tr("➕ Add column")).clicked() {
                        op = Some(Op::Insert(n));
                    }
                    if n == 0 {
                        ui.label(RichText::new(tr("All columns (*) are returned while the grid is empty.")).color(theme::muted(ui)));
                    }
                });
            });
        });
        self.grid_rect = area.inner_rect;
        self.grid_columns = columns;
        match op {
            Some(Op::Insert(at)) => {
                if let Some(t) = self.nodes.first() {
                    let column = t.cols.first().map_or("*", |c| c.name.as_str()).to_string();
                    let id = t.id;
                    self.select.insert(at, (id, shown(&column)));
                }
            }
            Some(Op::Remove(i)) => {
                self.select.remove(i);
            }
            Some(Op::Swap(a, b)) => self.select.swap(a, b),
            None => {}
        }
    }
}
