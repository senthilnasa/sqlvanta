//! The canvas of the query builder: table boxes and join lines.

use crate::i18n::tr;
use egui::{Align2, Color32, CornerRadius, FontId, Pos2, Rect, RichText, Sense, Stroke, StrokeKind, Vec2};

use super::sqlgen::JoinKind;
use super::{QbNode, QueryBuilderTab, Related, QB_HEADER};
use crate::tabs::er::model::{self, EdgeStyle, ROW_H};
use crate::tabs::{AppCtx, DraggedTable};
use crate::theme;

impl QueryBuilderTab {
    pub(super) fn canvas(&mut self, ui: &mut egui::Ui, ctx: &AppCtx) {
        let avail = ui.available_size();
        let (rect, bg) = ui.allocate_exact_size(avail, Sense::click_and_drag());
        let dark = ctx.dark;
        let (bg_col, body, border, text_col, muted, line) = if dark {
            (
                Color32::from_rgb(0x16, 0x1a, 0x22),
                Color32::from_rgb(0x1f, 0x24, 0x30),
                Color32::from_rgb(0x3a, 0x42, 0x56),
                Color32::from_rgb(0xd8, 0xdc, 0xe6),
                Color32::from_rgb(0x8a, 0x93, 0xa6),
                Color32::from_rgb(0x8f, 0xa3, 0xc8),
            )
        } else {
            (
                Color32::from_rgb(0xf7, 0xf8, 0xfa),
                Color32::WHITE,
                Color32::from_rgb(0xc5, 0xca, 0xd6),
                Color32::from_rgb(0x1f, 0x29, 0x37),
                Color32::from_rgb(0x6b, 0x72, 0x80),
                Color32::from_rgb(0x5b, 0x6b, 0x8c),
            )
        };
        if bg.dragged_by(egui::PointerButton::Primary) && self.drag_from.is_none() {
            self.pan += bg.drag_delta();
        }
        if ui.rect_contains_pointer(rect) {
            let s = ui.input(|i| i.smooth_scroll_delta);
            self.pan += s;
            if ui.input(|i| i.pointer.middle_down()) {
                self.pan += ui.input(|i| i.pointer.delta());
            }
        }
        let origin = rect.min + self.pan;
        let ptr = ui.input(|i| i.pointer.hover_pos()).filter(|p| rect.contains(*p));

        // Tables dropped from the list or the object browser.
        if ui.input(|i| i.pointer.any_released()) {
            if let Some(p) = ptr {
                let at = Some(Pos2::new(p.x - origin.x, p.y - origin.y));
                // Taking a payload of another type discards it, so look first.
                if egui::DragAndDrop::has_payload_of_type::<String>(ui.ctx()) {
                    if let Some(t) = egui::DragAndDrop::take_payload::<String>(ui.ctx()) {
                        self.add_table(&t, at);
                    }
                } else if let Some(t) = egui::DragAndDrop::take_payload::<DraggedTable>(ui.ctx()) {
                    if t.server == self.server.id && t.database == self.database {
                        self.add_table(&t.table, at);
                    } else {
                        self.notice = Some(tr!("The builder works on {database} only", database = self.database));
                    }
                }
            }
        }

        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 0.0, bg_col);
        let font = FontId::proportional(12.0);
        let hint = |s: &str| painter.text(rect.center(), Align2::CENTER_CENTER, s, FontId::proportional(15.0), muted);
        if self.nodes.is_empty() {
            hint(tr("Drag tables here, or double-click them in the list"));
        }

