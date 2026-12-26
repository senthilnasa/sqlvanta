//! Live server dashboard: KPI tiles, time-series charts and the raw status /
//! variable listings.

use crate::i18n::tr;
use std::time::{Duration, Instant};

use egui::{Color32, RichText};
use sqlvanta_core::dashboard::{names, Metric, Sampler, Snapshot, Unit, NOTE};
use sqlvanta_core::profile::EngineKind;
use sqlvanta_core::Error;
use uuid::Uuid;

use super::{AppCtx, ServerHandle, TabView};
use crate::runtime::{self, Task};
use crate::theme;

const HISTORY_POINTS: usize = 150;
const INTERVALS: [u32; 4] = [1, 2, 5, 10];

/// Tiles in display order; metrics not listed here are appended.
const TILE_ORDER: [&str; 14] = [
    names::CONNECTIONS,
    names::RUNNING_THREADS,
    names::QUERIES_PER_SEC,
    names::TRANSACTIONS_PER_SEC,
    names::UPTIME,
    names::BUFFER_HIT_RATIO,
    names::SLOW_QUERIES,
    names::BYTES_IN_PER_SEC,
    names::BYTES_OUT_PER_SEC,
    names::DEADLOCKS,
    names::TEMP_FILES,
    names::PAGE_LIFE_EXPECTANCY,
    names::DATABASE_SIZE,
    names::FREE_PAGES,
];

/// Charts in display order (only those with data are drawn).
const CHARTS: [&str; 23] = [
    names::QUERIES_PER_SEC,
    names::TRANSACTIONS_PER_SEC,
    names::CONNECTIONS,
    names::RUNNING_THREADS,
    names::BYTES_IN_PER_SEC,
    names::BYTES_OUT_PER_SEC,
    names::PACKETS_IN_PER_SEC,
    names::PACKETS_OUT_PER_SEC,
    names::ROWS_RETURNED_PER_SEC,
    names::ROWS_FETCHED_PER_SEC,
    names::DISK_READ_PER_SEC,
    names::CACHE_READ_PER_SEC,
    names::BUFFER_HIT_RATIO,
    names::SELECTS_PER_SEC,
    names::INSERTS_PER_SEC,
    names::UPDATES_PER_SEC,
    names::DELETES_PER_SEC,
    names::ROWS_INSERTED_PER_SEC,
    names::ROWS_UPDATED_PER_SEC,
    names::ROWS_DELETED_PER_SEC,
    names::TEMP_WRITTEN_PER_SEC,
    names::COMMITS_PER_SEC,
    names::SLOW_QUERIES_PER_MIN,
];

#[derive(PartialEq, Clone, Copy)]
enum View {
    Overview,
    Status,
    Variables,
}

type Pairs = Result<Vec<(String, String)>, PollError>;

#[derive(Debug, Clone)]
enum PollError {
    Unsupported(String),
    Failed(String),
}

fn poll_error(e: Error) -> PollError {
    match e {
        Error::Unsupported { server, what } => {
            PollError::Unsupported(tr!("{what} is not supported on {server}", what = what, server = server))
        }
        other => PollError::Failed(other.to_string()),
    }
}

pub struct DashboardTab {
    id: Uuid,
    server: ServerHandle,
    sampler: Sampler,
    interval: u32,
    paused: bool,
    last_poll: Option<Instant>,
    poll: Task<Pairs>,
    raw: Vec<(String, String)>,
    unsupported: Option<String>,
    error: Option<String>,
    view: View,
    status_filter: String,
    var_filter: String,
    var_global: bool,
    vars: Option<Result<Vec<(String, String)>, String>>,
    vars_task: Task<Result<Vec<(String, String)>, String>>,
    vars_for_global: bool,
}

