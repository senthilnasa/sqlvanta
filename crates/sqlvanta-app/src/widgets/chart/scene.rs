//! Lays a prepared chart out as shapes. The screen and the SVG export draw the
//! same list, so they cannot differ.

use crate::i18n::tr;
use std::collections::BTreeSet;

use egui::{pos2, vec2, Color32, Pos2, Rect, Vec2};
use sqlvanta_core::chart::reduce::{minmax, thin, window};
use sqlvanta_core::chart::scale::{self, TimeKind};
use sqlvanta_core::chart::{CategorySeries, ChartKind, ChartSpec, Data, Metric, PointSeries, Prepared};

/// Categorical colours in their fixed order (validated for colour-blind
/// separation on a white and on a `#191919` surface).
const LIGHT: [u32; 8] = [0x257de0, 0xf47230, 0x00b894, 0xf2a600, 0xee7fac, 0x008a17, 0x6a4ce2, 0xec4647];
const DARK: [u32; 8] = [0x338ced, 0xe76624, 0x00a888, 0xd28e05, 0xe24d8b, 0x0aac23, 0x9887ef, 0xeb6263];

/// Points of a scatter chart above which close ones are drawn once.
const SCATTER_ALL: usize = 3_000;

#[derive(Clone, Copy)]
pub struct Style {
    pub surface: Color32,
    pub ink: Color32,
    pub muted: Color32,
    pub grid: Color32,
    pub axis: Color32,
    /// The "Other" category is not a thing of its own, so it has no hue.
    pub other: Color32,
    pub palette: [u32; 8],
}

fn rgb(v: u32) -> Color32 {
    Color32::from_rgb((v >> 16) as u8, (v >> 8) as u8, v as u8)
}

impl Style {
    pub fn new(dark: bool) -> Self {
        let pick = |light: u32, night: u32| rgb(if dark { night } else { light });
        Self {
            surface: pick(0xffffff, 0x191919),
            ink: pick(0x191919, 0xefefef),
            muted: pick(0x666666, 0x9c9c9c),
            grid: pick(0xe7e7e7, 0x303030),
            axis: pick(0xc2c2c2, 0x474747),
            other: pick(0xa3a3a3, 0x6b6b6b),
            palette: if dark { DARK } else { LIGHT },
        }
    }

    pub fn series(&self, i: usize) -> Color32 {
        rgb(self.palette[i % self.palette.len()])
    }
}

/// Where a text hangs from: 0 = left or top, 0.5 = middle, 1 = right or bottom.
pub type Anchor = (f32, f32);

pub enum Prim {
    Rect {
        rect: Rect,
        fill: Color32,
        round: [f32; 4],
    },
    Line {
        a: Pos2,
        b: Pos2,
        color: Color32,
        width: f32,
    },
    Path {
        points: Vec<Pos2>,
        color: Color32,
        width: f32,
    },
    /// The area between two edges with the same x positions.
    Band {
        top: Vec<Pos2>,
        bottom: Vec<Pos2>,
        color: Color32,
    },
    Marker {
        at: Pos2,
        r: f32,
        shape: usize,
        fill: Color32,
        ring: Color32,
    },
    Wedge {
        center: Pos2,
        inner: f32,
        outer: f32,
        from: f32,
        to: f32,
        color: Color32,
    },
    Text {
        at: Pos2,
        anchor: Anchor,
        text: String,
        size: f32,
        color: Color32,
        angle: f32,
    },
}

/// Something the pointer can ask about.
pub struct Mark {
    pub at: Pos2,
    /// Bars answer anywhere inside.
    pub area: Option<Rect>,
    /// Slices answer by angle and radius.
    pub wedge: Option<(Pos2, f32, f32, f32, f32)>,
    pub title: String,
    pub name: String,
    pub value: String,
    pub color: Color32,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Hover {
    /// A crosshair: everything at the nearest x.
    Column,
    /// The mark under the pointer.
    Mark,
    /// The nearest point.
    Point,
}

/// The zoomable axis: what exists and what is shown.
#[derive(Clone, Copy)]
pub struct Domain {
    pub full: (f64, f64),
    pub shown: (f64, f64),
    /// The axis runs down the chart (horizontal bars).
    pub vertical: bool,
    /// The narrowest span it may be zoomed to.
    pub smallest: f64,
}

pub struct Scene {
    pub size: Vec2,
    pub back: Vec<Prim>,
    /// Drawn clipped to `plot`.
    pub marks_layer: Vec<Prim>,
    pub front: Vec<Prim>,
    pub plot: Rect,
    pub marks: Vec<Mark>,
    pub hover: Hover,
    /// Legend entries and the name each one hides.
    pub legend: Vec<(Rect, String)>,
    pub domain: Option<Domain>,
}

pub struct Input<'a> {
    pub data: &'a Prepared,
    pub spec: &'a ChartSpec,
    pub notes: &'a [String],
    pub hidden: &'a BTreeSet<String>,
    pub view: Option<(f64, f64)>,
    pub size: Vec2,
    pub style: Style,
    /// Width of a text at a font size.
    pub measure: &'a dyn Fn(&str, f32) -> f32,
}