        // Interaction with nodes.
        enum Ev {
            Toggle(u32, String),
            Append(u32, String),
            Related(u32, Related),
            All(u32, bool),
            Resize(u32, Vec2),
            Remove(u32),
            Move(u32, Vec2),
            Alias(u32),
        }
        let mut evs: Vec<Ev> = Vec::new();
        let mut row_rects: Vec<(Rect, u32, String)> = Vec::new();
        let mut started_drag: Option<(u32, String)> = None;
        let screen = |n: &QbNode| {
            let r = n.rect();
            Rect::from_min_size(Pos2::new(origin.x + r[0], origin.y + r[1]), Vec2::new(r[2], r[3]))
        };
        let uid = egui::Id::unique(self.id);
        for n in &self.nodes {
            let r = screen(n);
            let hdr = Rect::from_min_size(r.min, Vec2::new(r.width(), QB_HEADER));
            let hresp = ui.interact(hdr.intersect(rect), uid.with(("hdr", n.id)), Sense::click_and_drag());
            if hresp.dragged_by(egui::PointerButton::Primary) {
                evs.push(Ev::Move(n.id, hresp.drag_delta()));
            }
            if hresp.double_clicked() {
                evs.push(Ev::Alias(n.id));
            }
            let nid = n.id;
            hresp.context_menu(|ui| {
                if ui.button(tr("Set alias…")).clicked() {
                    evs.push(Ev::Alias(nid));
                    ui.close();
                }
                if ui.button(tr("Select all columns")).clicked() {
                    evs.push(Ev::All(nid, true));
                    ui.close();
                }
                if ui.button(tr("Unselect all columns")).clicked() {
                    evs.push(Ev::All(nid, false));
                    ui.close();
                }
                ui.separator();
                for (label, which) in [
                    (tr("Add parent tables"), Related::Parents),
                    (tr("Add child tables"), Related::Children),
                    (tr("Add all related tables"), Related::Both),
                ] {
                    if ui.button(label).clicked() {
                        evs.push(Ev::Related(nid, which));
                        ui.close();
                    }
                }
                ui.separator();
                if ui.button(tr("Remove table")).clicked() {
                    evs.push(Ev::Remove(nid));
                    ui.close();
                }
            });
            let close = Rect::from_center_size(Pos2::new(hdr.max.x - 12.0, hdr.center().y), Vec2::splat(18.0));
            if ui.interact(close.intersect(rect), uid.with(("close", n.id)), Sense::click()).clicked() {
                evs.push(Ev::Remove(n.id));
            }
            let corner = Rect::from_min_max(r.max - Vec2::splat(12.0), r.max).intersect(rect);
            for (ri, c) in n.cols.iter().enumerate().take(n.visible_rows()) {
                let rr = Rect::from_min_size(Pos2::new(r.min.x, r.min.y + QB_HEADER + ri as f32 * ROW_H), Vec2::new(r.width(), ROW_H));
                row_rects.push((rr, n.id, c.name.clone()));
                let resp = ui.interact(rr.intersect(rect), uid.with(("row", n.id, ri)), Sense::click_and_drag());
                let on_box = resp.interact_pointer_pos().is_some_and(|p| p.x < rr.min.x + 24.0);
                if resp.double_clicked() && !on_box {
                    evs.push(Ev::Append(n.id, c.name.clone()));
                } else if resp.clicked() && on_box {
                    evs.push(Ev::Toggle(n.id, c.name.clone()));
                }
                if resp.drag_started() {
                    started_drag = Some((n.id, c.name.clone()));
                }
            }
            let resize = ui.interact(corner, uid.with(("size", n.id)), Sense::drag()).on_hover_cursor(egui::CursorIcon::ResizeNwSe);
            if resize.dragged() {
                evs.push(Ev::Resize(n.id, resize.drag_delta()));
            }
        }
        if started_drag.is_some() {
            self.drag_from = started_drag;
        }

        self.row_rects = row_rects;

        // Joins.
        let mut hits: Vec<(usize, Vec<[f32; 2]>)> = Vec::new();
        for (ji, j) in self.joins.iter().enumerate() {
            let (Some(a), Some(b)) = (self.node(j.a), self.node(j.b)) else { continue };
            let active = self.edit_join == Some(ji);
            let stroke = Stroke::new(if active { 2.8 } else { 1.8 }, if active { theme::ACCENT } else { line });
            let pairs: Vec<(String, String)> = if j.pairs.is_empty() {
                vec![(
                    a.cols.first().map(|c| c.name.clone()).unwrap_or_default(),
                    b.cols.first().map(|c| c.name.clone()).unwrap_or_default(),
                )]
            } else {
                j.pairs.clone()
            };
            for (ca, cb) in &pairs {
                let r = model::route(a.rect(), a.row_y(ca), b.rect(), b.row_y(cb), EdgeStyle::Orthogonal);
                let pts = r.flatten();
                let sp: Vec<Pos2> = pts.iter().map(|p| Pos2::new(origin.x + p[0], origin.y + p[1])).collect();
                painter.add(egui::Shape::line(sp.clone(), stroke));
                painter.circle_filled(sp[0], 3.5, stroke.color);
                painter.circle_filled(*sp.last().unwrap_or(&sp[0]), 3.5, stroke.color);
                let mid = sp[sp.len() / 2];
                let label = j.kind.label();
                let lr = painter.text(mid, Align2::CENTER_CENTER, label, FontId::proportional(10.0), stroke.color);
                painter.rect_stroke(
                    lr.expand(2.0),
                    CornerRadius::same(3),
                    Stroke::new(1.0, stroke.color.gamma_multiply(0.6)),
                    StrokeKind::Outside,
                );
                hits.push((ji, pts.iter().map(|p| [p[0] + origin.x, p[1] + origin.y]).collect()));
            }
        }
        let hit = |p: Pos2| {
            hits.iter()
                .map(|(ji, pts)| (*ji, pts.windows(2).map(|w| model::dist_to_segment([p.x, p.y], w[0], w[1])).fold(f32::MAX, f32::min)))
                .filter(|(_, d)| *d < 7.0)
                .min_by(|a, b| a.1.total_cmp(&b.1))
                .map(|(ji, _)| ji)
        };
        if bg.clicked() {
            self.edit_join = bg.interact_pointer_pos().and_then(hit);
        }
        if bg.secondary_clicked() {
            self.menu_join = bg.interact_pointer_pos().and_then(hit);
        }
        let dialect = self.dialect();
        bg.context_menu(|ui| {
            let Some(ji) = self.menu_join.filter(|&j| j < self.joins.len()) else {
                if ui.button(tr("Clear the query")).clicked() {
                    self.clear();
                    ui.close();
                }
                return;
            };
            ui.label(RichText::new(tr("Join type")).strong());
            for k in JoinKind::ALL {
                if k.supported(dialect) && ui.radio_value(&mut self.joins[ji].kind, k, k.label()).clicked() {
                    ui.close();
                }
            }
            ui.separator();
            if ui.button(tr("Edit columns…")).clicked() {
                self.edit_join = Some(ji);
                ui.close();
            }
            if ui.button(tr("Delete join")).clicked() {
                self.joins.remove(ji);
                self.edit_join = None;
                self.menu_join = None;
                ui.close();
            }
        });

