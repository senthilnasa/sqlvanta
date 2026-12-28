//! The chart view of a result: choices on the right, the picture on the left.
//! The rows are read and combined on a worker thread.

mod draw;
mod scene;

use crate::i18n::tr;
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use egui::{pos2, vec2, Rect, RichText, Sense};
use sqlvanta_core::chart::{self, Aggregate, ChartKind, ChartSpec, ColumnKind, ColumnProfile, Prepared, SortOrder, TopN};
use sqlvanta_core::db::data::Filter;
use sqlvanta_core::db::ResultSet;

use crate::runtime::{self, Task};
use crate::tabs::er::{crop_rgba, encode_png};
use crate::theme;
use scene::{Domain, Hover, Scene, Style};

const PANEL: f32 = 210.0;

/// The sort and filters of the grid, which the chart follows.
pub type Order = (Vec<(usize, bool)>, Vec<Filter>);

struct Request {
    rs: Arc<ResultSet>,
    order: Order,
    /// The user's choices, without those that only change the drawing.
    spec: Option<ChartSpec>,
}

impl Request {
    fn same(&self, rs: &Arc<ResultSet>, order: &Order, spec: &Option<ChartSpec>) -> bool {
        Arc::ptr_eq(&self.rs, rs) && self.order == *order && self.spec == *spec
    }
}

struct Outcome {
    columns: Vec<ColumnProfile>,
    spec: Result<ChartSpec, String>,
    data: Result<Prepared, String>,
}

fn compute(rs: &ResultSet, rows: Option<Vec<usize>>, wanted: Option<ChartSpec>) -> Outcome {
    let rows = rows.as_deref();
    let columns = chart::profile(rs, rows);
    let count = rows.map_or(rs.rows.len(), <[usize]>::len);
    let spec = match &wanted {
        Some(s) => chart::reconcile(s, &columns, count),
        None => chart::suggest(&columns, count),
    };
    let data = spec.clone().and_then(|s| chart::prepare(rs, rows, &columns, &s));
    Outcome { columns, spec, data }
}

/// Everything the picture depends on.
#[derive(PartialEq, Clone)]
struct Look {
    generation: u64,
    size: (u32, u32),
    view: Option<(f64, f64)>,
    hidden: BTreeSet<String>,
    dark: bool,
    spec: ChartSpec,
    notes: Vec<String>,
}

#[derive(Clone)]
enum Target {
    File(PathBuf),
    Clipboard,
}

type Slot = Arc<Mutex<Option<Arc<egui::ColorImage>>>>;

struct Capture {
    target: Target,
    frames: u32,
    slot: Slot,
}

/// Where the last export of a result went, or why it did not.
pub type Notice = Result<String, String>;

#[derive(Default)]
pub struct ChartView {
    /// `None` until the user changes something.
    user: Option<ChartSpec>,
    job: Task<Outcome>,
    asked: Option<Request>,
    done: Option<Outcome>,
    generation: u64,
    hidden: BTreeSet<String>,
    view: Option<(f64, f64)>,
    scene: Option<(Look, Arc<Scene>)>,
    options_closed: bool,
    capture: Option<Capture>,
}

/// What to draw, borrowed from the data view.
pub struct Source<'a> {
    pub rs: &'a Arc<ResultSet>,
    pub order: Order,
    /// Warnings of the owner, such as "only this page".
    pub notes: Vec<String>,
}

impl ChartView {
    /// Start preparing again when the result or the choices changed.
    fn refresh(&mut self, ctx: &egui::Context, src: &Source, rows: impl FnOnce() -> Option<Vec<usize>>) {
        let wanted = self.user.clone().map(|s| ChartSpec { title: String::new(), legend: true, labels: false, ..s });
        if !self.asked.as_ref().is_some_and(|a| a.same(src.rs, &src.order, &wanted)) {
            if !self.asked.as_ref().is_some_and(|a| Arc::ptr_eq(&a.rs, src.rs)) {
                // Another result: the old picture would be wrong.
                self.done = None;
                self.scene = None;
            }
            self.asked = Some(Request { rs: src.rs.clone(), order: src.order.clone(), spec: wanted.clone() });
            let (rs, rows) = (src.rs.clone(), rows());
            self.job = runtime::spawn(ctx, async move {
                tokio::task::spawn_blocking(move || compute(&rs, rows, wanted)).await.unwrap_or_else(|e| {
                    let why = tr!("The chart could not be prepared: {e}", e = e);
                    Outcome { columns: Vec::new(), spec: Err(why.clone()), data: Err(why) }
                })
            });
        }
        if let Some(done) = self.job.take() {
            self.done = Some(done);
            self.generation += 1;
            self.view = None;
        }
    }