impl DashboardTab {
    pub fn new(server: ServerHandle) -> Self {
        Self {
            id: Uuid::new_v4(),
            server,
            sampler: Sampler::new(HISTORY_POINTS),
            interval: 2,
            paused: false,
            last_poll: None,
            poll: Task::idle(),
            raw: Vec::new(),
            unsupported: None,
            error: None,
            view: View::Overview,
            status_filter: String::new(),
            var_filter: String::new(),
            var_global: true,
            vars: None,
            vars_task: Task::idle(),
            vars_for_global: true,
        }
    }

    fn start_poll(&mut self, egui_ctx: &egui::Context) {
        let session = self.server.session.clone();
        self.last_poll = Some(Instant::now());
        self.poll = runtime::spawn(egui_ctx, async move {
            let mut c = session.conn().await.map_err(poll_error)?;
            c.status().await.map_err(poll_error)
        });
    }

    fn start_vars(&mut self, egui_ctx: &egui::Context) {
        let session = self.server.session.clone();
        let global = self.var_global;
        self.vars_for_global = global;
        self.vars = None;
        self.vars_task = runtime::spawn(egui_ctx, async move {
            let mut c = session.conn().await.map_err(|e| e.to_string())?;
            c.variables(global).await.map_err(|e| e.to_string())
        });
    }

    fn handle_poll(&mut self, res: Pairs) {
        match res {
            Ok(pairs) => {
                self.error = None;
                self.unsupported = None;
                self.sampler.feed(Snapshot::now(&pairs));
                self.raw = pairs;
            }
            Err(PollError::Unsupported(m)) => {
                self.unsupported = Some(m);
                self.paused = true;
            }
            Err(PollError::Failed(m)) => self.error = Some(m),
        }
    }

