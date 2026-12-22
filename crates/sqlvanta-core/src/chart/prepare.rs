//! Turn a result and the user's choices into the numbers to draw. This reads
//! every row, so callers run it away from the UI thread.

use std::collections::HashMap;

use super::detect::{clock, moment, number, ColumnKind, ColumnProfile};
use super::scale::{grouped, TimeKind};
use super::{Aggregate, ChartKind, ChartSpec, SortOrder, TopN, MAX_CATEGORIES, MAX_SERIES};
use crate::db::{Cell, ResultSet};

/// Slices of a pie, not counting "Other".
const SLICES: usize = 7;
/// Text categories above which the automatic choice keeps only the largest.
const AUTO_BARS: usize = 40;
const AUTO_BARS_KEPT: usize = 30;

#[derive(Clone, Debug, PartialEq)]
pub struct CategorySeries {
    pub name: String,
    /// One per category.
    pub values: Vec<Option<f64>>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PointSeries {
    pub name: String,
    /// Sorted by x, except for scatter charts. A NaN y is a gap in a line.
    pub points: Vec<[f64; 2]>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Metric {
    pub label: String,
    pub value: Option<f64>,
    /// Rows the value was made from.
    pub rows: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Data {
    Categories {
        labels: Vec<String>,
        series: Vec<CategorySeries>,
        /// Position of the "Other" category.
        other: Option<usize>,
    },
    Points {
        /// `None` for a number axis.
        time: Option<TimeKind>,
        series: Vec<PointSeries>,
    },
    Cards(Vec<Metric>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Prepared {
    pub data: Data,
    pub x_title: String,
    pub y_title: String,
    /// What was left out, combined or cut.
    pub notes: Vec<String>,
}

#[derive(Clone, Copy, Default)]
struct Acc {
    sum: f64,
    /// Values that went into it.
    n: usize,
    min: f64,
    max: f64,
}

impl Acc {
    fn add(&mut self, v: f64) {
        self.min = if self.n == 0 { v } else { self.min.min(v) };
        self.max = if self.n == 0 { v } else { self.max.max(v) };
        self.sum += v;
        self.n += 1;
    }

    fn merge(&mut self, o: &Acc) {
        if o.n > 0 {
            self.min = if self.n == 0 { o.min } else { self.min.min(o.min) };
            self.max = if self.n == 0 { o.max } else { self.max.max(o.max) };
            self.sum += o.sum;
            self.n += o.n;
        }
    }

    fn value(&self, agg: Aggregate) -> Option<f64> {
        if agg == Aggregate::Count {
            return Some(self.n as f64);
        }
        if self.n == 0 {
            return None;
        }
        let v = match agg {
            Aggregate::Average => self.sum / self.n as f64,
            Aggregate::Min => self.min,
            Aggregate::Max => self.max,
            _ => self.sum,
        };
        v.is_finite().then_some(v)
    }
}

/// Values left out, for the notes.
#[derive(Default)]
struct Skipped {
    nulls: usize,
    words: usize,
    no_x: usize,
}

/// Where the values of one series come from.
#[derive(Clone, Copy)]
struct Source {
    /// `None` counts rows.
    column: Option<usize>,
}

struct Input<'a> {
    rs: &'a ResultSet,
    rows: &'a [usize],
    agg: Aggregate,
    /// Value columns, one per series unless split by `split`.
    sources: Vec<Source>,
    names: Vec<String>,
    split: Option<usize>,
}

impl Input<'_> {
    /// The value of a row for a source; NULL and words are counted.
    fn value(&self, r: usize, s: Source, skipped: &mut Skipped) -> Option<f64> {
        let Some(c) = s.column else { return Some(1.0) };
        let cell = &self.rs.rows[r][c];
        if cell.is_null() {
            skipped.nulls += 1;
            return None;
        }
        if self.agg == Aggregate::Count {
            return Some(1.0);
        }
        let v = number(cell);
        skipped.words += usize::from(v.is_none());
        v
    }

    /// The series a row's value belongs to when a column splits them.
    fn group(&self, r: usize, names: &mut Vec<String>, index: &mut HashMap<String, usize>) -> usize {
        let Some(c) = self.split else { return 0 };
        let name = label(&self.rs.rows[r][c]);
        *index.entry(name).or_insert_with_key(|k| {
            names.push(k.clone());
            names.len() - 1
        })
    }
}

fn label(cell: &Cell) -> String {
    let text = cell.display();
    if text.len() <= 200 {
        return text;
    }
    let mut short: String = text.chars().take(200).collect();
    short.push('…');
    short
}

fn x_value(cell: &Cell, kind: ColumnKind) -> Option<f64> {
    match kind {
        ColumnKind::Date | ColumnKind::DateTime => moment(cell).map(|m| m.0),
        ColumnKind::Time => clock(cell),
        ColumnKind::Number => number(cell),
        _ => None,
    }
}

fn count(n: usize) -> String {
    grouped(n as f64, 0)
}

fn find<'a>(columns: &'a [ColumnProfile], name: &str) -> Result<&'a ColumnProfile, String> {
    columns.iter().find(|c| c.name == name).ok_or_else(|| format!("The result has no column “{name}”."))
}

/// Prepare the chart of `spec` over `rows` of `rs` (all rows when `None`).
/// `columns` is the [`super::profile`] of the same rows.
pub fn prepare(rs: &ResultSet, rows: Option<&[usize]>, columns: &[ColumnProfile], spec: &ChartSpec) -> Result<Prepared, String> {
    let all: Vec<usize>;
    let rows = match rows {
        Some(r) => r,
        None => {
            all = (0..rs.rows.len()).collect();
            &all
        }
    };
    if rows.is_empty() {
        return Err("There are no rows to chart.".into());
    }
    let x = spec.x.as_deref().map(|n| find(columns, n)).transpose()?;
    let split = match spec.series.as_deref() {
        Some(n) if !spec.kind.is_pie() && spec.kind != ChartKind::Card => Some(find(columns, n)?),
        _ => None,
    };
    let mut notes = Vec::new();
    let mut ys = spec.ys.iter().map(|n| find(columns, n)).collect::<Result<Vec<_>, _>>()?;
    let agg = spec.aggregate;
    if ys.is_empty() && agg != Aggregate::Count {
        return Err("Choose a column of numbers for Y, or aggregate with Count.".into());
    }
    if agg != Aggregate::Count {
        if let Some(c) = ys.iter().find(|c| c.kind != ColumnKind::Number) {
            return Err(format!("“{}” has no numbers. Choose another Y column, or aggregate with Count.", c.name));
        }
    }
    let one_series = split.is_some() || spec.kind.is_pie();
    if one_series && ys.len() > 1 {
        ys.truncate(1);
        let why = if spec.kind.is_pie() { "A pie shows one column" } else { "With a series column there is one Y column" };
        notes.push(format!("{why}: only “{}” is drawn.", ys[0].name));
    }
    if ys.len() > MAX_SERIES {
        notes.push(format!("Only the first {MAX_SERIES} of {} Y columns are drawn.", ys.len()));
        ys.truncate(MAX_SERIES);
    }
    let y_title = match (agg, ys.as_slice()) {
        (Aggregate::None, [c]) => c.name.clone(),
        (Aggregate::None, _) => String::new(),
        (Aggregate::Count, []) => "Number of rows".into(),
        (a, [c]) => format!("{} of {}", a.label(), c.name),
        (a, _) => a.label().into(),
    };
    let x_title = x.map_or_else(|| "Row".to_string(), |c| c.name.clone());
    let (sources, names) = if ys.is_empty() {
        (vec![Source { column: None }], vec!["Rows".to_string()])
    } else {
        (ys.iter().map(|c| Source { column: Some(c.index) }).collect(), ys.iter().map(|c| c.name.clone()).collect())
    };
    let input = Input { rs, rows, agg, sources, names, split: split.map(|c| c.index) };
    let mut skipped = Skipped::default();
    if rs.truncated {
        notes.push(format!("Only {} of the {} rows of the result are loaded.", count(rs.rows.len()), count(rs.total_rows as usize)));
    }

    let continuous = matches!(spec.kind, ChartKind::Line | ChartKind::Area | ChartKind::Scatter)
        && x.is_none_or(|c| c.kind.is_ordered());
    let data = if spec.kind == ChartKind::Card {
        cards(&input, &mut skipped, &mut notes)
    } else if continuous {
        points(&input, x, spec, &mut skipped, &mut notes)?
    } else {
        categories(&input, x, spec, &mut skipped, &mut notes)?
    };

    if skipped.no_x > 0 {
        notes.push(format!("{} row(s) without an X value were left out.", count(skipped.no_x)));
    }
    if skipped.nulls > 0 {
        notes.push(format!("{} NULL value(s) were left out.", count(skipped.nulls)));
    }
    if skipped.words > 0 {
        notes.push(format!("{} value(s) that are not numbers were left out.", count(skipped.words)));
    }
    Ok(Prepared { data, x_title, y_title, notes })
}

fn cards(input: &Input, skipped: &mut Skipped, notes: &mut Vec<String>) -> Data {
    let mut agg = input.agg;
    if agg == Aggregate::None && input.rows.len() > 1 {
        agg = Aggregate::Sum;
        notes.push(format!("The values are the sums of {} rows.", count(input.rows.len())));
    }
    let metrics = input
        .sources
        .iter()
        .zip(&input.names)
        .map(|(&s, name)| {
            let mut acc = Acc::default();
            for &r in input.rows {
                if let Some(v) = input.value(r, s, skipped) {
                    acc.add(v);
                }
            }
            let label = match agg {
                Aggregate::None => name.clone(),
                Aggregate::Count if s.column.is_none() => "Number of rows".into(),
                a => format!("{} of {name}", a.label()),
            };
            Metric { label, value: acc.value(agg), rows: acc.n }
        })
        .collect();
    Data::Cards(metrics)
}

/// The series to keep when there are too many: the largest, and the rest
/// (`None`) in "Other". `weight` is the size of each series.
fn fold(weight: &[f64]) -> Option<Vec<usize>> {
    if weight.len() <= MAX_SERIES {
        return None;
    }
    let mut order: Vec<usize> = (0..weight.len()).collect();
    order.sort_by(|&a, &b| weight[b].total_cmp(&weight[a]));
    order.truncate(MAX_SERIES - 1);
    order.sort_unstable();
    Some(order)
}

struct Category {
    label: String,
    /// Position on an ordered axis.
    key: Option<f64>,
}

fn categories(
    input: &Input,
    x: Option<&ColumnProfile>,
    spec: &ChartSpec,
    skipped: &mut Skipped,
    notes: &mut Vec<String>,
) -> Result<Data, String> {
    let agg = input.agg;
    // Without aggregation every row is a category of its own.
    let per_row = x.is_none() || (agg == Aggregate::None && input.split.is_none());
    let split = input.split.is_some();
    let mut cats: Vec<Category> = Vec::new();
    let mut cat_index: HashMap<String, usize> = HashMap::new();
    let mut names = if split { Vec::new() } else { input.names.clone() };
    let mut name_index = HashMap::new();
    // acc[series][category]
    let mut acc: Vec<Vec<Acc>> = vec![Vec::new(); names.len()];
    let mut merged = false;
    for (n, &r) in input.rows.iter().enumerate() {
        let cell = x.map(|c| (&input.rs.rows[r][c.index], c.kind));
        let new = |cats: &mut Vec<Category>| {
            let label = cell.map_or_else(|| (n + 1).to_string(), |(c, _)| label(c));
            let key = cell.map_or(Some(n as f64), |(c, k)| x_value(c, k));
            cats.push(Category { label, key });
            cats.len() - 1
        };
        let cat = if per_row {
            new(&mut cats)
        } else {
            let text = cell.map_or_else(String::new, |(c, _)| label(c));
            match cat_index.get(&text) {
                Some(&i) => i,
                None => {
                    let i = new(&mut cats);
                    cat_index.insert(text, i);
                    i
                }
            }
        };
        let group = input.group(r, &mut names, &mut name_index);
        acc.resize_with(names.len(), Vec::new);
        for (i, &source) in input.sources.iter().enumerate() {
            let s = if split { group } else { i };
            if acc[s].len() <= cat {
                acc[s].resize(cat + 1, Acc::default());
            }
            if let Some(v) = input.value(r, source, skipped) {
                merged |= acc[s][cat].n > 0;
                acc[s][cat].add(v);
            }
        }
    }
    for a in &mut acc {
        a.resize(cats.len(), Acc::default());
    }
    if merged && agg == Aggregate::None {
        notes.push("Several rows share a category and series; their values were added up.".into());
    }

    let size = |a: &Acc| a.value(agg).map_or(0.0, f64::abs);
    if let Some(kept) = fold(&acc.iter().map(|s| s.iter().map(size).sum()).collect::<Vec<_>>()) {
        let mut other = vec![Acc::default(); cats.len()];
        for (i, s) in acc.iter().enumerate() {
            if !kept.contains(&i) {
                other.iter_mut().zip(s).for_each(|(o, a)| o.merge(a));
            }
        }
        let rest = names.len() - kept.len();
        notes.push(format!("The {rest} smallest series are combined into “Other”."));
        acc = kept.iter().map(|&i| std::mem::take(&mut acc[i])).chain([other]).collect();
        names = kept.iter().map(|&i| names[i].clone()).chain([format!("Other ({rest})")]).collect();
    }

    let total: Vec<f64> = (0..cats.len()).map(|c| acc.iter().filter_map(|s| s[c].value(agg)).sum()).collect();
    let weight: Vec<f64> = (0..cats.len()).map(|c| acc.iter().map(|s| size(&s[c])).sum()).collect();
    let ordered = x.is_none_or(|c| c.kind.is_ordered());
    let asked = match spec.top {
        TopN::Keep(n) => n.max(1),
        TopN::All => usize::MAX,
        TopN::Auto if spec.kind.is_pie() => SLICES,
        TopN::Auto if !ordered && cats.len() > AUTO_BARS => AUTO_BARS_KEPT,
        TopN::Auto => usize::MAX,
    };
    let cap = if spec.kind.is_pie() { SLICES } else { MAX_CATEGORIES };
    let keep = asked.min(cap);
    let mut order: Vec<usize> = (0..cats.len()).collect();
    let mut rest: Vec<usize> = Vec::new();
    // "Other" for a single leftover would only hide its name.
    if cats.len() > keep.saturating_add(1) {
        let mut ranked = order.clone();
        ranked.sort_by(|&a, &b| weight[b].total_cmp(&weight[a]));
        rest = ranked.split_off(keep);
        ranked.sort_unstable();
        order = ranked;
        let why = if asked > cap && spec.kind.is_pie() { " (a pie has no room for more)" } else { "" };
        notes.push(format!("Showing the {} largest of {} categories; the rest are “Other”{why}.", count(keep), count(cats.len())));
    }

    let by_label = |a: usize, b: usize| match (cats[a].key, cats[b].key) {
        (Some(p), Some(q)) if ordered => p.total_cmp(&q),
        (p, q) if ordered => q.is_some().cmp(&p.is_some()),
        _ => cats[a].label.to_lowercase().cmp(&cats[b].label.to_lowercase()),
    };
    match spec.sort {
        SortOrder::Auto if ordered => order.sort_by(|&a, &b| by_label(a, b)),
        SortOrder::Auto => {}
        SortOrder::LabelUp => order.sort_by(|&a, &b| by_label(a, b)),
        SortOrder::LabelDown => order.sort_by(|&a, &b| by_label(b, a)),
        SortOrder::ValueUp => order.sort_by(|&a, &b| total[a].total_cmp(&total[b])),
        SortOrder::ValueDown => order.sort_by(|&a, &b| total[b].total_cmp(&total[a])),
    }

    let mut labels: Vec<String> = order.iter().map(|&i| cats[i].label.clone()).collect();
    let mut series: Vec<CategorySeries> = acc
        .iter()
        .zip(&names)
        .map(|(a, name)| CategorySeries { name: name.clone(), values: order.iter().map(|&i| a[i].value(agg)).collect() })
        .collect();
    let mut other = None;
    if !rest.is_empty() {
        other = Some(labels.len());
        labels.push(format!("Other ({})", count(rest.len())));
        for (s, a) in series.iter_mut().zip(&acc) {
            let mut sum = Acc::default();
            rest.iter().for_each(|&i| sum.merge(&a[i]));
            s.values.push(sum.value(agg));
        }
    }

    if spec.kind.is_pie() {
        let values = &series[0].values;
        if values.iter().flatten().any(|v| *v < 0.0) {
            return Err("A pie cannot show negative values. Use a bar chart, or choose another column.".into());
        }
        let keep: Vec<usize> = (0..labels.len()).filter(|&i| values[i].is_some_and(|v| v > 0.0)).collect();
        if keep.len() < values.len() {
            notes.push(format!("{} empty or zero slice(s) are not drawn.", values.len() - keep.len()));
        }
        other = other.and_then(|o| keep.iter().position(|&i| i == o));
        series[0].values = keep.iter().map(|&i| series[0].values[i]).collect();
        labels = keep.iter().map(|&i| labels[i].clone()).collect();
    }
    if spec.log {
        let mut dropped = 0;
        for v in series.iter_mut().flat_map(|s| &mut s.values) {
            if v.is_some_and(|v| v <= 0.0) {
                *v = None;
                dropped += 1;
            }
        }
        log_note(dropped, notes);
    }
    if series.iter().all(|s| s.values.iter().all(Option::is_none)) {
        return Err("There is no value to draw: the chosen column is empty.".into());
    }
    Ok(Data::Categories { labels, series, other })
}

fn log_note(dropped: usize, notes: &mut Vec<String>) {
    if dropped > 0 {
        notes.push(format!("{} value(s) of zero or less cannot be shown on a log scale.", count(dropped)));
    }
}

fn points(
    input: &Input,
    x: Option<&ColumnProfile>,
    spec: &ChartSpec,
    skipped: &mut Skipped,
    notes: &mut Vec<String>,
) -> Result<Data, String> {
    let agg = input.agg;
    let split = input.split.is_some();
    let mut names = if split { Vec::new() } else { input.names.clone() };
    let mut name_index = HashMap::new();
    let mut raw: Vec<Vec<[f64; 2]>> = vec![Vec::new(); names.len()];
    // Grouped by x, when aggregating.
    let mut groups: Vec<HashMap<u64, Acc>> = Vec::new();
    for (n, &r) in input.rows.iter().enumerate() {
        let at = match x {
            Some(c) => x_value(&input.rs.rows[r][c.index], c.kind),
            None => Some(n as f64 + 1.0),
        };
        let Some(at) = at else {
            skipped.no_x += 1;
            continue;
        };
        let group = input.group(r, &mut names, &mut name_index);
        raw.resize_with(names.len(), Vec::new);
        groups.resize_with(names.len(), HashMap::new);
        for (i, &source) in input.sources.iter().enumerate() {
            let s = if split { group } else { i };
            let v = input.value(r, source, skipped);
            if agg == Aggregate::None {
                raw[s].push([at, v.unwrap_or(f64::NAN)]);
            } else {
                // -0.0 and 0.0 are one place.
                let acc = groups[s].entry((at + 0.0).to_bits()).or_default();
                if let Some(v) = v {
                    acc.add(v);
                }
            }
        }
    }
    if agg != Aggregate::None {
        for (s, g) in groups.iter().enumerate() {
            raw[s] = g.iter().map(|(k, a)| [f64::from_bits(*k), a.value(agg).unwrap_or(f64::NAN)]).collect();
        }
    }

    let size = |p: &[f64; 2]| if p[1].is_nan() { 0.0 } else { p[1].abs() };
    if let Some(kept) = fold(&raw.iter().map(|s| s.iter().map(size).sum()).collect::<Vec<_>>()) {
        let other: Vec<[f64; 2]> =
            raw.iter().enumerate().filter(|(i, _)| !kept.contains(i)).flat_map(|(_, s)| s.iter().copied()).collect();
        let rest = names.len() - kept.len();
        notes.push(format!("The {rest} smallest series are combined into “Other”."));
        raw = kept.iter().map(|&i| std::mem::take(&mut raw[i])).chain([other]).collect();
        names = kept.iter().map(|&i| names[i].clone()).chain([format!("Other ({rest})")]).collect();
    }

    let scatter = spec.kind == ChartKind::Scatter;
    let mut dropped = 0;
    for s in &mut raw {
        if scatter {
            s.retain(|p| !p[1].is_nan());
        }
        if spec.log {
            for p in s.iter_mut().filter(|p| p[1] <= 0.0) {
                p[1] = f64::NAN;
                dropped += 1;
            }
            if scatter {
                s.retain(|p| !p[1].is_nan());
            }
        }
        // Sorted for scatter too: finding the points in view relies on it.
        s.sort_by(|a, b| a[0].total_cmp(&b[0]));
    }
    log_note(dropped, notes);

    if spec.kind == ChartKind::Area && spec.stacked && raw.len() > 1 {
        stack_align(&mut raw, notes);
    }
    if raw.iter().all(|s| s.iter().all(|p| p[1].is_nan())) {
        return Err("There is no value to draw: the chosen columns are empty.".into());
    }
    let time = x.and_then(|c| match c.kind {
        ColumnKind::Date => Some(TimeKind::Date),
        ColumnKind::DateTime => Some(TimeKind::DateTime),
        ColumnKind::Time => Some(TimeKind::Clock),
        _ => None,
    });
    let series = names.into_iter().zip(raw).map(|(name, points)| PointSeries { name, points }).collect();
    Ok(Data::Points { time, series })
}

/// Give every series a value at every x, as stacking needs: rows at the same x
/// are added and a missing one counts as zero.
fn stack_align(series: &mut [Vec<[f64; 2]>], notes: &mut Vec<String>) {
    let mut xs: Vec<f64> = series.iter().flatten().map(|p| p[0]).collect();
    xs.sort_by(f64::total_cmp);
    xs.dedup();
    let mut missing = false;
    for s in series {
        let mut at = 0;
        *s = xs
            .iter()
            .map(|&x| {
                let mut y = 0.0;
                let mut any = false;
                while at < s.len() && s[at][0] <= x {
                    if !s[at][1].is_nan() {
                        y += s[at][1];
                        any = true;
                    }
                    at += 1;
                }
                missing |= !any;
                [x, y]
            })
            .collect();
    }
    if missing {
        notes.push("Stacked areas count a missing value as zero.".into());
    }
}
