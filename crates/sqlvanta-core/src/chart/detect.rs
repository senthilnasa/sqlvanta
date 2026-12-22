//! What the columns of a result hold, judged by their values. Drivers return
//! numbers and dates as text for many types, so the metadata alone is not
//! enough.

use std::collections::HashSet;

use chrono::NaiveDate;

use crate::db::{Cell, ResultSet};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ColumnKind {
    Number,
    Date,
    DateTime,
    /// A time of day or a duration.
    Time,
    Text,
    Binary,
    /// Only NULLs.
    Empty,
}

impl ColumnKind {
    /// Kinds that lie on a continuous axis.
    pub fn is_ordered(self) -> bool {
        matches!(self, ColumnKind::Number | ColumnKind::Date | ColumnKind::DateTime | ColumnKind::Time)
    }

    pub fn is_temporal(self) -> bool {
        matches!(self, ColumnKind::Date | ColumnKind::DateTime | ColumnKind::Time)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ColumnProfile {
    /// Unique name within the result.
    pub name: String,
    pub index: usize,
    pub kind: ColumnKind,
    /// Different values seen, capped at [`DISTINCT_CAP`].
    pub distinct: usize,
    /// No value occurs twice (and none is NULL).
    pub unique: bool,
    /// Longest text, in characters.
    pub longest: usize,
    /// A key or identifier: adding it up means nothing.
    pub identifier: bool,
    /// A number that names a period, such as a year or month.
    pub period: bool,
    /// Largest absolute number.
    pub magnitude: f64,
}

pub const DISTINCT_CAP: usize = 10_000;
/// Values looked at to decide the kind of a column.
const SAMPLE: usize = 5_000;

/// The cell as a finite number; text is read as one when it is one.
pub fn number(cell: &Cell) -> Option<f64> {
    let v = match cell {
        Cell::Int(i) => *i as f64,
        Cell::UInt(u) => *u as f64,
        Cell::Double(d) => *d,
        Cell::Text(s) => {
            let s = s.trim();
            // `parse` also reads "inf" and "nan", which are words here.
            if !s.starts_with(|c: char| c.is_ascii_digit() || matches!(c, '-' | '+' | '.')) {
                return None;
            }
            s.parse().ok()?
        }
        _ => return None,
    };
    v.is_finite().then_some(v)
}

fn digits(s: &str, n: usize) -> Option<(u32, &str)> {
    let head = s.get(..n)?;
    if !head.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((head.parse().ok()?, &s[n..]))
}

/// `HH:MM[:SS[.f]]` at the start of `s`, in seconds, and what follows.
fn time_of_day(s: &str) -> Option<(f64, &str)> {
    let (h, rest) = digits(s, 2)?;
    let (m, rest) = digits(rest.strip_prefix(':')?, 2)?;
    let (mut secs, mut rest) = (0.0, rest);
    if let Some(r) = rest.strip_prefix(':') {
        let (sec, r) = digits(r, 2)?;
        secs = sec as f64;
        rest = r;
        if let Some(f) = rest.strip_prefix('.') {
            let n = f.bytes().take_while(u8::is_ascii_digit).count();
            secs += format!("0.{}", &f[..n]).parse::<f64>().unwrap_or(0.0);
            rest = &f[n..];
        }
    }
    (h < 24 && m < 60 && secs < 61.0).then_some(((h * 3600 + m * 60) as f64 + secs, rest))
}

/// The offset of a zone suffix in seconds: nothing, `Z`, `+05`, `+05:30`.
fn zone(s: &str) -> Option<f64> {
    let s = s.trim();
    if s.is_empty() || s.eq_ignore_ascii_case("z") || s.eq_ignore_ascii_case("utc") {
        return Some(0.0);
    }
    let sign = match s.as_bytes()[0] {
        b'+' => 1.0,
        b'-' => -1.0,
        _ => return None,
    };
    let (h, rest) = digits(&s[1..], 2)?;
    let rest = rest.strip_prefix(':').unwrap_or(rest);
    let m = if rest.is_empty() { 0 } else { digits(rest, 2).filter(|(_, r)| r.is_empty() || r.starts_with(':'))?.0 };
    Some(sign * (h * 3600 + m * 60) as f64)
}

/// A date or date-time as seconds since 1970, and whether it has a time.
/// Zoned values are moved to UTC; others are taken as written.
pub fn moment(cell: &Cell) -> Option<(f64, bool)> {
    let Cell::Text(s) = cell else { return None };
    let s = s.trim();
    let (y, rest) = digits(s, 4)?;
    let (m, rest) = digits(rest.strip_prefix('-')?, 2)?;
    let (d, rest) = digits(rest.strip_prefix('-')?, 2)?;
    // MySQL's zero date is not a date.
    let day = NaiveDate::from_ymd_opt(y as i32, m, d).filter(|_| y > 0)?;
    let base = day.and_hms_opt(0, 0, 0)?.and_utc().timestamp() as f64;
    if rest.is_empty() {
        return Some((base, false));
    }
    let rest = rest.strip_prefix(' ').or_else(|| rest.strip_prefix('T'))?;
    let (t, rest) = time_of_day(rest)?;
    Some((base + t - zone(rest)?, true))
}

/// A time of day or a MySQL `TIME` duration (up to 838 hours, may be
/// negative), in seconds.
pub fn clock(cell: &Cell) -> Option<f64> {
    let Cell::Text(s) = cell else { return None };
    let s = s.trim();
    let (sign, s) = match s.strip_prefix('-') {
        Some(r) => (-1.0, r),
        None => (1.0, s),
    };
    let (hours, rest) = s.split_once(':')?;
    if hours.len() < 2 || hours.len() > 4 || !hours.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    // Minutes and seconds, read as if after midnight.
    let (t, rest) = time_of_day(&format!("00:{rest}")).map(|(t, r)| (t, r.to_string()))?;
    zone(&rest)?;
    Some(sign * (hours.parse::<f64>().ok()? * 3600.0 + t))
}

/// Column names made unique: a repeated name gets " (2)", " (3)", ...
pub fn column_labels(rs: &ResultSet) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(rs.columns.len());
    for c in &rs.columns {
        let base = if c.name.is_empty() { format!("column {}", out.len() + 1) } else { c.name.clone() };
        let mut name = base.clone();
        let mut n = 1;
        while out.contains(&name) {
            n += 1;
            name = format!("{base} ({n})");
        }
        out.push(name);
    }
    out
}

fn words(name: &str) -> Vec<String> {
    // snake_case, kebab-case, spaces and camelCase.
    let mut out = vec![String::new()];
    let mut lower = false;
    for c in name.chars() {
        if !c.is_alphanumeric() || (c.is_uppercase() && lower) {
            out.push(String::new());
        }
        lower = c.is_lowercase() || c.is_ascii_digit();
        if c.is_alphanumeric() {
            out.last_mut().unwrap().extend(c.to_lowercase());
        }
    }
    out.retain(|w| !w.is_empty());
    out
}

fn leading_zero(cell: &Cell) -> bool {
    matches!(cell, Cell::Text(s) if s.len() > 1 && s.starts_with('0') && s.as_bytes()[1].is_ascii_digit())
}

fn is_year(cell: &Cell) -> bool {
    number(cell).is_some_and(|v| v.fract() == 0.0 && (1900.0..=2200.0).contains(&v))
}

/// Profile every column over `rows` (all rows when `None`).
pub fn profile(rs: &ResultSet, rows: Option<&[usize]>) -> Vec<ColumnProfile> {
    let all: Vec<usize>;
    let rows = match rows {
        Some(r) => r,
        None => {
            all = (0..rs.rows.len()).collect();
            &all
        }
    };
    column_labels(rs).into_iter().enumerate().map(|(i, name)| one(rs, rows, i, name)).collect()
}

fn one(rs: &ResultSet, rows: &[usize], i: usize, name: String) -> ColumnProfile {
    let meta = &rs.columns[i];
    let step = (rows.len() / SAMPLE).max(1);
    let (mut seen, mut numbers, mut dates, mut times, mut stamps, mut binary, mut zeros) = (0, 0, 0, 0, 0, 0, false);
    for &r in rows.iter().step_by(step) {
        let cell = &rs.rows[r][i];
        match cell {
            Cell::Null => continue,
            Cell::Bytes(_) => binary += 1,
            _ => {}
        }
        // Zero dates count as NULL, not as text.
        if matches!(cell, Cell::Text(s) if s.starts_with("0000-00-00")) {
            continue;
        }
        seen += 1;
        if let Some((_, timed)) = moment(cell) {
            dates += 1;
            stamps += usize::from(timed);
        } else if clock(cell).is_some() {
            times += 1;
        } else if number(cell).is_some() {
            numbers += 1;
            zeros |= leading_zero(cell);
        }
    }
    // A few odd values (such as "n/a") do not turn a column into text; they
    // are left out of the chart and reported.
    let most = |n: usize| n > 0 && n * 10 >= seen * 9;
    let kind = if seen == 0 {
        ColumnKind::Empty
    } else if binary > 0 {
        ColumnKind::Binary
    } else if most(dates) {
        if stamps > 0 {
            ColumnKind::DateTime
        } else {
            ColumnKind::Date
        }
    } else if most(times) {
        ColumnKind::Time
    } else if most(numbers) && (meta.numeric || !zeros) {
        ColumnKind::Number
    } else {
        ColumnKind::Text
    };

    let mut distinct: HashSet<String> = HashSet::new();
    let (mut longest, mut magnitude, mut unique, mut years) = (0, 0f64, true, true);
    for &r in rows {
        let cell = &rs.rows[r][i];
        if cell.is_null() {
            unique = false;
            continue;
        }
        if let Cell::Text(s) = cell {
            longest = longest.max(s.chars().take(500).count());
        }
        if kind == ColumnKind::Number {
            magnitude = number(cell).map_or(magnitude, |v| magnitude.max(v.abs()));
            years &= is_year(cell);
        }
        if distinct.len() < DISTINCT_CAP {
            unique &= distinct.insert(cell.display());
        }
    }

    let w = words(&name);
    let has = |list: &[&str]| w.iter().any(|x| list.contains(&x.as_str()));
    let number = kind == ColumnKind::Number;
    let identifier = number
        && (meta.primary_key || w.last().is_some_and(|x| matches!(x.as_str(), "id" | "uuid" | "zip" | "postcode" | "phone")));
    let period = number
        && (has(&["year", "yr"]) && years
            || w.last().is_some_and(|x| matches!(x.as_str(), "year" | "month" | "week" | "day" | "hour" | "quarter")));
    ColumnProfile { name, index: i, kind, distinct: distinct.len(), unique, longest, identifier, period, magnitude }
}