    fn header(&mut self, ui: &mut egui::Ui) {
        let info = self.server.session.info();
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(&self.server.name).strong().size(16.0));
            ui.label(format!("{} {}", info.flavor.name(), info.version));
            ui.label(if info.tls {
                RichText::new("🔒 TLS").color(theme::success())
            } else {
                RichText::new(tr("no TLS")).color(theme::muted(ui))
            });
            ui.label(RichText::new(tr!("user {current_user}", current_user = info.current_user)).color(theme::muted(ui)));
        });
    }

    fn controls(&mut self, ui: &mut egui::Ui, egui_ctx: &egui::Context) {
        ui.horizontal_wrapped(|ui| {
            ui.selectable_value(&mut self.view, View::Overview, tr("Overview"));
            ui.selectable_value(&mut self.view, View::Status, tr!("Status ({count})", count = self.raw.len()));
            ui.selectable_value(&mut self.view, View::Variables, tr("Server variables"));
            ui.separator();
            ui.label(tr("Refresh every"));
            egui::ComboBox::from_id_salt(("dash-interval", self.id)).selected_text(format!("{} s", self.interval)).width(60.0).show_ui(
                ui,
                |ui| {
                    for i in INTERVALS {
                        ui.selectable_value(&mut self.interval, i, format!("{i} s"));
                    }
                },
            );
            let label = if self.paused { tr("▶ Resume") } else { tr("⏸ Pause") };
            if ui.add_enabled(self.unsupported.is_none(), egui::Button::new(label)).clicked() {
                self.paused = !self.paused;
            }
            if ui.add_enabled(!self.poll.is_running() && self.unsupported.is_none(), egui::Button::new(tr("↻ Now"))).clicked() {
                self.start_poll(egui_ctx);
            }
            if ui.button(tr("Clear history")).clicked() {
                self.sampler.reset();
            }
            if self.poll.is_running() {
                ui.spinner();
            }
        });
    }

    fn overview(&self, ui: &mut egui::Ui) {
        let latest = &self.sampler.latest;
        if latest.is_empty() {
            ui.add_space(12.0);
            ui.label(RichText::new(tr("Waiting for the first sample…")).color(theme::muted(ui)));
            return;
        }
        if let Some((_, note)) = self.raw.iter().find(|(k, _)| k == NOTE) {
            ui.label(RichText::new(crate::i18n::tr_or(note)).color(theme::warning()));
        }
        // Measure before drawing: anything that overflows widens the Ui.
        let full_width = ui.available_width();
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            let full_width = full_width - 12.0; // room for the scroll bar
                                                // KPI tiles.
            let mut tiles: Vec<&Metric> = Vec::new();
            for n in TILE_ORDER {
                if let Some(m) = latest.iter().find(|m| m.name == n) {
                    tiles.push(m);
                }
            }
            for m in latest {
                if !TILE_ORDER.contains(&m.name.as_str()) && !CHARTS.contains(&m.name.as_str()) {
                    tiles.push(m);
                }
            }
            // Frames can't be wrapped by egui (their size is known only after
            // drawing), so lay the tiles out on a computed grid.
            let spacing = ui.spacing().item_spacing.x;
            let per_row = ((full_width + spacing) / (150.0 + spacing)).floor().max(1.0) as usize;
            let tile_w = (full_width - spacing * (per_row as f32 - 1.0)) / per_row as f32;
            for row in tiles.chunks(per_row) {
                ui.horizontal(|ui| {
                    for m in row {
                        tile(ui, m, tile_w);
                    }
                });
            }
            ui.add_space(8.0);

            // Charts.
            let charts: Vec<&str> = CHARTS.iter().copied().filter(|n| self.sampler.history.len(n) >= 1).collect();
            if charts.is_empty() {
                return;
            }
            let cols = ((full_width / 380.0).floor() as usize).clamp(1, 4);
            let w = (full_width - spacing * (cols as f32 - 1.0)) / cols as f32;
            for row in charts.chunks(cols) {
                ui.horizontal(|ui| {
                    for name in row {
                        let unit = latest.iter().find(|m| m.name == *name).map(|m| m.unit).unwrap_or(Unit::Count);
                        let values = self.sampler.history.values(name);
                        let times: Vec<String> = self
                            .sampler
                            .history
                            .points(name)
                            .map(|p| p.at.with_timezone(&chrono::Local).format("%H:%M:%S").to_string())
                            .collect();
                        chart(ui, name, &values, &times, unit, egui::vec2(w, 150.0));
                    }
                });
                ui.add_space(4.0);
            }
        });
    }

    fn status_view(&mut self, ui: &mut egui::Ui) {
        pairs_grid(ui, "status", &self.raw, &mut self.status_filter);
    }

    fn variables_view(&mut self, ui: &mut egui::Ui, egui_ctx: &egui::Context) {
        if let Some(r) = self.vars_task.take() {
            self.vars = Some(r);
        }
        if self.vars.is_none() && !self.vars_task.is_running() {
            self.start_vars(egui_ctx);
        }
        ui.horizontal(|ui| {
            // Only MySQL and MariaDB keep the two apart.
            if self.server.session.kind() == EngineKind::MySql {
                ui.selectable_value(&mut self.var_global, true, tr("Global"));
                ui.selectable_value(&mut self.var_global, false, tr("Session"));
            } else {
                ui.label(RichText::new(tr("Read only")).color(theme::muted(ui)));
            }
            if ui.button(tr("↻ Reload")).clicked() || self.var_global != self.vars_for_global {
                self.start_vars(egui_ctx);
            }
            if self.vars_task.is_running() {
                ui.spinner();
            }
        });
        match &self.vars {
            None => {}
            Some(Err(e)) => {
                ui.colored_label(theme::danger(), e);
            }
            Some(Ok(v)) => {
                let v = v.clone();
                pairs_grid(ui, "vars", &v, &mut self.var_filter);
            }
        }
    }
}