    /// The choices in force: what was prepared, with the user's text and
    /// switches, which need no new preparation.
    fn spec(&self) -> Option<ChartSpec> {
        let mut spec = self.done.as_ref()?.spec.clone().ok()?;
        if let Some(u) = &self.user {
            // Gone with the columns it was written for.
            let lost = u.x != spec.x && !u.ys.iter().any(|y| spec.ys.contains(y));
            if !lost {
                spec.title = u.title.clone();
            }
            spec.legend = u.legend;
            spec.labels = u.labels;
        }
        Some(spec)
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, id: egui::Id, src: Source, rows: impl FnOnce() -> Option<Vec<usize>>) -> Option<Notice> {
        let ctx = ui.ctx().clone();
        self.refresh(&ctx, &src, rows);
        let full = ui.available_rect_before_wrap();
        let Some(spec) = self.spec() else {
            match self.done.as_ref().and_then(|d| d.spec.clone().err()) {
                Some(why) => message(ui, full, &why),
                None => {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(tr("Preparing the chart…"));
                    });
                }
            }
            ui.advance_cursor_after_rect(full);
            return None;
        };

        let mut changed = spec.clone();
        let mut export = None;
        let domain = self.scene.as_ref().and_then(|s| s.1.domain);
        let bar = ui.horizontal(|ui| {
            egui::ComboBox::from_id_salt(id.with("kind")).selected_text(crate::i18n::tr_or(changed.kind.label())).width(120.0).show_ui(
                ui,
                |ui| {
                    for k in ChartKind::ALL {
                        ui.selectable_value(&mut changed.kind, k, crate::i18n::tr_or(k.label()));
                    }
                },
            );
            ui.separator();
            ui.add_enabled_ui(domain.is_some(), |ui| {
                let zoomed = |f| domain.and_then(|d| scene::zoom(d, f, 0.5));
                if ui.small_button(" + ").on_hover_text(tr("Zoom in (mouse wheel over the chart)")).clicked() {
                    self.view = zoomed(0.6);
                }
                if ui.small_button(" − ").on_hover_text(tr("Zoom out")).clicked() {
                    self.view = zoomed(1.0 / 0.6);
                }
                if ui.add_enabled(self.view.is_some(), egui::Button::new(tr("Reset zoom")).small()).clicked() {
                    self.view = None;
                }
            });
            ui.separator();
            let ready = self.scene.is_some() && self.capture.is_none();
            ui.add_enabled_ui(ready, |ui| {
                ui.menu_button(tr("Export chart ⏷"), |ui| {
                    for (label, what) in [(tr("Save as PNG…"), 0), (tr("Save as SVG…"), 1), (tr("Copy image"), 2)] {
                        if ui.button(label).clicked() {
                            export = Some(what);
                            ui.close();
                        }
                    }
                });
            });
            if self.job.is_running() {
                ui.spinner();
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let mut open = !self.options_closed;
                if ui.toggle_value(&mut open, tr("Options")).changed() {
                    self.options_closed = !open;
                }
            });
        });

        let body = full.with_min_y(bar.response.rect.bottom() + 3.0);
        let panel = if self.options_closed { 0.0 } else { PANEL.min(body.width() * 0.45) };
        if panel > 0.0 {
            let rect = body.with_min_x(body.right() - panel + 6.0);
            let mut side = ui.new_child(egui::UiBuilder::new().max_rect(rect).id_salt(id.with("options")));
            side.set_clip_rect(rect.intersect(ui.clip_rect()));
            let columns = self.done.as_ref().map(|d| d.columns.clone()).unwrap_or_default();
            if options(&mut side, id, &columns, &mut changed) {
                self.user = None;
                self.hidden.clear();
                changed = spec.clone();
            }
        }
        if changed != spec {
            self.user = Some(changed);
            ctx.request_repaint();
        }

        let rect = body.with_max_x(body.right() - panel);
        let mut notice = None;
        let spec = self.spec().unwrap_or(spec);
        match self.done.as_ref().map(|d| d.data.as_ref()) {
            Some(Err(why)) => {
                self.scene = None;
                message(ui, rect, why);
            }
            Some(Ok(data)) if rect.width() > 80.0 && rect.height() > 60.0 => {
                let look = Look {
                    generation: self.generation,
                    size: (rect.width() as u32, rect.height() as u32),
                    view: self.view,
                    hidden: self.hidden.clone(),
                    dark: ui.visuals().dark_mode,
                    spec: spec.clone(),
                    notes: data.notes.iter().cloned().chain(src.notes.clone()).collect(),
                };
                if self.scene.as_ref().map(|s| &s.0) != Some(&look) {
                    let fonts = ctx.clone();
                    let measure = |text: &str, size: f32| {
                        fonts.fonts_mut(|f| {
                            f.layout_no_wrap(text.to_owned(), egui::FontId::proportional(size), egui::Color32::BLACK).size().x
                        })
                    };
                    let built = scene::build(&scene::Input {
                        data,
                        spec: &look.spec,
                        notes: &look.notes,
                        hidden: &look.hidden,
                        view: look.view,
                        size: vec2(look.size.0 as f32, look.size.1 as f32),
                        style: Style::new(look.dark),
                        measure: &measure,
                    });
                    self.scene = Some((look, Arc::new(built)));
                }
            }
            _ => {}
        }
        if let Some((_, scene)) = self.scene.clone() {
            // Whole pixels keep lines sharp and the captured picture exact.
            let origin = pos2(rect.left().round(), rect.top().round());
            self.interact(ui, id, origin, &scene);
            if let Some(what) = export {
                notice = self.export(&ctx, what, &scene);
            }
            if let Some(n) = self.capture_step(&ctx, id, origin, &scene) {
                notice = Some(n);
            }
        } else {
            self.capture = None;
        }
        ui.advance_cursor_after_rect(full);
        notice
    }

    /// Paint the scene and handle hovering, legend clicks, zoom and pan.
    fn interact(&mut self, ui: &mut egui::Ui, id: egui::Id, origin: egui::Pos2, scene: &Scene) {
        let area = Rect::from_min_size(origin, scene.size);
        let resp = ui.interact(area, id.with("canvas"), Sense::click_and_drag());
        let painter = ui.painter_at(area);
        draw::paint(&painter, origin, scene);
        if self.capture.is_some() {
            return;
        }
        let local = resp.hover_pos().map(|p| (p - origin).to_pos2());
        let over_legend = local.and_then(|p| scene.legend.iter().find(|l| l.0.contains(p)));
        if let Some((_, name)) = over_legend {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            if resp.clicked() && !self.hidden.remove(name) {
                self.hidden.insert(name.clone());
            }
        }
        if let Some(d) = scene.domain {
            let fraction = |p: egui::Pos2, d: Domain| {
                let f = if d.vertical {
                    (p.y - scene.plot.top()) / scene.plot.height()
                } else {
                    (p.x - scene.plot.left()) / scene.plot.width()
                };
                f.clamp(0.0, 1.0) as f64
            };
            if let Some(p) = local.filter(|p| scene.plot.contains(*p)) {
                let (wheel, pinch) = ui.input(|i| (i.smooth_scroll_delta().y, i.zoom_delta()));
                let factor = (1.0 / pinch as f64) * (-wheel as f64 / 200.0).exp();
                if (factor - 1.0).abs() > 1e-4 {
                    // The wheel belongs to the chart while the pointer is on it.
                    ui.input_mut(|i| i.smooth_scroll_delta = egui::Vec2::ZERO);
                    self.view = scene::zoom(d, factor, fraction(p, d));
                }
            }
            if resp.dragged() {
                let delta = resp.drag_delta();
                let by = if d.vertical { delta.y / scene.plot.height() } else { delta.x / scene.plot.width() };
                if by != 0.0 {
                    self.view = scene::pan(d, -by as f64);
                    ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
                }
            }
            if resp.double_clicked() && over_legend.is_none() {
                self.view = None;
            }
        }
        if let Some(p) = local.filter(|_| !resp.dragged() && over_legend.is_none()) {
            tooltip(ui, &resp, &painter, origin, scene, p);
        }
    }

    fn export(&mut self, ctx: &egui::Context, what: i32, scene: &Scene) -> Option<Notice> {
        let file = |ext: &str| {
            // Scripted tries in debug builds cannot answer a file dialog.
            if let Some(dir) = crate::devshot::dev_var("SQLVANTA_DEV_EXPORT_DIR") {
                return Some(PathBuf::from(dir).join(format!("chart.{ext}")));
            }
            rfd::FileDialog::new().add_filter(ext.to_uppercase(), &[ext]).set_file_name(format!("chart.{ext}")).save_file()
        };
        match what {
            0 => self.capture = file("png").map(|p| Capture { target: Target::File(p), frames: 0, slot: Slot::default() }),
            1 => {
                let path = file("svg")?;
                return Some(match std::fs::write(&path, draw::svg(scene)) {
                    Ok(()) => Ok(tr!("Saved {path}", path = path.display())),
                    Err(e) => Err(tr!("Could not save SVG: {e}", e = e)),
                });
            }
            _ => self.capture = Some(Capture { target: Target::Clipboard, frames: 0, slot: Slot::default() }),
        }
        ctx.request_repaint();
        None
    }

    /// A picture is a screenshot cut to the chart. For its frames the chart is
    /// painted above menus, tooltips and notices.
    fn capture_step(&mut self, ctx: &egui::Context, id: egui::Id, origin: egui::Pos2, scene: &Scene) -> Option<Notice> {
        let mut c = self.capture.take()?;
        ctx.request_repaint();
        let top = egui::LayerId::new(egui::Order::Debug, id.with("capture"));
        draw::paint(&ctx.layer_painter(top), origin, scene);
        c.frames += 1;
        // The menu that asked needs a frame or two to go away.
        if c.frames == 3 {
            let slot = c.slot.clone();
            ctx.request_screenshot(move |img| {
                if let Ok(mut s) = slot.lock() {
                    *s = Some(img);
                }
            });
        }
        let image = c.slot.lock().ok().and_then(|mut s| s.take());
        let Some(image) = image else {
            if c.frames > 300 {
                return Some(Err(tr("Timed out while capturing the chart").into()));
            }
            self.capture = Some(c);
            return None;
        };
        let ppp = ctx.pixels_per_point();
        let px = |v: f32| (v * ppp).round().max(0.0) as usize;
        let end = origin + scene.size.floor();
        let Some((rgba, w, h)) = crop_rgba(image.as_raw(), image.resolution(), px(origin.x), px(origin.y), px(end.x), px(end.y)) else {
            return Some(Err(tr("Could not capture the chart").into()));
        };
        Some(match c.target {
            Target::Clipboard => {
                ctx.copy_image(egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &rgba));
                Ok(tr("Chart copied as an image").into())
            }
            Target::File(path) => match encode_png(&rgba, w, h).and_then(|b| std::fs::write(&path, b).map_err(|e| e.to_string())) {
                Ok(()) => Ok(tr!("Saved {path}", path = path.display())),
                Err(e) => Err(tr!("Could not save PNG: {e}", e = e)),
            },
        })
    }
}