/// `text` cut with an ellipsis to fit `width`.
fn fit(text: &str, size: f32, width: f32, measure: &dyn Fn(&str, f32) -> f32) -> String {
    let text = text.replace(['\n', '\r', '\t'], " ");
    if measure(&text, size) <= width {
        return text;
    }
    let chars: Vec<char> = text.chars().collect();
    let (mut lo, mut hi) = (0, chars.len().min(400));
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let cut: String = chars[..mid].iter().chain(&['…']).collect();
        if measure(&cut, size) <= width {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    chars[..lo].iter().chain(&['…']).collect()
}

fn text(at: Pos2, anchor: Anchor, text: impl Into<String>, size: f32, color: Color32) -> Prim {
    Prim::Text { at, anchor, text: text.into(), size, color, angle: 0.0 }
}

const SMALL: f32 = 11.0;
const LABEL: f32 = 12.0;

/// The vertical value axis (or horizontal for bars).
#[derive(Clone, Copy)]
struct Values {
    lo: f64,
    hi: f64,
    log: bool,
    /// Every value is a whole number, so the ticks are too.
    whole: bool,
}

impl Values {
    /// Position of `v` from 0 (bottom) to 1 (top).
    fn at(&self, v: f64) -> f32 {
        let t = if self.log {
            (v.max(f64::MIN_POSITIVE).log10() - self.lo.log10()) / (self.hi.log10() - self.lo.log10())
        } else {
            (v - self.lo) / (self.hi - self.lo)
        };
        t.clamp(-10.0, 10.0) as f32
    }

    /// Where bars and areas start.
    fn base(&self) -> f64 {
        if self.log {
            self.lo
        } else {
            0f64.clamp(self.lo, self.hi)
        }
    }

    /// From the data's `min..max`. `zero` keeps the baseline on the axis.
    fn new(min: f64, max: f64, log: bool, zero: bool, ticks: usize) -> Self {
        let (mut min, mut max) = if min <= max { (min, max) } else { (0.0, 1.0) };
        if log {
            let mut lo = 10f64.powf(min.max(f64::MIN_POSITIVE).log10().floor());
            // A bar that starts at its own value would not be seen.
            if zero && min < lo * 2.0 {
                lo /= 10.0;
            }
            let hi = 10f64.powf(max.max(lo).log10().ceil());
            return Self { lo, hi: if hi > lo { hi } else { lo * 10.0 }, log, whole: false };
        }
        // A baseline at zero unless the values sit far from it.
        if zero || (min >= 0.0 && min < max * 0.5) {
            min = min.min(0.0);
        }
        if zero || (max <= 0.0 && max > min * 0.5) {
            max = max.max(0.0);
        }
        if min == 0.0 && max == 0.0 {
            max = 1.0;
        }
        let (lo, hi) = scale::nice_range(min, max, ticks);
        Self { lo, hi, log, whole: false }
    }

    /// Tick values and their labels.
    fn ticks(&self, count: usize) -> Vec<(f64, String)> {
        if self.log {
            return scale::log_ticks(self.lo, self.hi).into_iter().map(|v| (v, scale::compact(v))).collect();
        }
        let (ticks, step) = scale::linear_ticks(self.lo, self.hi, count);
        let ticks = ticks.into_iter().filter(|v| !self.whole || v.fract() == 0.0);
        ticks.map(|v| (v, scale::tick_label(v, step))).collect()
    }
}

struct Builder<'a> {
    i: &'a Input<'a>,
    s: Scene,
    /// Data labels placed so far.
    labelled: Vec<Rect>,
}