fn pairs_grid(ui: &mut egui::Ui, salt: &str, pairs: &[(String, String)], filter: &mut String) {
    ui.horizontal(|ui| {
        ui.label("🔍");
        ui.add(egui::TextEdit::singleline(filter).hint_text(tr("Filter by name or value")).desired_width(260.0));
        if ui.button("✖").clicked() {
            filter.clear();
        }
    });
    let shown = filter_pairs(pairs, filter);
    ui.label(RichText::new(tr!("{count} of {count2}", count = shown.len(), count2 = pairs.len())).small().color(theme::muted(ui)));
    egui::ScrollArea::both().id_salt(salt).auto_shrink([false, false]).show(ui, |ui| {
        egui::Grid::new(("pairs", salt)).striped(true).num_columns(2).min_col_width(240.0).show(ui, |ui| {
            ui.strong(tr("Name"));
            ui.strong(tr("Value"));
            ui.end_row();
            for (k, v) in shown {
                ui.label(RichText::new(k).monospace());
                ui.label(RichText::new(v).monospace());
                ui.end_row();
            }
        });
    });
}

/// Pairs whose name or value contains `filter` (case-insensitive).
fn filter_pairs<'a>(pairs: &'a [(String, String)], filter: &str) -> Vec<(&'a str, &'a str)> {
    let f = filter.trim().to_lowercase();
    pairs
        .iter()
        .filter(|(k, v)| f.is_empty() || k.to_lowercase().contains(&f) || v.to_lowercase().contains(&f))
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect()
}

fn tile(ui: &mut egui::Ui, m: &Metric, width: f32) {
    let inner = width - 24.0 - 2.0; // margins and stroke
    egui::Frame::new()
        .fill(ui.visuals().faint_bg_color)
        .stroke(ui.visuals().widgets.noninteractive.bg_stroke)
        .corner_radius(6.0)
        .inner_margin(egui::Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.set_width(inner);
            // Name above value, so that all tiles have one height.
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.add(egui::Label::new(RichText::new(crate::i18n::tr_or(&m.name)).small().color(theme::muted(ui))).truncate());
                ui.add(egui::Label::new(RichText::new(m.display()).size(20.0).strong()).extend());
            });
        });
}

/// Axis range for a series: non-negative data starts at 0; the top is
/// rounded up to a "nice" number (1, 2, 5 × 10ⁿ). Percent data is 0–100.
pub fn axis_range(values: &[f64], unit: Unit) -> (f64, f64) {
    if unit == Unit::Percent {
        return (0.0, 100.0);
    }
    let finite = values.iter().copied().filter(|v| v.is_finite());
    let max = finite.clone().fold(f64::MIN, f64::max);
    let min = finite.fold(f64::MAX, f64::min);
    if max == f64::MIN {
        return (0.0, 1.0);
    }
    let lo = if min >= 0.0 { 0.0 } else { -nice_ceil(-min) };
    let hi = if max <= 0.0 { 0.0 } else { nice_ceil(max) };
    if hi <= lo {
        (lo, lo + 1.0)
    } else {
        (lo, hi)
    }
}

fn nice_ceil(v: f64) -> f64 {
    if v <= 0.0 {
        return 1.0;
    }
    let exp = v.log10().floor();
    let base = 10f64.powf(exp);
    let f = v / base;
    let nice = if f <= 1.0 {
        1.0
    } else if f <= 2.0 {
        2.0
    } else if f <= 5.0 {
        5.0
    } else {
        10.0
    };
    nice * base
}

/// Map a series into `rect` as screen points (newest at the right edge when
/// the buffer is full; shorter series are left-aligned across `capacity`).
pub fn map_points(values: &[f64], rect: egui::Rect, lo: f64, hi: f64, capacity: usize) -> Vec<egui::Pos2> {
    let span = if hi > lo { hi - lo } else { 1.0 };
    let n = capacity.max(values.len()).max(2);
    values
        .iter()
        .enumerate()
        .map(|(i, v)| {
            let x = rect.left() + rect.width() * (i as f32 / (n - 1) as f32);
            let t = ((v - lo) / span).clamp(0.0, 1.0) as f32;
            egui::pos2(x, rect.bottom() - rect.height() * t)
        })
        .collect()
}

fn fmt_axis(v: f64, unit: Unit) -> String {
    Metric { name: String::new(), value: v, unit }.display()
}

