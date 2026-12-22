//! The chart a result gets before the user chooses anything.

use super::detect::{ColumnKind, ColumnProfile};
use super::{Aggregate, ChartKind, ChartSpec};

/// Longer labels read better on horizontal bars.
const LONG_LABEL: usize = 12;

fn base(kind: ChartKind) -> ChartSpec {
    ChartSpec { kind, legend: true, ..Default::default() }
}

/// Pick a chart type and columns from the column types and row count, or say
/// why the result cannot be charted.
pub fn suggest(columns: &[ColumnProfile], rows: usize) -> Result<ChartSpec, String> {
    if columns.is_empty() {
        return Err("This statement returned no columns.".into());
    }
    if rows == 0 {
        return Err("There are no rows to chart.".into());
    }
    let usable = |c: &&ColumnProfile| !matches!(c.kind, ColumnKind::Binary | ColumnKind::Empty);
    if !columns.iter().any(|c| usable(&c)) {
        return Err("Every column is empty or binary, so there is nothing to chart.".into());
    }
    let numbers: Vec<&ColumnProfile> = columns.iter().filter(|c| c.kind == ColumnKind::Number).collect();
    let measures: Vec<&ColumnProfile> = numbers.iter().copied().filter(|c| !c.identifier && !c.period).collect();

    // One row of numbers is a set of figures, not a comparison.
    if rows == 1 && !numbers.is_empty() {
        let from = if measures.is_empty() { &numbers } else { &measures };
        let mut s = base(ChartKind::Card);
        s.ys = from.iter().take(super::MAX_SERIES).map(|c| c.name.clone()).collect();
        return Ok(s);
    }

    let time = columns.iter().find(|c| c.kind.is_temporal());
    let period = numbers.iter().copied().find(|c| c.period);
    let text = columns.iter().find(|c| c.kind == ColumnKind::Text);

    // Only identifiers to measure: count instead.
    let x = time.or(period).or(text).or_else(|| (measures.len() >= 2).then(|| measures[0]));
    let Some(x) = x else {
        return Ok(match measures.first() {
            // A single column of numbers, drawn in row order.
            Some(y) => {
                let mut s = base(if rows > 30 { ChartKind::Line } else { ChartKind::Column });
                s.ys = vec![y.name.clone()];
                s
            }
            None => {
                let c = columns.iter().find(usable).ok_or("Nothing to chart.")?;
                let mut s = base(ChartKind::Column);
                s.x = Some(c.name.clone());
                s.aggregate = Aggregate::Count;
                s
            }
        });
    };

    // Two or more measures and nothing to label them with: a scatter.
    if x.kind == ColumnKind::Number && !x.period {
        let mut s = base(ChartKind::Scatter);
        s.x = Some(x.name.clone());
        s.ys = vec![measures[1].name.clone()];
        return Ok(s);
    }

    let mut s = base(ChartKind::Column);
    s.x = Some(x.name.clone());
    let ys: Vec<&ColumnProfile> = measures.iter().copied().filter(|c| c.name != x.name).collect();
    // Columns of a similar size may share the one axis.
    if let Some(first) = ys.first() {
        let near = |c: &&&ColumnProfile| c.magnitude <= first.magnitude * 20.0 && c.magnitude * 20.0 >= first.magnitude;
        s.ys = ys.iter().filter(near).take(4).map(|c| c.name.clone()).collect();
        if s.ys.is_empty() {
            s.ys = vec![first.name.clone()];
        }
    }
    let repeats = !x.unique;
    if s.ys.is_empty() {
        s.aggregate = Aggregate::Count;
    } else if repeats {
        s.aggregate = Aggregate::Sum;
        // A second small text column splits the sums into series.
        s.series = columns
            .iter()
            .find(|c| c.kind == ColumnKind::Text && c.name != x.name && (2..=super::MAX_SERIES).contains(&c.distinct))
            .map(|c| c.name.clone());
        if s.series.is_some() {
            s.ys.truncate(1);
            s.stacked = true;
        }
    }
    if x.kind.is_temporal() || x.period {
        if x.distinct > 12 {
            s.kind = ChartKind::Line;
            s.stacked = false;
        }
    } else if x.longest > LONG_LABEL || x.distinct > 12 {
        s.kind = ChartKind::Bar;
    }
    Ok(s)
}

/// Keep the user's choices for a new result: drop columns it does not have,
/// and start over when none of the chosen ones are left.
pub fn reconcile(spec: &ChartSpec, columns: &[ColumnProfile], rows: usize) -> Result<ChartSpec, String> {
    let has = |n: &String| columns.iter().any(|c| &c.name == n);
    let mut s = spec.clone();
    s.x = s.x.filter(has);
    s.series = s.series.filter(has);
    s.ys.retain(has);
    let lost = (spec.x.is_some() && s.x.is_none()) || (!spec.ys.is_empty() && s.ys.is_empty());
    if lost {
        let fresh = suggest(columns, rows)?;
        // A title written for other columns would mislead.
        return Ok(ChartSpec { legend: s.legend, labels: s.labels, ..fresh });
    }
    Ok(s)
}
