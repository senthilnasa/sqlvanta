//! Tab strips: connection tabs, query tabs and the numbered result tabs.

use crate::i18n::tr;
use egui::{pos2, vec2, Color32, CornerRadius, Rect, Sense, Stroke, StrokeKind, Ui};

use crate::icons::{self, Icon};
use crate::theme;

pub struct StripTab {
    pub icon: Option<Icon>,
    pub label: String,
    pub tip: String,
    pub closable: bool,
    /// Colour bar (connection tag).
    pub color: Option<Color32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StripEvent {
    Select(usize),
    Close(usize),
    /// Double click on a tab.
    Double(usize),
    /// The "+" button, or a double click on the empty part.
    New,
    Move(usize, usize),
}

/// Draw a strip. `menu` fills the context menu of a tab.
pub fn strip(
    ui: &mut Ui,
    id: egui::Id,
    tabs: &[StripTab],
    active: usize,
    plus: bool,
    fill: Color32,
    menu: &mut dyn FnMut(&mut Ui, usize),
) -> Option<StripEvent> {
    strip_with(ui, id, tabs, active, plus, fill, menu, None)
}

/// [`strip`] whose "+" button opens a menu, and with a drop-down list of the
/// tabs when they do not all fit.
#[allow(clippy::too_many_arguments)]
pub fn strip_with(
    ui: &mut Ui,
    id: egui::Id,
    tabs: &[StripTab],
    active: usize,
    plus: bool,
    fill: Color32,
    menu: &mut dyn FnMut(&mut Ui, usize),
    mut plus_menu: Option<&mut dyn FnMut(&mut Ui)>,
) -> Option<StripEvent> {
    let mut event = None;
    let dark = ui.visuals().dark_mode;
    let height = ui.text_style_height(&egui::TextStyle::Body) + 9.0;
    let (bar, bar_resp) = ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::click());
    ui.painter().rect_filled(bar, 0.0, fill);
    if bar_resp.double_clicked() && plus {
        event = Some(StripEvent::New);
    }
    let light_strip = fill.r() as u32 + fill.g() as u32 + fill.b() as u32 > 450;
    let on_strip = if light_strip { ui.visuals().text_color() } else { Color32::WHITE };
    // Whether the tabs overflowed last frame: then the list button takes space.
    let full_id = id.with("overflow");
    let overflow: bool = ui.data(|d| d.get_temp(full_id)).unwrap_or(false);
    let list_w = if overflow { 26.0 } else { 0.0 };
    let tabs_bar = bar.with_max_x(bar.right() - list_w);
    let mut child = ui.new_child(egui::UiBuilder::new().id_salt(id).max_rect(tabs_bar).layout(egui::Layout::top_down(egui::Align::Min)));
    child.set_clip_rect(tabs_bar.intersect(child.clip_rect()));
    // Bring the selected tab into view when it, or the room for tabs, changes.
    let view = (active, tabs.len(), overflow, bar.width() as i32);
    let moved = ui.data_mut(|d| {
        let last = d.get_temp::<(usize, usize, bool, i32)>(id.with("view"));
        d.insert_temp(id.with("view"), view);
        last != Some(view)
    });
    let mut centers: Vec<f32> = Vec::new();
    let mut dragged: Option<(usize, f32)> = None;
    let out = egui::ScrollArea::horizontal()
        .id_salt(id.with("sc"))
        .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
        .show(&mut child, |ui| {
            ui.spacing_mut().item_spacing = vec2(1.0, 0.0);
            ui.spacing_mut().interact_size.y = height;
            ui.horizontal(|ui| {
                for (i, t) in tabs.iter().enumerate() {
                    let sel = i == active;
                    let color = if sel { ui.visuals().strong_text_color() } else { on_strip };
                    let font = egui::TextStyle::Body.resolve(ui.style());
                    let galley = ui.painter().layout_no_wrap(t.label.clone(), font, color);
                    let icon_w = if t.icon.is_some() { 20.0 } else { 0.0 };
                    let close_w = if t.closable { 18.0 } else { 4.0 };
                    let w = 8.0 + icon_w + galley.size().x.min(260.0) + close_w + 4.0;
                    let (rect, _) = ui.allocate_exact_size(vec2(w, height), Sense::hover());
                    let resp = ui.interact(rect, id.with(("tab", i)), Sense::click_and_drag());
                    centers.push(rect.center().x);
                    if sel && moved {
                        ui.scroll_to_rect(rect, None);
                    }
                    if sel {
                        let r = CornerRadius { nw: 3, ne: 3, sw: 0, se: 0 };
                        ui.painter().rect_filled(rect.with_min_y(rect.top() + 2.0), r, ui.visuals().extreme_bg_color);
                    } else if resp.hovered() {
                        ui.painter().rect_filled(rect.with_min_y(rect.top() + 2.0), 3.0, on_strip.gamma_multiply(0.16));
                    }
                    if let Some(c) = t.color {
                        ui.painter().rect_filled(Rect::from_min_size(rect.min + vec2(1.0, 1.0), vec2(rect.width() - 2.0, 3.0)), 1.0, c);
                    }
                    let mid = rect.center().y + 1.0;
                    let mut x = rect.left() + 8.0;
                    if let Some(icon) = t.icon {
                        let tint = (!sel && !light_strip).then_some(Color32::WHITE);
                        icons::paint(ui.painter(), Rect::from_center_size(pos2(x + 7.0, mid), vec2(14.0, 14.0)), icon, dark, tint);
                        x += icon_w;
                    }
                    let clip = Rect::from_min_max(pos2(x, rect.top()), pos2(rect.right() - close_w, rect.bottom()));
                    ui.painter().with_clip_rect(clip.intersect(ui.clip_rect())).galley(pos2(x, mid - galley.size().y / 2.0), galley, color);
                    if t.closable && (sel || resp.hovered()) {
                        let c = Rect::from_center_size(pos2(rect.right() - 10.0, mid), vec2(14.0, 14.0));
                        let cr = ui.interact(c, id.with(("x", i)), Sense::click());
                        let st = Stroke::new(1.4, if cr.hovered() { theme::danger() } else { color });
                        let k = c.shrink(4.0);
                        ui.painter().line_segment([k.left_top(), k.right_bottom()], st);
                        ui.painter().line_segment([k.right_top(), k.left_bottom()], st);
                        cr.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, tr!("Close {t}", t = t.label)));
                        if cr.clicked() {
                            event = Some(StripEvent::Close(i));
                        }
                    }
                    resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Tab, true, sel, &t.label));
                    if resp.clicked() || resp.secondary_clicked() {
                        event = event.or(Some(StripEvent::Select(i)));
                    }
                    if resp.double_clicked() {
                        event = Some(StripEvent::Double(i));
                    }
                    if resp.middle_clicked() && t.closable {
                        event = Some(StripEvent::Close(i));
                    }
                    if resp.dragged() || resp.drag_stopped() {
                        if let Some(p) = resp.interact_pointer_pos() {
                            ui.painter().rect_stroke(rect, 3.0, Stroke::new(1.0, on_strip), StrokeKind::Inside);
                            if resp.drag_stopped() {
                                dragged = Some((i, p.x));
                            }
                        }
                    }
                    let resp = if t.tip.is_empty() { resp } else { resp.on_hover_text(&t.tip) };
                    resp.context_menu(|ui| menu(ui, i));
                }
                if plus {
                    let (r, resp) = ui.allocate_exact_size(vec2(24.0, height), Sense::click());
                    if resp.hovered() {
                        ui.painter().rect_filled(r.shrink(3.0), 3.0, on_strip.gamma_multiply(0.2));
                    }
                    let c = r.center();
                    let st = Stroke::new(2.0, on_strip);
                    ui.painter().line_segment([c - vec2(4.5, 0.0), c + vec2(4.5, 0.0)], st);
                    ui.painter().line_segment([c - vec2(0.0, 4.5), c + vec2(0.0, 4.5)], st);
                    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, tr("New tab")));
                    match plus_menu.as_mut() {
                        Some(m) => {
                            egui::Popup::menu(&resp).show(|ui| m(ui));
                        }
                        None if resp.clicked() => event = Some(StripEvent::New),
                        None => {}
                    }
                }
            });
        });
    let wide = out.content_size.x > bar.width() + 0.5;
    if wide != overflow {
        ui.data_mut(|d| d.insert_temp(full_id, wide));
        ui.ctx().request_repaint();
    }
    if overflow {
        let r = Rect::from_min_max(pos2(bar.right() - list_w, bar.top()), bar.max);
        let resp = ui.interact(r, id.with("list"), Sense::click()).on_hover_text(tr("List of all tabs"));
        if resp.hovered() {
            ui.painter().rect_filled(r.shrink(3.0), 3.0, on_strip.gamma_multiply(0.2));
        }
        let c = r.center();
        let points = vec![c + vec2(-5.0, -2.5), c + vec2(5.0, -2.5), c + vec2(0.0, 3.5)];
        ui.painter().add(egui::Shape::convex_polygon(points, on_strip, Stroke::NONE));
        resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, tr("List of all tabs")));
        egui::Popup::menu(&resp).show(|ui| {
            egui::ScrollArea::vertical().max_height(360.0).show(ui, |ui| {
                for (i, t) in tabs.iter().enumerate() {
                    let text = egui::RichText::new(&t.label);
                    let text = t.color.map(|c| text.clone().color(c)).unwrap_or(text);
                    if ui.selectable_label(i == active, text).clicked() {
                        event = Some(StripEvent::Select(i));
                        ui.close();
                    }
                }
            });
        });
    }
    if let Some((from, x)) = dragged {
        let to = centers.iter().filter(|c| **c < x).count();
        let to = if to > from { to - 1 } else { to };
        if to != from {
            event = Some(StripEvent::Move(from, to.min(tabs.len() - 1)));
        }
    }
    event
}
