//! Axis ticks and the way values are written.

use chrono::{DateTime, Datelike, NaiveDate};

/// A step of 1, 2 or 5 times a power of ten that cuts `span` into about
/// `count` parts.
pub fn nice_step(span: f64, count: usize) -> f64 {
    let raw = span / count.max(1) as f64;
    if !raw.is_finite() || raw <= 0.0 {
        return 1.0;
    }
    let base = 10f64.powf(raw.log10().floor());
    let f = raw / base;
    base * if f <= 1.0 {
        1.0
    } else if f <= 2.0 {
        2.0
    } else if f <= 5.0 {
        5.0
    } else {
        10.0
    }
}

/// Widen `lo..hi` to whole steps. A flat range gets room around its value.
pub fn nice_range(lo: f64, hi: f64, count: usize) -> (f64, f64) {
    let (mut lo, mut hi) = if lo <= hi { (lo, hi) } else { (hi, lo) };
    if !lo.is_finite() || !hi.is_finite() {
        return (0.0, 1.0);
    }
    if hi - lo <= lo.abs().max(hi.abs()) * 1e-12 {
        let pad = if lo == 0.0 { 1.0 } else { lo.abs() * 0.5 };
        (lo, hi) = (lo - pad, hi + pad);
    }
    let step = nice_step(hi - lo, count);
    ((lo / step).floor() * step, (hi / step).ceil() * step)
}

/// Tick values inside `lo..=hi` and the step between them.
pub fn linear_ticks(lo: f64, hi: f64, count: usize) -> (Vec<f64>, f64) {
    let step = nice_step(hi - lo, count);
    let first = (lo / step - 1e-9).ceil();
    let last = (hi / step + 1e-9).floor();
    let n = (last - first).clamp(-1.0, 1000.0) as i64;
    ((0..=n).map(|i| (first + i as f64) * step).collect(), step)
}

/// Decades (and 2, 5 when few) between two positive numbers.
pub fn log_ticks(lo: f64, hi: f64) -> Vec<f64> {
    if !(lo > 0.0 && hi >= lo) {
        return Vec::new();
    }
    let (a, b) = (lo.log10().floor() as i32, hi.log10().ceil() as i32);
    let parts: &[f64] = if b - a <= 2 { &[1.0, 2.0, 5.0] } else { &[1.0] };
    let every = ((b - a) / 10).max(1);
    let mut out = Vec::new();
    for e in (a..=b).step_by(every as usize) {
        for p in parts {
            let v = p * 10f64.powi(e);
            if v >= lo * (1.0 - 1e-9) && v <= hi * (1.0 + 1e-9) {
                out.push(v);
            }
        }
    }
    out
}