fn series_color(name: &str) -> Color32 {
    match name {
        names::QUERIES_PER_SEC | names::SELECTS_PER_SEC | names::TRANSACTIONS_PER_SEC | names::ROWS_RETURNED_PER_SEC => theme::ACCENT,
        names::BYTES_IN_PER_SEC | names::PACKETS_IN_PER_SEC | names::INSERTS_PER_SEC | names::ROWS_INSERTED_PER_SEC => theme::success(),
        names::COMMITS_PER_SEC | names::DISK_READ_PER_SEC => theme::success(),
        names::BYTES_OUT_PER_SEC | names::PACKETS_OUT_PER_SEC | names::UPDATES_PER_SEC | names::ROWS_UPDATED_PER_SEC => theme::warning(),
        names::CONNECTIONS | names::TEMP_WRITTEN_PER_SEC => theme::warning(),
        names::DELETES_PER_SEC | names::ROWS_DELETED_PER_SEC | names::SLOW_QUERIES_PER_MIN => theme::danger(),
        _ => Color32::from_rgb(0x8b, 0x5c, 0xf6),
    }
}

fn chart(ui: &mut egui::Ui, name: &str, values: &[f64], times: &[String], unit: Unit, size: egui::Vec2) {
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 6.0, ui.visuals().faint_bg_color);
    painter.rect_stroke(rect, 6.0, ui.visuals().widgets.noninteractive.bg_stroke, egui::StrokeKind::Inside);
    let muted = theme::muted(ui);
    painter.text(
        rect.left_top() + egui::vec2(8.0, 6.0),
        egui::Align2::LEFT_TOP,
        crate::i18n::tr_or(name),
        egui::FontId::proportional(12.0),
        ui.visuals().text_color(),
    );
    if let Some(last) = values.last() {
        painter.text(
            rect.right_top() + egui::vec2(-8.0, 6.0),
            egui::Align2::RIGHT_TOP,
            fmt_axis(*last, unit),
            egui::FontId::proportional(12.0),
            muted,
        );
    }

    let (lo, hi) = axis_range(values, unit);
    let small = egui::FontId::proportional(10.0);
    // As wide as the longer axis label needs.
    let labels = [hi, lo].map(|v| painter.layout_no_wrap(fmt_axis(v, unit), small.clone(), muted).size().x);
    let left = (labels[0].max(labels[1]) + 16.0).max(52.0);
    let plot = egui::Rect::from_min_max(rect.min + egui::vec2(left, 26.0), rect.max - egui::vec2(8.0, 8.0));
    let grid = ui.visuals().widgets.noninteractive.bg_stroke;
    for t in [0.0f32, 0.5, 1.0] {
        let y = plot.bottom() - plot.height() * t;
        painter.hline(plot.x_range(), y, egui::Stroke::new(0.5, grid.color));
    }
    painter.text(egui::pos2(plot.left() - 4.0, plot.top()), egui::Align2::RIGHT_CENTER, fmt_axis(hi, unit), small.clone(), muted);
    painter.text(egui::pos2(plot.left() - 4.0, plot.bottom()), egui::Align2::RIGHT_CENTER, fmt_axis(lo, unit), small, muted);

    let color = series_color(name);
    let pts = map_points(values, plot, lo, hi, HISTORY_POINTS);
    if pts.len() >= 2 {
        painter.add(egui::Shape::line(pts.clone(), egui::Stroke::new(1.8, color)));
    } else if let Some(p) = pts.first() {
        painter.circle_filled(*p, 3.0, color);
    }

    if let Some(pos) = resp.hover_pos() {
        if plot.expand(4.0).contains(pos) && !pts.is_empty() {
            let idx =
                pts.iter().enumerate().min_by(|a, b| (a.1.x - pos.x).abs().total_cmp(&(b.1.x - pos.x).abs())).map(|(i, _)| i).unwrap_or(0);
            let p = pts[idx];
            painter.vline(p.x, plot.y_range(), egui::Stroke::new(1.0, muted));
            painter.circle_filled(p, 4.0, color);
            let text = format!("{}  {}", times.get(idx).map(String::as_str).unwrap_or(""), fmt_axis(values[idx], unit));
            egui::Tooltip::always_open(ui.ctx().clone(), ui.layer_id(), resp.id.with("tip"), egui::PopupAnchor::Pointer).show(|ui| {
                ui.label(text);
            });
        }
    }
}

