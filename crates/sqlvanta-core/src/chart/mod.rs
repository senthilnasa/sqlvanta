//! Charts of query results: what a column holds, which chart suits a result,
//! and the numbers to draw. No drawing happens here.

mod auto;
mod detect;
mod prepare;
pub mod reduce;
pub mod scale;

#[cfg(test)]
mod tests;

pub use auto::{reconcile, suggest};
pub use detect::{clock, column_labels, moment, number, profile, ColumnKind, ColumnProfile};
pub use prepare::{prepare, CategorySeries, Data, Metric, PointSeries, Prepared};

/// Series that get their own colour; more are folded into "Other".
pub const MAX_SERIES: usize = 8;
/// Bars, ticks or slices drawn at most; the rest go into "Other".
pub const MAX_CATEGORIES: usize = 5_000;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum ChartKind {
    /// Vertical bars.
    #[default]
    Column,
    /// Horizontal bars.
    Bar,
    Line,
    Area,
    Scatter,
    Pie,
    Donut,
    /// Single values in large type.
    Card,
}

impl ChartKind {
    pub const ALL: [ChartKind; 8] = [
        ChartKind::Column,
        ChartKind::Bar,
        ChartKind::Line,
        ChartKind::Area,
        ChartKind::Scatter,
        ChartKind::Pie,
        ChartKind::Donut,
        ChartKind::Card,
    ];

    pub fn label(self) -> &'static str {
        match self {
            ChartKind::Column => "Column",
            ChartKind::Bar => "Bar (horizontal)",
            ChartKind::Line => "Line",
            ChartKind::Area => "Area",
            ChartKind::Scatter => "Scatter",
            ChartKind::Pie => "Pie",
            ChartKind::Donut => "Donut",
            ChartKind::Card => "Single value",
        }
    }

    pub fn is_pie(self) -> bool {
        matches!(self, ChartKind::Pie | ChartKind::Donut)
    }

    pub fn can_stack(self) -> bool {
        matches!(self, ChartKind::Column | ChartKind::Bar | ChartKind::Area)
    }
}

/// How rows with the same X value are combined.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Aggregate {
    #[default]
    None,
    Sum,
    Average,
    Count,
    Min,
    Max,
}

impl Aggregate {
    pub const ALL: [Aggregate; 6] =
        [Aggregate::None, Aggregate::Sum, Aggregate::Average, Aggregate::Count, Aggregate::Min, Aggregate::Max];

    pub fn label(self) -> &'static str {
        match self {
            Aggregate::None => "None",
            Aggregate::Sum => "Sum",
            Aggregate::Average => "Average",
            Aggregate::Count => "Count",
            Aggregate::Min => "Minimum",
            Aggregate::Max => "Maximum",
        }
    }
}

/// Order of the categories of a bar, column or pie chart.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum SortOrder {
    /// Dates and numbers ascending, text as the result has it.
    #[default]
    Auto,
    LabelUp,
    LabelDown,
    ValueUp,
    ValueDown,
}

impl SortOrder {
    pub const ALL: [SortOrder; 5] =
        [SortOrder::Auto, SortOrder::LabelUp, SortOrder::LabelDown, SortOrder::ValueUp, SortOrder::ValueDown];

    pub fn label(self) -> &'static str {
        match self {
            SortOrder::Auto => "Automatic",
            SortOrder::LabelUp => "Label A → Z",
            SortOrder::LabelDown => "Label Z → A",
            SortOrder::ValueUp => "Value, smallest first",
            SortOrder::ValueDown => "Value, largest first",
        }
    }
}

/// How many categories to keep before the rest become "Other".
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum TopN {
    #[default]
    Auto,
    All,
    Keep(usize),
}

/// Everything the user can choose. Columns go by the names of
/// [`column_labels`], so that the choice survives running the query again.
#[derive(Clone, PartialEq, Debug, Default)]
pub struct ChartSpec {
    pub kind: ChartKind,
    /// `None` numbers the rows.
    pub x: Option<String>,
    pub ys: Vec<String>,
    /// Column whose values become separate series.
    pub series: Option<String>,
    pub aggregate: Aggregate,
    pub sort: SortOrder,
    pub top: TopN,
    pub stacked: bool,
    pub log: bool,
    pub title: String,
    pub legend: bool,
    pub labels: bool,
}