fn group(int: &str) -> String {
    let mut out = String::with_capacity(int.len() + int.len() / 3);
    for (i, c) in int.chars().enumerate() {
        if i > 0 && (int.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// The whole value with thousands separators and at most `decimals` places.
pub fn grouped(v: f64, decimals: usize) -> String {
    if v.abs() >= 1e15 {
        return format!("{v:e}");
    }
    let s = format!("{v:.decimals$}");
    let (sign, s) = match s.strip_prefix('-') {
        Some(r) => ("-", r),
        None => ("", s.as_str()),
    };
    let (int, frac) = s.split_once('.').unwrap_or((s, ""));
    let frac = frac.trim_end_matches('0');
    let sign = if int == "0" && frac.is_empty() { "" } else { sign };
    if frac.is_empty() {
        format!("{sign}{}", group(int))
    } else {
        format!("{sign}{}.{frac}", group(int))
    }
}

/// A value in full, for tooltips and cards.
pub fn full(v: f64) -> String {
    let a = v.abs();
    if a != 0.0 && a < 1e-4 {
        return format!("{v:e}");
    }
    grouped(
        v,
        if a < 1.0 {
            6
        } else if a < 1000.0 {
            3
        } else {
            2
        },
    )
}

/// A short form for tick and data labels: 1.2K, 3.4M.
pub fn compact(v: f64) -> String {
    let a = v.abs();
    for (at, unit) in [(1e12, "T"), (1e9, "B"), (1e6, "M"), (1e4, "K")] {
        if a >= at {
            let at = if unit == "K" { 1e3 } else { at };
            let n = v / at;
            let decimals = if n.abs() >= 100.0 {
                0
            } else if n.abs() >= 10.0 {
                1
            } else {
                2
            };
            return format!("{}{unit}", grouped(n, decimals));
        }
    }
    full(v)
}

/// A tick label precise enough to tell it from its neighbours.
pub fn tick_label(v: f64, step: f64) -> String {
    let biggest = v.abs();
    if biggest >= 1e4 && step >= 100.0 {
        return compact(v);
    }
    let decimals = if step >= 1.0 || step <= 0.0 { 0 } else { (-step.log10().floor()) as usize };
    if decimals > 8 {
        return format!("{v:e}");
    }
    grouped(v, decimals)
}

/// What the numbers of a time axis stand for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TimeKind {
    Date,
    DateTime,
    /// Seconds since midnight, or a duration.
    Clock,
}

fn clock_text(v: f64, seconds: bool) -> String {
    let sign = if v < 0.0 { "-" } else { "" };
    let t = v.abs().round() as i64;
    let (h, m, s) = (t / 3600, t / 60 % 60, t % 60);
    if seconds || s != 0 {
        format!("{sign}{h:02}:{m:02}:{s:02}")
    } else {
        format!("{sign}{h:02}:{m:02}")
    }
}

/// A moment in full, for tooltips.
pub fn moment_text(v: f64, kind: TimeKind) -> String {
    if kind == TimeKind::Clock {
        return clock_text(v, true);
    }
    let Some(t) = DateTime::from_timestamp(v.floor() as i64, 0) else { return full(v) };
    match kind {
        TimeKind::Date => t.format("%Y-%m-%d").to_string(),
        _ => t.format("%Y-%m-%d %H:%M:%S").to_string(),
    }
}

const DAY: f64 = 86_400.0;
/// Steps shorter than a month, in seconds.
const STEPS: [f64; 19] = [
    1.0,
    5.0,
    15.0,
    30.0,
    60.0,
    300.0,
    900.0,
    1800.0,
    3600.0,
    7200.0,
    10800.0,
    21600.0,
    43200.0,
    DAY,
    2.0 * DAY,
    7.0 * DAY,
    14.0 * DAY,
    21.0 * DAY,
    28.0 * DAY,
];

/// Ticks of a time axis on whole minutes, days, months or years.
pub fn time_ticks(lo: f64, hi: f64, count: usize, kind: TimeKind) -> Vec<(f64, String)> {
    let span = (hi - lo).max(0.0);
    let want = span / count.max(1) as f64;
    if kind == TimeKind::Clock {
        let step = STEPS.iter().copied().find(|s| *s >= want && *s <= DAY / 2.0).unwrap_or_else(|| nice_step(span, count));
        let first = (lo / step).ceil();
        let n = ((hi / step).floor() - first).clamp(-1.0, 200.0) as i64;
        return (0..=n).map(|i| (first + i as f64) * step).map(|v| (v, clock_text(v, step < 60.0))).collect();
    }
    let smallest = if kind == TimeKind::Date { DAY } else { 1.0 };
    if want <= 28.0 * DAY {
        let step = STEPS.iter().copied().find(|s| *s >= want.max(smallest)).unwrap_or(28.0 * DAY);
        // Weeks start on Monday; 1970-01-01 was a Thursday.
        let shift = if step >= 7.0 * DAY { 4.0 * DAY } else { 0.0 };
        let first = ((lo - shift) / step).ceil();
        let n = (((hi - shift) / step).floor() - first).clamp(-1.0, 200.0) as i64;
        return (0..=n)
            .filter_map(|i| {
                let v = (first + i as f64) * step + shift;
                let t = DateTime::from_timestamp(v as i64, 0)?;
                let midnight = v.rem_euclid(DAY) == 0.0;
                let text = if step >= DAY || midnight {
                    t.format("%e %b").to_string().trim().to_string()
                } else if step >= 60.0 {
                    t.format("%H:%M").to_string()
                } else {
                    t.format("%H:%M:%S").to_string()
                };
                // The year, where a new one begins.
                let text =
                    if step >= DAY && t.month() == 1 && (t.day() as f64) <= step / DAY { format!("{text} {}", t.year()) } else { text };
                Some((v, text))
            })
            .collect();
    }
    // Months and years.
    let months_wanted = want / (30.44 * DAY);
    let every = [1, 2, 3, 6, 12, 24, 60, 120, 240, 600, 1200, 6000].into_iter().find(|m| *m as f64 >= months_wanted).unwrap_or(12_000);
    let month_of = |v: f64| DateTime::from_timestamp(v as i64, 0).map(|t| t.year() as i64 * 12 + t.month0() as i64);
    let (Some(a), Some(b)) = (month_of(lo), month_of(hi)) else { return Vec::new() };
    let mut out = Vec::new();
    let mut m = a.div_euclid(every) * every;
    while m <= b && out.len() < 200 {
        let (y, mo) = (m.div_euclid(12) as i32, m.rem_euclid(12) as u32 + 1);
        if let Some(t) = NaiveDate::from_ymd_opt(y, mo, 1).and_then(|d| d.and_hms_opt(0, 0, 0)) {
            let v = t.and_utc().timestamp() as f64;
            if v >= lo && v <= hi {
                let text = if every >= 12 || mo == 1 { y.to_string() } else { t.format("%b").to_string() };
                out.push((v, text));
            }
        }
        m += every;
    }
    out
}