fn message(ui: &mut egui::Ui, rect: Rect, why: &str) {
    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(rect.shrink(12.0)));
    child.add(egui::Label::new(RichText::new(tr("This cannot be charted")).strong()));
    child.add_space(4.0);
    child.add(egui::Label::new(RichText::new(why).color(theme::muted(&child))).wrap());
}

fn tooltip(ui: &egui::Ui, resp: &egui::Response, painter: &egui::Painter, origin: egui::Pos2, scene: &Scene, p: egui::Pos2) {
    let inside = scene.plot.expand(6.0).contains(p);
    let near: Vec<usize> = match scene.hover {
        Hover::Mark => scene
            .marks
            .iter()
            .position(|m| {
                m.area.is_some_and(|a| a.contains(p))
                    || m.wedge.is_some_and(|(c, inner, outer, from, to)| {
                        let v = p - c;
                        let angle = (v.angle() - from).rem_euclid(std::f32::consts::TAU);
                        v.length() >= inner && v.length() <= outer && angle <= to - from
                    })
            })
            .into_iter()
            .collect(),
        Hover::Point if inside => {
            let d = |i: &usize| scene.marks[*i].at.distance_sq(p);
            (0..scene.marks.len()).min_by(|a, b| d(a).total_cmp(&d(b))).filter(|i| d(i) <= 144.0).into_iter().collect()
        }
        Hover::Column if inside => {
            let x = scene.marks.iter().map(|m| m.at.x).min_by(|a, b| (a - p.x).abs().total_cmp(&(b - p.x).abs()));
            let Some(x) = x else { return };
            // One entry per series at that place.
            let mut seen = Vec::new();
            (0..scene.marks.len())
                .filter(|&i| (scene.marks[i].at.x - x).abs() < 0.75)
                .filter(|&i| {
                    let new = !seen.contains(&scene.marks[i].name.as_str());
                    seen.push(scene.marks[i].name.as_str());
                    new
                })
                .collect()
        }
        _ => Vec::new(),
    };
    let Some(&first) = near.first() else { return };
    let at = |p: egui::Pos2| origin + p.to_vec2();
    let surface = Style::new(ui.visuals().dark_mode).surface;
    match scene.hover {
        Hover::Column => {
            let x = origin.x + scene.marks[first].at.x;
            painter.vline(x, scene.plot.translate(origin.to_vec2()).y_range(), egui::Stroke::new(1.0, theme::muted(ui)));
            for &i in &near {
                painter.circle(at(scene.marks[i].at), 4.0, scene.marks[i].color, egui::Stroke::new(2.0, surface));
            }
        }
        Hover::Point => {
            let m = &scene.marks[first];
            painter.circle_stroke(at(m.at), 7.0, egui::Stroke::new(1.5, m.color));
        }
        Hover::Mark => {
            if let Some(a) = scene.marks[first].area {
                let ring = egui::Stroke::new(1.0, ui.visuals().text_color());
                painter.rect_stroke(a.translate(origin.to_vec2()), 2.0, ring, egui::StrokeKind::Inside);
            }
        }
    }
    egui::Tooltip::always_open(ui.ctx().clone(), ui.layer_id(), resp.id.with("tip"), egui::PopupAnchor::Pointer).gap(12.0).show(|ui| {
        ui.set_max_width(420.0);
        ui.label(RichText::new(&scene.marks[first].title).strong());
        for &i in &near {
            let m = &scene.marks[i];
            ui.horizontal(|ui| {
                let (dot, _) = ui.allocate_exact_size(vec2(10.0, 10.0), Sense::hover());
                ui.painter().rect_filled(dot, 2.0, m.color);
                ui.label(RichText::new(&m.name).color(theme::muted(ui)));
                ui.label(&m.value);
            });
        }
    });
}