impl Builder<'_> {
    fn measure(&self, t: &str, size: f32) -> f32 {
        (self.i.measure)(t, size)
    }

    fn fit(&self, t: &str, size: f32, width: f32) -> String {
        fit(t, size, width, self.i.measure)
    }

    /// A value written by its mark, left out where it would cover another.
    fn data_label(&mut self, at: Pos2, anchor: Anchor, value: f64) {
        let t = scale::compact(value);
        let w = self.measure(&t, SMALL);
        let rect = Rect::from_min_size(at - vec2(w * anchor.0, 13.0 * anchor.1), vec2(w, 13.0));
        let room = self.s.plot.expand2(vec2(32.0, 18.0));
        if room.contains_rect(rect) && !self.labelled.iter().any(|r| r.intersects(rect.expand(1.0))) {
            self.labelled.push(rect);
            self.s.front.push(text(at, anchor, t, SMALL, self.i.style.ink));
        }
    }

    /// Title and notes; returns what is left.
    fn frame(&mut self) -> Rect {
        let st = self.i.style;
        let all = Rect::from_min_size(Pos2::ZERO, self.s.size);
        self.s.back.push(Prim::Rect { rect: all, fill: st.surface, round: [0.0; 4] });
        let mut area = all.shrink(8.0);
        if !self.i.spec.title.is_empty() {
            let t = self.fit(&self.i.spec.title, 15.0, area.width());
            self.s.front.push(text(pos2(area.left(), area.top()), (0.0, 0.0), t, 15.0, st.ink));
            area.min.y += 24.0;
        }
        for note in self.i.notes.iter().rev().take(4) {
            let t = self.fit(note, SMALL, area.width());
            self.s.front.push(text(pos2(area.left(), area.bottom()), (0.0, 1.0), t, SMALL, st.muted));
            area.max.y -= 14.0;
        }
        area
    }

    /// Entries of the legend, wrapped into rows above the plot.
    fn legend(&mut self, mut area: Rect, entries: &[(String, Color32, usize)]) -> Rect {
        let st = self.i.style;
        let (mut x, mut y) = (area.left(), area.top());
        for (name, color, shape) in entries {
            let hidden = self.i.hidden.contains(name);
            let shown = self.fit(name, LABEL, (area.width() - 24.0).min(220.0));
            let w = self.measure(&shown, LABEL) + 24.0;
            if x + w > area.right() && x > area.left() {
                (x, y) = (area.left(), y + 18.0);
            }
            if y > area.top() + area.height() * 0.3 {
                break;
            }
            let at = pos2(x + 6.0, y + 8.0);
            let (fill, ring) = if hidden { (st.surface, st.muted) } else { (*color, *color) };
            if self.i.spec.kind == ChartKind::Scatter {
                self.s.front.push(Prim::Marker { at, r: 4.5, shape: *shape, fill, ring });
            } else {
                let r = Rect::from_center_size(at, vec2(10.0, 10.0));
                self.s.front.push(Prim::Rect { rect: r, fill: ring, round: [2.0; 4] });
                if hidden {
                    self.s.front.push(Prim::Rect { rect: r.shrink(1.5), fill, round: [1.0; 4] });
                }
            }
            let ink = if hidden { st.muted } else { st.ink };
            self.s.front.push(text(pos2(x + 15.0, y + 8.0), (0.0, 0.5), shown, LABEL, ink));
            self.s.legend.push((Rect::from_min_size(pos2(x, y), vec2(w, 16.0)), name.clone()));
            x += w + 8.0;
        }
        area.min.y = y + 24.0;
        area
    }

    fn axis_title_y(&mut self, area: &mut Rect) {
        let title = &self.i.data.y_title;
        if title.is_empty() {
            return;
        }
        let t = self.fit(title, LABEL, area.height() - 20.0);
        let at = pos2(area.left() + 7.0, area.center().y);
        let angle = -std::f32::consts::FRAC_PI_2;
        self.s.front.push(Prim::Text { at, anchor: (0.5, 0.5), text: t, size: LABEL, color: self.i.style.muted, angle });
        area.min.x += 18.0;
    }

    /// Value grid lines and labels; `plot` must be final.
    fn value_axis(&mut self, v: Values, horizontal: bool) {
        let st = self.i.style;
        let plot = self.s.plot;
        let room = if horizontal { plot.width() / 80.0 } else { plot.height() / 40.0 };
        for (value, label) in v.ticks((room as usize).clamp(2, 10)) {
            let t = v.at(value);
            if horizontal {
                let x = plot.left() + plot.width() * t;
                self.s.back.push(Prim::Line { a: pos2(x, plot.top()), b: pos2(x, plot.bottom()), color: st.grid, width: 1.0 });
                self.s.front.push(text(pos2(x, plot.bottom() + 4.0), (0.5, 0.0), label, SMALL, st.muted));
            } else {
                let y = plot.bottom() - plot.height() * t;
                self.s.back.push(Prim::Line { a: pos2(plot.left(), y), b: pos2(plot.right(), y), color: st.grid, width: 1.0 });
                self.s.front.push(text(pos2(plot.left() - 6.0, y), (1.0, 0.5), label, SMALL, st.muted));
            }
        }
        // The baseline.
        let t = v.at(v.base());
        let line = if horizontal {
            let x = plot.left() + plot.width() * t;
            (pos2(x, plot.top()), pos2(x, plot.bottom()))
        } else {
            let y = plot.bottom() - plot.height() * t;
            (pos2(plot.left(), y), pos2(plot.right(), y))
        };
        self.s.back.push(Prim::Line { a: line.0, b: line.1, color: st.axis, width: 1.0 });
    }

    fn value_label_width(&self, v: Values) -> f32 {
        v.ticks(8).iter().map(|t| self.measure(&t.1, SMALL)).fold(16.0, f32::max) + 10.0
    }

    // ---- category charts ------------------------------------------------

    fn categories(&mut self, mut area: Rect, labels: &[String], series: &[CategorySeries], other: Option<usize>) {
        let kind = self.i.spec.kind;
        let st = self.i.style;
        let horizontal = kind == ChartKind::Bar;
        let bars = matches!(kind, ChartKind::Column | ChartKind::Bar);
        let stacked = self.i.spec.stacked && kind.can_stack() && !self.i.spec.log && series.len() > 1;
        if self.i.spec.legend && series.len() > 1 {
            let entries: Vec<_> = series.iter().enumerate().map(|(i, s)| (s.name.clone(), self.series_color(&s.name, i), i)).collect();
            area = self.legend(area, &entries);
        }
        let shown: Vec<(usize, &CategorySeries)> = series.iter().enumerate().filter(|(_, s)| !self.i.hidden.contains(&s.name)).collect();

        let n = labels.len() as f64;
        let (lo, hi) = self.i.view.unwrap_or((0.0, n));
        let (lo, hi) = (lo.clamp(0.0, n), hi.clamp(0.0, n));
        self.s.domain = Some(Domain { full: (0.0, n), shown: (lo, hi), vertical: horizontal, smallest: n.min(3.0) });
        let range = (lo.floor() as usize)..(hi.ceil() as usize).min(labels.len());

        // The values in view decide the axis.
        let (mut min, mut max) = (f64::MAX, f64::MIN);
        for c in range.clone() {
            let (mut up, mut down) = (0.0, 0.0);
            for (_, s) in &shown {
                let Some(v) = s.values[c] else { continue };
                if stacked {
                    if v >= 0.0 {
                        up += v;
                    } else {
                        down += v;
                    }
                } else {
                    (min, max) = (min.min(v), max.max(v));
                }
            }
            if stacked {
                (min, max) = (min.min(down), max.max(up));
            }
        }
        let zero = bars || kind == ChartKind::Area;
        let mut values = Values::new(min, max, self.i.spec.log, zero, 5);
        values.whole = shown.iter().flat_map(|s| s.1.values.iter().flatten()).all(|v| v.fract() == 0.0);

        // Room for the labels.
        let longest = range.clone().take(2000).map(|c| self.measure(&labels[c], SMALL)).fold(0.0, f32::max);
        let count = (hi - lo).max(1.0) as f32;
        let mut tilt = false;
        if horizontal {
            let left = (longest + 10.0).min(area.width() * 0.35);
            let bottom = if self.i.data.y_title.is_empty() { 20.0 } else { 36.0 };
            self.s.plot = Rect::from_min_max(pos2(area.left() + left, area.top() + 4.0), pos2(area.right() - 30.0, area.bottom() - bottom));
            if !self.i.data.y_title.is_empty() {
                let t = self.fit(&self.i.data.y_title, LABEL, self.s.plot.width());
                self.s.front.push(text(pos2(self.s.plot.center().x, area.bottom()), (0.5, 1.0), t, LABEL, st.muted));
            }
        } else {
            self.axis_title_y(&mut area);
            let left = self.value_label_width(values);
            let slot = (area.width() - left) / count;
            tilt = longest > slot - 6.0;
            let height = if tilt { (longest.min(120.0) * 0.62 + 16.0).min(area.height() * 0.35) } else { 20.0 };
            self.s.plot =
                Rect::from_min_max(pos2(area.left() + left, area.top() + 4.0), pos2(area.right() - 8.0, area.bottom() - height - 18.0));
            let t = self.fit(&self.i.data.x_title, LABEL, self.s.plot.width());
            self.s.front.push(text(pos2(self.s.plot.center().x, area.bottom()), (0.5, 1.0), t, LABEL, st.muted));
        }
        let plot = self.s.plot;
        if plot.width() < 20.0 || plot.height() < 20.0 {
            return;
        }
        self.value_axis(values, horizontal);

        let length = if horizontal { plot.height() } else { plot.width() };
        let slot = length / (hi - lo).max(1e-9) as f32;
        let along = |c: f64| {
            let start = if horizontal { plot.top() } else { plot.left() };
            start + (c - lo) as f32 * slot
        };
        let across = |v: f64| {
            if horizontal {
                plot.left() + plot.width() * values.at(v)
            } else {
                plot.bottom() - plot.height() * values.at(v)
            }
        };

        // Category labels, every one that fits.
        let needed = if horizontal {
            14.0
        } else if tilt {
            18.0
        } else {
            longest + 10.0
        };
        let every = ((needed / slot).ceil() as usize).max(1);
        for c in range.clone() {
            let mid = along(c as f64 + 0.5);
            let inside = mid >= (if horizontal { plot.top() } else { plot.left() })
                && mid <= (if horizontal { plot.bottom() } else { plot.right() });
            if c % every != 0 || !inside {
                continue;
            }
            if horizontal {
                let t = self.fit(&labels[c], SMALL, plot.left() - area.left() - 8.0);
                self.s.front.push(text(pos2(plot.left() - 6.0, mid), (1.0, 0.5), t, SMALL, st.muted));
            } else if tilt {
                let room = (mid - area.left()) / 0.77;
                let t = self.fit(&labels[c], SMALL, room.min(120.0));
                let at = pos2(mid, plot.bottom() + 6.0);
                self.s.front.push(Prim::Text { at, anchor: (1.0, 0.5), text: t, size: SMALL, color: st.muted, angle: -0.7 });
            } else {
                let t = self.fit(&labels[c], SMALL, slot * every as f32 - 6.0);
                self.s.front.push(text(pos2(mid, plot.bottom() + 4.0), (0.5, 0.0), t, SMALL, st.muted));
            }
        }

        if !bars {
            self.category_lines(&shown, labels, range, values, stacked, &along, &across);
            return;
        }

        self.s.hover = Hover::Mark;
        let groups = if stacked { 1 } else { shown.len().max(1) };
        let group = (slot * 0.8).min(56.0 * groups as f32).max(1.0);
        let each = group / groups as f32;
        // A gap of surface between neighbouring bars.
        let gap = if each > 6.0 { 2.0 } else { 0.0 };
        let round = if each - gap > 10.0 { 4.0 } else { 0.0 };
        let base = values.base();
        for c in range {
            let start = along(c as f64 + 0.5) - group / 2.0;
            let (mut up, mut down) = (base, base);
            for (g, (i, s)) in shown.iter().enumerate() {
                let Some(v) = s.values[c] else { continue };
                let (from, to) = if stacked {
                    let top = if v >= 0.0 { &mut up } else { &mut down };
                    let from = *top;
                    *top += v;
                    (from, *top)
                } else {
                    (base, v)
                };
                let g = if stacked { 0 } else { g };
                let a = start + g as f32 * each + gap / 2.0;
                let b = a + (each - gap).max(1.0);
                let (p, mut q) = (across(from), across(to));
                // A small value still shows.
                if v != 0.0 && (p - q).abs() < 1.0 {
                    q = p + if (v > 0.0) != horizontal { -1.0 } else { 1.0 };
                }
                let rect = if horizontal { Rect::from_two_pos(pos2(p, a), pos2(q, b)) } else { Rect::from_two_pos(pos2(a, p), pos2(b, q)) };
                let color = if other == Some(c) && series.len() == 1 { st.other } else { self.series_color(&s.name, *i) };
                // Only the end away from the baseline is rounded: nw, ne, sw, se.
                let r = if stacked && g + 1 < shown.len() { 0.0 } else { round };
                let corners = match (horizontal, v >= 0.0) {
                    (false, true) => [r, r, 0.0, 0.0],
                    (false, false) => [0.0, 0.0, r, r],
                    (true, true) => [0.0, r, 0.0, r],
                    (true, false) => [r, 0.0, r, 0.0],
                };
                self.s.marks_layer.push(Prim::Rect { rect, fill: color, round: corners });
                if stacked && rect.width().min(rect.height()) > 3.0 {
                    let (a, b) = if horizontal {
                        (pos2(q, rect.top()), pos2(q, rect.bottom()))
                    } else {
                        (pos2(rect.left(), q), pos2(rect.right(), q))
                    };
                    self.s.marks_layer.push(Prim::Line { a, b, color: st.surface, width: 2.0 });
                }
                // The whole slot of a thin bar answers the pointer.
                let area = if horizontal { rect.expand2(vec2(3.0, gap / 2.0)) } else { rect.expand2(vec2(gap / 2.0, 3.0)) };
                self.s.marks.push(Mark {
                    at: rect.center(),
                    area: Some(area.intersect(plot)),
                    wedge: None,
                    title: labels[c].clone(),
                    name: s.name.clone(),
                    value: scale::full(v),
                    color,
                });
                if self.i.spec.labels && !stacked {
                    if horizontal && each >= 11.0 {
                        let (x, ax) = if v >= 0.0 { (q + 4.0, 0.0) } else { (q - 4.0, 1.0) };
                        self.data_label(pos2(x, rect.center().y), (ax, 0.5), v);
                    } else if !horizontal {
                        let (y, ay) = if v >= 0.0 { (q - 2.0, 1.0) } else { (q + 2.0, 0.0) };
                        self.data_label(pos2(rect.center().x, y), (0.5, ay), v);
                    }
                }
            }
        }
    }

    fn series_color(&self, name: &str, i: usize) -> Color32 {
        if name.starts_with("Other (") {
            self.i.style.other
        } else {
            self.i.style.series(i)
        }
    }

    /// Line or area over categories, such as names on the x axis.
    #[allow(clippy::too_many_arguments)]
    fn category_lines(
        &mut self,
        shown: &[(usize, &CategorySeries)],
        labels: &[String],
        range: std::ops::Range<usize>,
        values: Values,
        stacked: bool,
        along: &dyn Fn(f64) -> f32,
        across: &dyn Fn(f64) -> f32,
    ) {
        let st = self.i.style;
        let kind = self.i.spec.kind;
        self.s.hover = if kind == ChartKind::Scatter { Hover::Point } else { Hover::Column };
        // One neighbour either side, so lines run off the edges.
        let wide = range.start.saturating_sub(1)..(range.end + 1).min(labels.len());
        let mut floor: Vec<f64> = vec![values.base(); wide.len()];
        for &(i, s) in shown {
            let color = self.series_color(&s.name, i);
            let mut top = Vec::new();
            let mut bottom = Vec::new();
            let mut runs: Vec<(Vec<Pos2>, Vec<Pos2>)> = Vec::new();
            for (k, c) in wide.clone().enumerate() {
                let v = s.values[c].or(stacked.then_some(0.0));
                let Some(v) = v else {
                    if !top.is_empty() {
                        runs.push((std::mem::take(&mut top), std::mem::take(&mut bottom)));
                    }
                    continue;
                };
                let y = if stacked { floor[k] + v } else { v };
                let x = along(c as f64 + 0.5);
                let p = pos2(x, across(y));
                top.push(p);
                bottom.push(pos2(x, across(if stacked { floor[k] } else { values.base() })));
                if stacked {
                    floor[k] = y;
                }
                if s.values[c].is_some() && self.s.plot.x_range().contains(x) {
                    self.s.marks.push(Mark {
                        at: p,
                        area: None,
                        wedge: None,
                        title: labels[c].clone(),
                        name: s.name.clone(),
                        value: scale::full(v),
                        color,
                    });
                    if kind == ChartKind::Scatter {
                        self.s.marks_layer.push(Prim::Marker { at: p, r: 4.0, shape: i, fill: color, ring: st.surface });
                    }
                    if self.i.spec.labels {
                        self.data_label(p - vec2(0.0, 6.0), (0.5, 1.0), v);
                    }
                }
            }
            runs.push((top, bottom));
            if kind != ChartKind::Scatter {
                for (top, bottom) in runs {
                    self.line(top, bottom, color, stacked, kind == ChartKind::Area);
                }
            }
        }
    }

    /// One run of a line, with its area below.
    fn line(&mut self, top: Vec<Pos2>, bottom: Vec<Pos2>, color: Color32, stacked: bool, area: bool) {
        match top.len() {
            0 => return,
            1 => {
                let fill = self.i.style.surface;
                self.s.marks_layer.push(Prim::Marker { at: top[0], r: 4.0, shape: 0, fill: color, ring: fill });
                return;
            }
            _ => {}
        }
        if area {
            let shade = color.gamma_multiply(if stacked { 0.6 } else { 0.18 });
            self.s.marks_layer.push(Prim::Band { top: top.clone(), bottom, color: shade });
        }
        self.s.marks_layer.push(Prim::Path { points: top, color, width: 2.0 });
    }

    // ---- continuous charts ----------------------------------------------

    fn points(&mut self, mut area: Rect, time: Option<TimeKind>, series: &[PointSeries]) {
        let kind = self.i.spec.kind;
        let st = self.i.style;
        let scatter = kind == ChartKind::Scatter;
        let stacked = self.i.spec.stacked && kind == ChartKind::Area && !self.i.spec.log && series.len() > 1;
        if self.i.spec.legend && series.len() > 1 {
            let entries: Vec<_> = series.iter().enumerate().map(|(i, s)| (s.name.clone(), self.series_color(&s.name, i), i)).collect();
            area = self.legend(area, &entries);
        }
        let shown: Vec<(usize, &PointSeries)> = series.iter().enumerate().filter(|(_, s)| !self.i.hidden.contains(&s.name)).collect();

        let first = series.iter().filter_map(|s| s.points.first()).map(|p| p[0]).fold(f64::MAX, f64::min);
        let last = series.iter().filter_map(|s| s.points.last()).map(|p| p[0]).fold(f64::MIN, f64::max);
        let pad = if first < last {
            0.0
        } else if time.is_some() {
            43_200.0
        } else {
            1.0
        };
        let mut full = (first - pad, last + pad);
        if scatter && first < last {
            // Keep the outermost points off the frame.
            let room = (last - first) * 0.02;
            full = (first - room, last + room);
        }
        let (lo, hi) = self.i.view.unwrap_or(full);
        let smallest = if time.is_some() { 4.0 } else { (full.1 - full.0) / 1e6 };
        self.s.domain = Some(Domain { full, shown: (lo, hi), vertical: false, smallest });

        // Cumulative tops when stacked: the series share their x values.
        let mut tops: Vec<Vec<[f64; 2]>> = Vec::new();
        if stacked {
            let mut sum: Vec<f64> = Vec::new();
            for (_, s) in &shown {
                sum.resize(s.points.len(), 0.0);
                tops.push(
                    s.points
                        .iter()
                        .zip(&mut sum)
                        .map(|(p, t)| {
                            *t += p[1];
                            [p[0], *t]
                        })
                        .collect(),
                );
            }
        }

        let in_view: Vec<&[[f64; 2]]> = if stacked {
            tops.iter().map(|t| window(t, lo, hi)).collect()
        } else {
            shown.iter().map(|(_, s)| window(&s.points, lo, hi)).collect()
        };
        let (mut min, mut max) = (f64::MAX, f64::MIN);
        for p in in_view.iter().flat_map(|s| s.iter()).filter(|p| !p[1].is_nan()) {
            (min, max) = (min.min(p[1]), max.max(p[1]));
        }
        let mut values = Values::new(min, max, self.i.spec.log, kind == ChartKind::Area, 5);
        if scatter && !values.log && min <= max {
            let (a, b) = scale::nice_range(min, max, 5);
            values = Values { lo: a, hi: b, ..values };
        }
        values.whole = in_view.iter().flat_map(|s| s.iter()).all(|p| p[1].is_nan() || p[1].fract() == 0.0);

        self.axis_title_y(&mut area);
        let left = self.value_label_width(values);
        self.s.plot = Rect::from_min_max(pos2(area.left() + left, area.top() + 4.0), pos2(area.right() - 16.0, area.bottom() - 38.0));
        let plot = self.s.plot;
        let t = self.fit(&self.i.data.x_title, LABEL, plot.width());
        self.s.front.push(text(pos2(plot.center().x, area.bottom()), (0.5, 1.0), t, LABEL, st.muted));
        if plot.width() < 20.0 || plot.height() < 20.0 {
            return;
        }
        self.value_axis(values, false);

        let span = (hi - lo).max(f64::MIN_POSITIVE);
        let x_at = |x: f64| plot.left() + ((x - lo) / span) as f32 * plot.width();
        let y_at = |y: f64| plot.bottom() - plot.height() * values.at(y);
        let x_text = |x: f64| match time {
            Some(k) => scale::moment_text(x, k),
            None => scale::full(x),
        };
        let count = ((plot.width() / 70.0) as usize).clamp(3, 12);
        let ticks = match time {
            Some(k) => scale::time_ticks(lo, hi, count, k),
            None => {
                let (t, step) = scale::linear_ticks(lo, hi, count);
                t.into_iter().map(|v| (v, scale::tick_label(v, step))).collect()
            }
        };
        for (v, label) in ticks {
            let x = x_at(v);
            self.s.back.push(Prim::Line { a: pos2(x, plot.bottom()), b: pos2(x, plot.bottom() + 4.0), color: st.axis, width: 1.0 });
            self.s.front.push(text(pos2(x, plot.bottom() + 6.0), (0.5, 0.0), label, SMALL, st.muted));
        }

        let total: usize = in_view.iter().map(|s| s.len()).sum();
        let mut drawn = 0;
        self.s.hover = if scatter { Hover::Point } else { Hover::Column };
        // Stacked series are cut at the same places, chosen from the total.
        let cuts: Option<Vec<f64>> = stacked.then(|| {
            let outer = in_view.last().copied().unwrap_or_default();
            minmax(outer, (plot.width() * 2.0) as usize).iter().map(|p| p[0]).collect()
        });
        let mut floor: Vec<Pos2> = Vec::new();
        for (k, &(i, s)) in shown.iter().enumerate() {
            let color = self.series_color(&s.name, i);
            let points: Vec<[f64; 2]> = match &cuts {
                Some(xs) => xs.iter().filter_map(|x| tops[k].get(tops[k].partition_point(|p| p[0] < *x)).copied()).collect(),
                None if scatter => {
                    if total > SCATTER_ALL {
                        let cells = ((plot.width() / 3.0) as usize, (plot.height() / 3.0) as usize);
                        thin(in_view[k], (lo, hi), (values.lo, values.hi), cells.0.max(1), cells.1.max(1))
                            .into_iter()
                            .map(|n| in_view[k][n])
                            .collect()
                    } else {
                        in_view[k].to_vec()
                    }
                }
                None => minmax(in_view[k], (plot.width() * 2.0) as usize),
            };
            drawn += points.iter().filter(|p| p[0] >= lo && p[0] <= hi).count();
            // Numbers on hundreds of points would only hide the line.
            let labels = self.i.spec.labels && points.len() <= (plot.width() / 12.0) as usize;
            for p in points.iter().filter(|p| !p[1].is_nan() && p[0] >= lo && p[0] <= hi) {
                let at = pos2(x_at(p[0]), y_at(p[1]));
                // A stacked band shows the value of its own series.
                let own = if stacked { s.points.get(s.points.partition_point(|q| q[0] < p[0])).map_or(p[1], |q| q[1]) } else { p[1] };
                self.s.marks.push(Mark {
                    at,
                    area: None,
                    wedge: None,
                    title: x_text(p[0]),
                    name: s.name.clone(),
                    value: scale::full(own),
                    color,
                });
                if scatter {
                    let r = if total > 500 { 2.5 } else { 4.0 };
                    let ring = if total > 500 { color } else { st.surface };
                    self.s.marks_layer.push(Prim::Marker { at, r, shape: i, fill: color, ring });
                }
                if labels {
                    self.data_label(at - vec2(0.0, 6.0), (0.5, 1.0), own);
                }
            }
            if scatter {
                continue;
            }
            let base = y_at(values.base());
            if stacked {
                let top: Vec<Pos2> = points.iter().map(|p| pos2(x_at(p[0]), y_at(p[1]))).collect();
                let bottom = if floor.len() == top.len() { floor.clone() } else { top.iter().map(|p| pos2(p.x, base)).collect() };
                self.line(top.clone(), bottom, color, true, true);
                floor = top;
                continue;
            }
            for run in points.split(|p| p[1].is_nan()).filter(|r| !r.is_empty()) {
                let top: Vec<Pos2> = run.iter().map(|p| pos2(x_at(p[0]), y_at(p[1]))).collect();
                let bottom = top.iter().map(|p| pos2(p.x, base)).collect();
                self.line(top, bottom, color, false, kind == ChartKind::Area);
            }
        }
        if drawn * 10 < total * 9 {
            let how = if scatter { tr("overlapping ones once") } else { tr("peaks kept") };
            let t = tr!(
                "{drawn} of {total} points drawn ({how}); zoom for all",
                drawn = scale::grouped(drawn as f64, 0),
                total = scale::grouped(total as f64, 0),
                how = how
            );
            let t = self.fit(&t, SMALL, plot.width() - 8.0);
            self.s.front.push(text(pos2(plot.right() - 4.0, plot.top() + 2.0), (1.0, 0.0), t, SMALL, st.muted));
        }
    }

    // ---- pie and cards ---------------------------------------------------

    fn pie(&mut self, mut area: Rect, labels: &[String], series: &CategorySeries, other: Option<usize>) {
        let st = self.i.style;
        let color = |i: usize| if other == Some(i) { st.other } else { st.series(i) };
        if self.i.spec.legend {
            let entries: Vec<_> = labels.iter().enumerate().map(|(i, l)| (l.clone(), color(i), i)).collect();
            area = self.legend(area, &entries);
        }
        let value = |i: usize| series.values[i].filter(|_| !self.i.hidden.contains(&labels[i])).unwrap_or(0.0);
        let total: f64 = (0..labels.len()).map(value).sum();
        self.s.plot = area;
        self.s.hover = Hover::Mark;
        let center = area.center();
        // Room around the pie for the labels.
        let outer = (area.height() / 2.0 - 16.0).min(area.width() / 2.0 - 100.0).max(20.0);
        let inner = if self.i.spec.kind == ChartKind::Donut { outer * 0.58 } else { 0.0 };
        if total <= 0.0 {
            self.s.front.push(text(center, (0.5, 0.5), tr("Every slice is hidden"), LABEL, st.muted));
            return;
        }
        let tau = std::f64::consts::TAU;
        let mut at = 0.0;
        let mut slices = Vec::new();
        for i in 0..labels.len() {
            let v = value(i);
            if v <= 0.0 {
                continue;
            }
            // Clockwise from twelve o'clock.
            let from = at / total * tau - tau / 4.0;
            at += v;
            let to = at / total * tau - tau / 4.0;
            slices.push((i, v, from as f32, to as f32));
        }
        for &(i, _, from, to) in &slices {
            self.s.marks_layer.push(Prim::Wedge { center, inner, outer, from, to, color: color(i) });
        }
        if slices.len() > 1 {
            for &(_, _, from, _) in &slices {
                let dir = vec2(from.cos(), from.sin());
                self.s.marks_layer.push(Prim::Line { a: center + dir * inner, b: center + dir * outer, color: st.surface, width: 2.0 });
            }
        }
        let mut used: Vec<Rect> = Vec::new();
        for &(i, v, from, to) in &slices {
            let share = v / total;
            let percent = if share < 0.0995 { format!("{:.1}%", share * 100.0) } else { format!("{:.0}%", share * 100.0) };
            self.s.marks.push(Mark {
                at: center,
                area: None,
                wedge: Some((center, inner, outer, from, to)),
                title: labels[i].clone(),
                name: series.name.clone(),
                value: format!("{}  ({percent})", scale::full(v)),
                color: color(i),
            });
            if share < 0.03 {
                continue;
            }
            let mid = (from + to) / 2.0;
            let dir = vec2(mid.cos(), mid.sin());
            let at = center + dir * (outer + 8.0);
            let right = dir.x >= 0.0;
            let room = if right { area.right() - at.x } else { at.x - area.left() };
            let label = if self.i.spec.labels { format!("{}: {} ({percent})", labels[i], scale::compact(v)) } else { percent };
            let label = self.fit(&label, SMALL, room);
            let w = self.measure(&label, SMALL);
            let ax = if dir.x.abs() < 0.2 {
                0.5
            } else if right {
                0.0
            } else {
                1.0
            };
            let ay = (1.0 - dir.y) / 2.0;
            let rect = Rect::from_min_size(at - vec2(w * ax, 13.0 * ay), vec2(w, 13.0));
            if !used.iter().any(|u| u.intersects(rect)) {
                used.push(rect);
                self.s.front.push(text(at, (ax, ay), label, SMALL, st.ink));
            }
        }
        if inner > 30.0 {
            let t = self.fit(&scale::compact(total), 20.0, inner * 1.7);
            self.s.front.push(text(center, (0.5, 0.7), t, 20.0, st.ink));
            self.s.front.push(text(center + vec2(0.0, 8.0), (0.5, 0.0), "total", SMALL, st.muted));
        }
    }

    fn cards(&mut self, area: Rect, cards: &[Metric]) {
        let st = self.i.style;
        self.s.plot = area;
        self.s.hover = Hover::Mark;
        let n = cards.len();
        let columns = ((area.width() / 200.0) as usize).clamp(1, n.max(1));
        let rows = n.div_ceil(columns);
        let w = ((area.width() - 12.0 * (columns - 1) as f32) / columns as f32).min(320.0);
        let h = ((area.height() - 12.0 * (rows - 1) as f32) / rows as f32).clamp(50.0, 130.0);
        let size = vec2(w * columns as f32 + 12.0 * (columns - 1) as f32, h * rows as f32 + 12.0 * (rows - 1) as f32);
        let start = area.center() - size / 2.0;
        for (k, m) in cards.iter().enumerate() {
            let at = start + vec2((k % columns) as f32 * (w + 12.0), (k / columns) as f32 * (h + 12.0));
            let tile = Rect::from_min_size(at, vec2(w, h));
            self.s.back.push(Prim::Rect { rect: tile, fill: st.grid, round: [8.0; 4] });
            self.s.back.push(Prim::Rect { rect: tile.shrink(1.0), fill: st.surface, round: [7.0; 4] });
            let label = self.fit(&m.label, LABEL, w - 20.0);
            self.s.front.push(text(tile.center_top() + vec2(0.0, 10.0), (0.5, 0.0), label, LABEL, st.muted));
            let shown = m.value.map_or_else(|| "NULL".to_string(), scale::full);
            // As large as fits, shortened when even that is too wide.
            let mut font = (h * 0.34).clamp(18.0, 40.0);
            let mut t = shown.clone();
            while font > 18.0 && self.measure(&t, font) > w - 20.0 {
                font -= 2.0;
            }
            if self.measure(&t, font) > w - 20.0 {
                t = m.value.map_or(t, scale::compact);
            }
            self.s.front.push(text(tile.center() + vec2(0.0, 8.0), (0.5, 0.5), t, font, st.ink));
            self.s.marks.push(Mark {
                at: tile.center(),
                area: Some(tile),
                wedge: None,
                title: m.label.clone(),
                name: trn!("{grouped} value(s)", "{grouped} value(s)", m.rows, grouped = scale::grouped(m.rows as f64, 0)),
                value: shown,
                color: st.series(0),
            });
        }
    }
}