impl TabView for DashboardTab {
    fn title(&self) -> String {
        tr("Dashboard").into()
    }
    fn icon(&self) -> crate::icons::Icon {
        crate::icons::Icon::Chart
    }
    fn server(&self) -> Option<Uuid> {
        Some(self.server.id)
    }
    fn key(&self) -> Option<String> {
        Some(format!("dashboard:{}", self.server.id))
    }
    fn ui(&mut self, ui: &mut egui::Ui, _ctx: &mut AppCtx) {
        let egui_ctx = ui.ctx().clone();
        if let Some(r) = self.poll.take() {
            self.handle_poll(r);
        }
        let due = self.last_poll.map(|t| t.elapsed() >= Duration::from_secs(self.interval as u64)).unwrap_or(true);
        if !self.paused && self.unsupported.is_none() && !self.poll.is_running() && due {
            self.start_poll(&egui_ctx);
        }
        if !self.paused && self.unsupported.is_none() {
            egui_ctx.request_repaint_after(Duration::from_millis(500));
        }

        self.header(ui);
        ui.separator();
        if let Some(m) = &self.unsupported {
            ui.add_space(8.0);
            ui.label(RichText::new(tr!("The dashboard is not available: {m}.", m = m)).color(theme::warning()));
            return;
        }
        self.controls(ui, &egui_ctx);
        if let Some(e) = &self.error {
            ui.colored_label(theme::danger(), tr!("Last poll failed: {e}", e = e));
        }
        ui.separator();
        match self.view {
            View::Overview => self.overview(ui),
            View::Status => self.status_view(ui),
            View::Variables => self.variables_view(ui, &egui_ctx),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nice_numbers() {
        assert_eq!(nice_ceil(0.3), 0.5);
        assert_eq!(nice_ceil(7.0), 10.0);
        assert_eq!(nice_ceil(120.0), 200.0);
        assert_eq!(nice_ceil(1.0), 1.0);
    }

    #[test]
    fn ranges() {
        assert_eq!(axis_range(&[1.0, 3.2, 2.0], Unit::PerSec), (0.0, 5.0));
        assert_eq!(axis_range(&[], Unit::Count), (0.0, 1.0));
        assert_eq!(axis_range(&[0.0, 0.0], Unit::Count), (0.0, 1.0));
        assert_eq!(axis_range(&[10.0], Unit::Percent), (0.0, 100.0));
        assert_eq!(axis_range(&[-3.0, 8.0], Unit::Count), (-5.0, 10.0));
    }

    #[test]
    fn point_mapping() {
        let r = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(100.0, 50.0));
        let p = map_points(&[0.0, 10.0], r, 0.0, 10.0, 2);
        assert_eq!(p[0], egui::pos2(0.0, 50.0));
        assert_eq!(p[1], egui::pos2(100.0, 0.0));
        // Short series are left-aligned across the capacity.
        let p = map_points(&[5.0, 5.0], r, 0.0, 10.0, 11);
        assert!((p[1].x - 10.0).abs() < 1e-4);
        // Values outside the range are clamped.
        let p = map_points(&[99.0], r, 0.0, 10.0, 2);
        assert_eq!(p[0].y, 0.0);
    }

    #[test]
    fn filtering() {
        let pairs = vec![("Threads_connected".to_string(), "5".to_string()), ("Uptime".to_string(), "100".to_string())];
        assert_eq!(filter_pairs(&pairs, "THREADS").len(), 1);
        assert_eq!(filter_pairs(&pairs, "100").len(), 1);
        assert_eq!(filter_pairs(&pairs, "").len(), 2);
    }
}