/// A combo box over column names, with an entry for "none".
fn column_combo<'a>(
    ui: &mut egui::Ui,
    salt: egui::Id,
    value: &mut Option<String>,
    none: &str,
    columns: impl Iterator<Item = &'a ColumnProfile>,
) {
    let shown = value.clone().unwrap_or_else(|| none.to_string());
    egui::ComboBox::from_id_salt(salt).selected_text(shown).width(ui.available_width() - 8.0).truncate().show_ui(ui, |ui| {
        ui.selectable_value(value, None, none);
        for c in columns {
            ui.selectable_value(value, Some(c.name.clone()), &c.name);
        }
    });
}

/// The panel of choices; true when the user asked for the automatic ones.
fn options(ui: &mut egui::Ui, id: egui::Id, columns: &[ColumnProfile], s: &mut ChartSpec) -> bool {
    let mut automatic = false;
    let usable = |c: &&ColumnProfile| !matches!(c.kind, ColumnKind::Binary | ColumnKind::Empty);
    egui::ScrollArea::vertical().id_salt(id.with("options-scroll")).auto_shrink([false, false]).show(ui, |ui| {
        ui.spacing_mut().item_spacing.y = 3.0;
        let heading = |ui: &mut egui::Ui, t: &str| {
            ui.add_space(3.0);
            ui.label(RichText::new(t).small().color(theme::muted(ui)));
        };
        let card = s.kind == ChartKind::Card;
        if !card {
            heading(ui, if s.kind.is_pie() { tr("Slices") } else { tr("X axis") });
            column_combo(ui, id.with("x"), &mut s.x, tr("(row number)"), columns.iter().filter(usable));
        }
        heading(
            ui,
            if card {
                tr("Values")
            } else if s.kind.is_pie() {
                tr("Size")
            } else {
                tr("Y columns")
            },
        );
        let count = s.aggregate == Aggregate::Count;
        let one = s.kind.is_pie() || (s.series.is_some() && !card);
        let choices: Vec<&ColumnProfile> =
            columns.iter().filter(usable).filter(|c| count || c.kind == ColumnKind::Number || s.ys.contains(&c.name)).collect();
        if choices.is_empty() {
            ui.label(RichText::new(tr("No column holds numbers.")).small());
        }
        for c in choices {
            let mut on = s.ys.contains(&c.name);
            if ui.checkbox(&mut on, &c.name).changed() {
                if one {
                    s.ys.clear();
                }
                if on {
                    s.ys.push(c.name.clone());
                } else {
                    s.ys.retain(|y| y != &c.name);
                }
            }
        }
        if !card && !s.kind.is_pie() {
            heading(ui, tr("Series from column"));
            column_combo(ui, id.with("series"), &mut s.series, "(none)", columns.iter().filter(usable));
        }
        heading(ui, tr("Aggregation"));
        egui::ComboBox::from_id_salt(id.with("agg"))
            .selected_text(crate::i18n::tr_or(s.aggregate.label()))
            .width(ui.available_width() - 8.0)
            .show_ui(ui, |ui| {
                for a in Aggregate::ALL {
                    ui.selectable_value(&mut s.aggregate, a, crate::i18n::tr_or(a.label()));
                }
            });
        if matches!(s.kind, ChartKind::Column | ChartKind::Bar) || s.kind.is_pie() {
            heading(ui, tr("Sort"));
            egui::ComboBox::from_id_salt(id.with("sort"))
                .selected_text(crate::i18n::tr_or(s.sort.label()))
                .width(ui.available_width() - 8.0)
                .show_ui(ui, |ui| {
                    for o in SortOrder::ALL {
                        ui.selectable_value(&mut s.sort, o, crate::i18n::tr_or(o.label()));
                    }
                });
            heading(ui, tr("Categories (rest as “Other”)"));
            let text = |t: TopN| match t {
                TopN::Auto => tr("Automatic").to_string(),
                TopN::All => tr("All").to_string(),
                TopN::Keep(n) => tr!("Top {n}", n = n),
            };
            egui::ComboBox::from_id_salt(id.with("top")).selected_text(text(s.top)).width(ui.available_width() - 8.0).show_ui(ui, |ui| {
                let numbers = [3, 5, 7, 10, 20, 50, 100].map(TopN::Keep);
                for t in [TopN::Auto, TopN::All].into_iter().chain(numbers) {
                    ui.selectable_value(&mut s.top, t, text(t));
                }
            });
        }
        ui.add_space(4.0);
        if s.kind.can_stack() {
            ui.checkbox(&mut s.stacked, tr("Stacked"));
        }
        if !card && !s.kind.is_pie() {
            ui.checkbox(&mut s.log, tr("Log scale"));
        }
        if !card {
            ui.checkbox(&mut s.legend, tr("Legend"));
            ui.checkbox(&mut s.labels, tr("Data labels"));
        }
        heading(ui, tr("Title"));
        ui.add(egui::TextEdit::singleline(&mut s.title).desired_width(ui.available_width() - 8.0).hint_text(tr("No title")));
        ui.add_space(4.0);
        automatic = ui.button(tr("Automatic")).on_hover_text(tr("Choose type and columns again")).clicked();
    });
    automatic
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlvanta_core::db::{Cell, ColumnMeta};

    #[test]
    fn choices_follow_a_new_result() {
        let column = |n: &str| ColumnMeta {
            name: n.into(),
            org_name: n.into(),
            table: String::new(),
            org_table: String::new(),
            schema: String::new(),
            type_name: String::new(),
            numeric: true,
            binary: false,
            primary_key: false,
            not_null: false,
            auto_increment: false,
            unsigned: false,
        };
        let rs = ResultSet {
            columns: vec![column("k"), column("v")],
            rows: vec![vec![Cell::Text("a".into()), Cell::Int(1)], vec![Cell::Text("b".into()), Cell::Int(2)]],
            truncated: false,
            total_rows: 2,
        };
        let auto = compute(&rs, None, None);
        let spec = auto.spec.unwrap();
        assert_eq!(spec.kind, ChartKind::Column);
        let chosen = ChartSpec { kind: ChartKind::Donut, ..spec };
        // The same choices, on rows the grid has filtered.
        let again = compute(&rs, Some(vec![1]), Some(chosen.clone()));
        assert_eq!(again.spec.unwrap(), chosen);
        assert!(again.data.is_ok());
    }
}