        // Nodes.
        let radius = CornerRadius::same(6);
        for n in &self.nodes {
            let r = screen(n);
            if !r.intersects(rect) {
                continue;
            }
            painter.rect_filled(r, radius, body);
            let hdr = Rect::from_min_size(r.min, Vec2::new(r.width(), QB_HEADER));
            painter.rect_filled(hdr, CornerRadius { nw: 6, ne: 6, sw: 0, se: 0 }, theme::ACCENT.gamma_multiply(0.85));
            painter.rect_stroke(r, radius, Stroke::new(1.0, border), StrokeKind::Inside);
            let title = if n.alias == n.table { n.alias.clone() } else { format!("{} <{}>", n.alias, n.table) };
            let clip = painter.with_clip_rect(r.intersect(rect));
            clip.text(hdr.min + Vec2::new(10.0, QB_HEADER / 2.0), Align2::LEFT_CENTER, title, FontId::proportional(13.0), Color32::WHITE);
            clip.text(
                Pos2::new(hdr.max.x - 12.0, hdr.center().y),
                Align2::CENTER_CENTER,
                "✖",
                FontId::proportional(11.0),
                Color32::from_white_alpha(210),
            );
            for d in [4.0, 8.0] {
                clip.line_segment([r.max - Vec2::new(d, 1.0), r.max - Vec2::new(1.0, d)], Stroke::new(1.0, muted));
            }
            for (ri, c) in n.cols.iter().enumerate().take(n.visible_rows()) {
                let y = r.min.y + QB_HEADER + ri as f32 * ROW_H;
                let cy = y + ROW_H / 2.0;
                let checked = self.select.iter().any(|(id, s)| *id == n.id && s.column == c.name && s.expr.is_empty());
                let bx = Rect::from_center_size(Pos2::new(r.min.x + 14.0, cy), Vec2::splat(12.0));
                clip.rect_stroke(bx, CornerRadius::same(2), Stroke::new(1.0, muted), StrokeKind::Inside);
                if checked {
                    clip.rect_filled(bx.shrink(2.0), CornerRadius::same(1), theme::ACCENT);
                }
                let name_col = if c.pk { Color32::from_rgb(0xe0, 0xb8, 0x4a) } else { text_col };
                clip.text(
                    Pos2::new(r.min.x + 28.0, cy),
                    Align2::LEFT_CENTER,
                    if c.pk { format!("🔑 {}", c.name) } else { c.name.clone() },
                    font.clone(),
                    name_col,
                );
                clip.text(Pos2::new(r.max.x - 8.0, cy), Align2::RIGHT_CENTER, &c.ty, FontId::proportional(11.0), muted);
            }
        }

        // A column being dragged: onto another table joins, into the grid adds
        // it there (handled once the grid is drawn).
        if let Some((nid, col)) = &self.drag_from {
            if let (Some(p), Some(n)) = (ui.input(|i| i.pointer.interact_pos()), self.node(*nid)) {
                let a = Pos2::new(origin.x + n.pos[0] + n.size()[0], origin.y + n.row_y(col));
                ui.ctx().layer_painter(egui::LayerId::new(egui::Order::Tooltip, uid)).line_segment([a, p], Stroke::new(2.0, theme::ACCENT));
            }
        }

        for ev in evs {
            match ev {
                Ev::Toggle(n, c) => self.toggle_column(n, &c),
                Ev::Append(n, c) => self.insert_column(self.select.len(), n, &c),
                Ev::Related(n, which) => self.add_related(n, which),
                Ev::All(n, on) => self.select_all(n, on),
                Ev::Remove(n) => self.remove_node(n),
                Ev::Move(n, d) => {
                    if let Some(i) = self.node_index(n) {
                        self.nodes[i].pos[0] += d.x;
                        self.nodes[i].pos[1] += d.y;
                    }
                }
                Ev::Resize(n, d) => {
                    if let Some(i) = self.node_index(n) {
                        let [w, h] = self.nodes[i].size();
                        self.nodes[i].user_size = Some([(w + d.x).max(140.0), (h + d.y).max(QB_HEADER + ROW_H)]);
                    }
                }
                Ev::Alias(n) => {
                    if let Some(node) = self.node(n) {
                        self.edit_alias = Some((n, node.alias.clone()));
                    }
                }
            }
        }
    }
}