pub fn build(i: &Input) -> Scene {
    let empty = Rect::ZERO;
    let mut b = Builder {
        i,
        labelled: Vec::new(),
        s: Scene {
            size: i.size,
            back: Vec::new(),
            marks_layer: Vec::new(),
            front: Vec::new(),
            plot: empty,
            marks: Vec::new(),
            hover: Hover::Mark,
            legend: Vec::new(),
            domain: None,
        },
    };
    let area = b.frame();
    match &i.data.data {
        Data::Categories { labels, series, other } if i.spec.kind.is_pie() => b.pie(area, labels, &series[0], *other),
        Data::Categories { labels, series, other } => b.categories(area, labels, series, *other),
        Data::Points { time, series } => b.points(area, *time, series),
        Data::Cards(cards) => b.cards(area, cards),
    }
    b.s
}

/// Zoom a window by `factor` (below 1 zooms in) around the fraction `at`.
/// `None` when the whole axis is in view again.
pub fn zoom(d: Domain, factor: f64, at: f64) -> Option<(f64, f64)> {
    let full = d.full.1 - d.full.0;
    let span = d.shown.1 - d.shown.0;
    let new = (span * factor).clamp(d.smallest.min(full), full);
    if new >= full * 0.999 {
        return None;
    }
    let anchor = d.shown.0 + span * at;
    let lo = (anchor - new * at).clamp(d.full.0, d.full.1 - new);
    Some((lo, lo + new))
}

/// Move a window by a fraction of its width.
pub fn pan(d: Domain, by: f64) -> Option<(f64, f64)> {
    let span = d.shown.1 - d.shown.0;
    if span >= (d.full.1 - d.full.0) * 0.999 {
        return None;
    }
    let lo = (d.shown.0 + span * by).clamp(d.full.0, d.full.1 - span);
    Some((lo, lo + span))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlvanta_core::chart::{self, ChartSpec};
    use sqlvanta_core::db::{Cell, ColumnMeta, ResultSet};

    fn result(rows: usize) -> ResultSet {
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
        ResultSet {
            columns: vec![column("k"), column("a"), column("b")],
            rows: (0..rows).map(|i| vec![Cell::Text(format!("item {i} <&>")), Cell::Int(i as i64 - 2), Cell::Int(3)]).collect(),
            truncated: false,
            total_rows: rows as u64,
        }
    }

    fn scene(rows: usize, spec: ChartSpec, hidden: &[&str], view: Option<(f64, f64)>) -> Scene {
        let rs = result(rows);
        let columns = chart::profile(&rs, None);
        let data = chart::prepare(&rs, None, &columns, &spec).unwrap();
        let hidden = hidden.iter().map(|s| s.to_string()).collect();
        let measure = |t: &str, size: f32| t.chars().count() as f32 * size * 0.55;
        build(&Input {
            data: &data,
            spec: &spec,
            notes: &data.notes,
            hidden: &hidden,
            view,
            size: vec2(700.0, 400.0),
            style: Style::new(false),
            measure: &measure,
        })
    }

    fn spec(kind: ChartKind) -> ChartSpec {
        ChartSpec { kind, x: Some("k".into()), ys: vec!["a".into(), "b".into()], legend: true, labels: true, ..Default::default() }
    }

    #[test]
    fn every_kind_draws_inside_the_picture() {
        for kind in ChartKind::ALL {
            let mut s = spec(kind);
            if kind.is_pie() {
                s.ys = vec!["b".into()];
            }
            for stacked in [false, true] {
                s.stacked = stacked;
                let out = scene(12, s.clone(), &[], None);
                assert!(!out.marks.is_empty(), "{kind:?}");
                let all = Rect::from_min_size(Pos2::ZERO, out.size).expand(1.0);
                assert!(all.contains_rect(out.plot), "{kind:?} {:?}", out.plot);
                for m in &out.marks {
                    assert!(all.contains(m.at), "{kind:?} {:?}", m.at);
                }
            }
        }
    }

    #[test]
    fn legend_hides_and_zoom_narrows() {
        let all = scene(12, spec(ChartKind::Column), &[], None);
        assert_eq!((all.legend.len(), all.marks.len()), (2, 24));
        let one = scene(12, spec(ChartKind::Column), &["a"], None);
        assert_eq!((one.legend.len(), one.marks.len()), (2, 12));
        let zoomed = scene(12, spec(ChartKind::Column), &[], Some((2.0, 6.0)));
        assert_eq!(zoomed.marks.len(), 8);

        let d = all.domain.unwrap();
        let (lo, hi) = zoom(d, 0.5, 0.5).unwrap();
        assert_eq!((lo, hi), (3.0, 9.0));
        assert_eq!(zoom(d, 2.0, 0.5), None);
        assert_eq!(pan(d, 0.5), None);
        assert_eq!(pan(Domain { shown: (3.0, 9.0), ..d }, 1.0), Some((6.0, 12.0)));
    }

    #[test]
    fn long_text_is_cut() {
        let measure = |t: &str, _: f32| t.chars().count() as f32;
        assert_eq!(fit("abcdefgh", 1.0, 5.0, &measure), "abcd…");
        assert_eq!(fit("ab", 1.0, 5.0, &measure), "ab");
    }
}
