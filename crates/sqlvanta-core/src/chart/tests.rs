use super::reduce::{minmax, thin, window};
use super::scale::*;
use super::*;
use crate::db::{Cell, ColumnMeta, ResultSet};

fn rs(names: &[&str], rows: &[&[&str]]) -> ResultSet {
    let columns = names
        .iter()
        .map(|n| ColumnMeta {
            name: n.to_string(),
            org_name: n.to_string(),
            table: String::new(),
            org_table: String::new(),
            schema: String::new(),
            type_name: String::new(),
            numeric: false,
            binary: false,
            primary_key: false,
            not_null: false,
            auto_increment: false,
            unsigned: false,
        })
        .collect();
    let cell = |s: &&str| if *s == "NULL" { Cell::Null } else { Cell::Text(s.to_string()) };
    let rows: Vec<Vec<Cell>> = rows.iter().map(|r| r.iter().map(cell).collect()).collect();
    ResultSet { columns, total_rows: rows.len() as u64, rows, truncated: false }
}

fn chart(r: &ResultSet, spec: &ChartSpec) -> Result<Prepared, String> {
    prepare(r, None, &profile(r, None), spec)
}

fn auto(r: &ResultSet) -> ChartSpec {
    suggest(&profile(r, None), r.rows.len()).unwrap()
}

fn cats(p: &Prepared) -> (&[String], &[CategorySeries]) {
    match &p.data {
        Data::Categories { labels, series, .. } => (labels, series),
        d => panic!("{d:?}"),
    }
}

#[test]
fn values_are_read_from_text() {
    let n = |s: &str| number(&Cell::Text(s.into()));
    assert_eq!((n(" -12.5 "), n("1e3"), n("abc"), n("NaN"), n("Infinity")), (Some(-12.5), Some(1000.0), None, None, None));
    let m = |s: &str| moment(&Cell::Text(s.into()));
    assert_eq!(m("1970-01-02"), Some((86400.0, false)));
    assert_eq!(m("1970-01-01 00:01:00.5"), Some((60.5, true)));
    assert_eq!(m("1970-01-01T01:00:00Z"), Some((3600.0, true)));
    assert_eq!(m("1970-01-01 05:30:00+05:30"), Some((0.0, true)));
    assert_eq!(m("1970-01-01 00:00:00 -01:00"), Some((3600.0, true)));
    assert_eq!(m("1970-01-01 00:00:00+00"), Some((0.0, true)));
    assert_eq!((m("0000-00-00"), m("2024-13-01"), m("2024-01-01x"), m("12:00")), (None, None, None, None));
    let c = |s: &str| clock(&Cell::Text(s.into()));
    assert_eq!((c("01:02:03"), c("-838:59:59"), c("10:30")), (Some(3723.0), Some(-3020399.0), Some(37800.0)));
    assert_eq!((c("a:b"), c("99"), c("1:2")), (None, None, None));
}

#[test]
fn column_kinds() {
    let r = rs(
        &["user_id", "zip", "created_at", "amount", "note", "empty", "year", "t", "amount"],
        &[
            &["1", "00501", "2024-01-01 10:00:00", "1.5", "x", "NULL", "2020", "10:00:00", "1"],
            &["2", "10001", "2024-01-02 10:00:00", "NULL", "y", "NULL", "2021", "11:00:00", "n/a"],
        ],
    );
    let p = profile(&r, None);
    let kinds: Vec<ColumnKind> = p.iter().map(|c| c.kind).collect();
    use ColumnKind::*;
    assert_eq!(kinds, [Number, Text, DateTime, Number, Text, Empty, Number, Time, Text]);
    assert!(p[0].identifier && p[6].period && !p[3].identifier);
    assert_eq!(p[8].name, "amount (2)");
    assert!(p[0].unique && !p[3].unique);
}

#[test]
fn picks_a_chart() {
    // One row of numbers: cards.
    let r = rs(&["total", "open"], &[&["10", "3"]]);
    let s = auto(&r);
    assert_eq!((s.kind, s.ys), (ChartKind::Card, vec!["total".to_string(), "open".to_string()]));
    // Dates: a line with one point per row.
    let days: Vec<[String; 2]> = (1..=20).map(|d| [format!("2024-01-{d:02}"), d.to_string()]).collect();
    let rows: Vec<Vec<&str>> = days.iter().map(|d| d.iter().map(String::as_str).collect()).collect();
    let r = rs(&["day", "sales"], &rows.iter().map(Vec::as_slice).collect::<Vec<_>>());
    let s = auto(&r);
    assert_eq!((s.kind, s.x.as_deref(), s.aggregate), (ChartKind::Line, Some("day"), Aggregate::None));
    // Repeating text with a second small text column: stacked sums.
    let r = rs(&["city", "kind", "n"], &[&["Oslo", "a", "1"], &["Oslo", "b", "2"], &["Rome", "a", "3"]]);
    let s = auto(&r);
    assert_eq!((s.kind, s.aggregate, s.series.as_deref(), s.stacked), (ChartKind::Column, Aggregate::Sum, Some("kind"), true));
    // Long labels go on horizontal bars.
    let r = rs(&["name", "n"], &[&["A rather long product name", "1"], &["b", "2"]]);
    assert_eq!(auto(&r).kind, ChartKind::Bar);
    // Text only: count the rows.
    let r = rs(&["city"], &[&["Oslo"], &["Oslo"], &["Rome"]]);
    let s = auto(&r);
    assert_eq!(s.aggregate, Aggregate::Count);
    let p = chart(&r, &s).unwrap();
    let (labels, series) = cats(&p);
    assert_eq!((labels, &series[0].values), (&["Oslo".to_string(), "Rome".to_string()][..], &vec![Some(2.0), Some(1.0)]));
    // Two measures and no labels: a scatter.
    let r = rs(&["height", "weight"], &[&["1", "2"], &["3", "4"]]);
    assert_eq!(auto(&r).kind, ChartKind::Scatter);
    // Nothing to chart.
    let r = rs(&["a"], &[&["NULL"]]);
    assert!(suggest(&profile(&r, None), 1).unwrap_err().contains("empty"));
    assert!(suggest(&profile(&r, None), 0).unwrap_err().contains("no rows"));
}

#[test]
fn aggregations_and_nulls() {
    let r = rs(&["k", "v"], &[&["a", "1"], &["a", "3"], &["b", "NULL"], &["NULL", "-5"], &["a", "n/a"]]);
    let mut s = ChartSpec { x: Some("k".into()), ys: vec!["v".into()], ..Default::default() };
    // "v" is mostly numbers only when the word is rare.
    s.aggregate = Aggregate::Count;
    assert_eq!(cats(&chart(&r, &s).unwrap()).1[0].values, [Some(3.0), Some(0.0), Some(1.0)]);
    let r = rs(&["k", "v"], &[&["a", "1"], &["a", "3"], &["b", "NULL"], &["NULL", "-5"]]);
    for (agg, a) in [(Aggregate::Sum, 4.0), (Aggregate::Average, 2.0), (Aggregate::Min, 1.0), (Aggregate::Max, 3.0)] {
        s.aggregate = agg;
        let p = chart(&r, &s).unwrap();
        let (labels, series) = cats(&p);
        assert_eq!(labels, ["a", "b", "NULL"]);
        assert_eq!(series[0].values[..2], [Some(a), None], "{agg:?}");
        assert!(p.notes.iter().any(|n| n.contains("NULL value")), "{:?}", p.notes);
    }
    // No aggregation keeps a bar per row.
    s.aggregate = Aggregate::None;
    assert_eq!(cats(&chart(&r, &s).unwrap()).0.len(), 4);
    // Sorting by value and by label.
    s.aggregate = Aggregate::Sum;
    s.sort = SortOrder::ValueDown;
    assert_eq!(cats(&chart(&r, &s).unwrap()).0, ["a", "b", "NULL"]);
    s.sort = SortOrder::LabelDown;
    assert_eq!(cats(&chart(&r, &s).unwrap()).0, ["NULL", "b", "a"]);
}

#[test]
fn top_n_and_other_keep_the_average_right() {
    let rows: &[&[&str]] = &[&["a", "100"], &["b", "50"], &["c", "1"], &["c", "3"], &["d", "8"]];
    let r = rs(&["k", "v"], rows);
    let mut s = ChartSpec {
        x: Some("k".into()),
        ys: vec!["v".into()],
        aggregate: Aggregate::Average,
        top: TopN::Keep(2),
        ..Default::default()
    };
    let p = chart(&r, &s).unwrap();
    let (labels, series) = cats(&p);
    assert_eq!(labels, ["a", "b", "Other (2)"]);
    // (1 + 3 + 8) / 3, not the mean of the two means.
    assert_eq!(series[0].values[2], Some(4.0));
    // Thousands of categories are cut automatically.
    let names: Vec<String> = (0..3000).map(|i| format!("name {i}")).collect();
    let rows: Vec<[&str; 2]> = names.iter().map(|n| [n.as_str(), "1"]).collect();
    let r2 = rs(&["k", "v"], &rows.iter().map(|r| &r[..]).collect::<Vec<_>>());
    s.top = TopN::Auto;
    assert_eq!(cats(&chart(&r2, &s).unwrap()).0.len(), 31);
    s.top = TopN::All;
    assert_eq!(cats(&chart(&r2, &s).unwrap()).0.len(), 3000);
    s.kind = ChartKind::Pie;
    let p = chart(&r2, &s).unwrap();
    assert_eq!(cats(&p).0.len(), 8);
    assert!(p.notes.iter().any(|n| n.contains("no room")));
}

#[test]
fn pies_reject_negatives() {
    let r = rs(&["k", "v"], &[&["a", "1"], &["b", "-1"]]);
    let s = ChartSpec { kind: ChartKind::Pie, x: Some("k".into()), ys: vec!["v".into()], ..Default::default() };
    assert!(chart(&r, &s).unwrap_err().contains("negative"));
    let r = rs(&["k", "v"], &[&["a", "0"], &["b", "0"]]);
    assert!(chart(&r, &s).is_err());
}

#[test]
fn series_and_folding() {
    let rows: Vec<[String; 3]> = (0..12).map(|i| ["x".into(), format!("s{i}"), (i + 1).to_string()]).collect();
    let rows: Vec<Vec<&str>> = rows.iter().map(|r| r.iter().map(String::as_str).collect()).collect();
    let r = rs(&["k", "s", "v"], &rows.iter().map(Vec::as_slice).collect::<Vec<_>>());
    let s = ChartSpec { x: Some("k".into()), ys: vec!["v".into()], series: Some("s".into()), ..Default::default() };
    let p = chart(&r, &s).unwrap();
    let (_, series) = cats(&p);
    assert_eq!(series.len(), MAX_SERIES);
    assert_eq!(series[7].name, "Other (5)");
    assert_eq!(series[7].values, [Some(15.0)]);
}

#[test]
fn time_axis_points() {
    let r = rs(&["d", "v"], &[&["2024-03-02", "2"], &["2024-03-01", "1"], &["NULL", "9"], &["2024-03-03", "NULL"]]);
    let mut s = ChartSpec { kind: ChartKind::Line, x: Some("d".into()), ys: vec!["v".into()], ..Default::default() };
    let p = chart(&r, &s).unwrap();
    let Data::Points { time: Some(TimeKind::Date), series } = &p.data else { panic!("{:?}", p.data) };
    let pts = &series[0].points;
    assert_eq!(pts.len(), 3);
    assert!(pts[0][0] < pts[1][0] && pts[0][1] == 1.0 && pts[2][1].is_nan());
    assert!(p.notes.iter().any(|n| n.contains("without an X")));
    s.kind = ChartKind::Scatter;
    let Data::Points { series, .. } = chart(&r, &s).unwrap().data else { panic!() };
    assert_eq!(series[0].points.len(), 2);
}

#[test]
fn stacked_areas_share_their_x_values() {
    let r = rs(&["x", "s", "v"], &[&["1", "a", "1"], &["2", "a", "2"], &["2", "b", "5"]]);
    let s = ChartSpec {
        kind: ChartKind::Area,
        x: Some("x".into()),
        ys: vec!["v".into()],
        series: Some("s".into()),
        stacked: true,
        ..Default::default()
    };
    let Data::Points { series, .. } = chart(&r, &s).unwrap().data else { panic!() };
    assert_eq!(series[1].points, [[1.0, 0.0], [2.0, 5.0]]);
}

#[test]
fn log_scale_drops_what_it_cannot_show() {
    let r = rs(&["k", "v"], &[&["a", "0"], &["b", "10"]]);
    let s = ChartSpec { x: Some("k".into()), ys: vec!["v".into()], log: true, ..Default::default() };
    let p = chart(&r, &s).unwrap();
    assert_eq!(cats(&p).1[0].values, [None, Some(10.0)]);
    assert!(p.notes[0].contains("log scale"));
}

#[test]
fn cards_and_text_columns() {
    let r = rs(&["k", "v"], &[&["a", "2"], &["b", "3"]]);
    let mut s = ChartSpec { kind: ChartKind::Card, ys: vec!["v".into()], ..Default::default() };
    let Data::Cards(c) = chart(&r, &s).unwrap().data else { panic!() };
    assert_eq!((c[0].label.as_str(), c[0].value), ("Sum of v", Some(5.0)));
    s.ys = vec!["k".into()];
    assert!(chart(&r, &s).unwrap_err().contains("no numbers"));
    s.ys = vec!["gone".into()];
    assert!(chart(&r, &s).unwrap_err().contains("no column"));
}

#[test]
fn choices_survive_a_new_result() {
    let a = rs(&["k", "v", "w"], &[&["a", "1", "2"]]);
    let spec = ChartSpec {
        kind: ChartKind::Line,
        x: Some("k".into()),
        ys: vec!["v".into(), "w".into()],
        title: "T".into(),
        ..Default::default()
    };
    let keep = reconcile(&spec, &profile(&a, None), 1).unwrap();
    assert_eq!(keep, spec);
    let fewer = rs(&["k", "v"], &[&["a", "1"], &["b", "2"]]);
    assert_eq!(reconcile(&spec, &profile(&fewer, None), 2).unwrap().ys, ["v"]);
    let other = rs(&["name", "n"], &[&["a", "1"], &["b", "2"]]);
    let fresh = reconcile(&spec, &profile(&other, None), 2).unwrap();
    assert_eq!((fresh.x.as_deref(), fresh.title.as_str()), (Some("name"), "T"));
}

#[test]
fn a_hundred_thousand_rows() {
    let rows: Vec<Vec<Cell>> =
        (0..200_000).map(|i| vec![Cell::Int(i), Cell::Double((i % 977) as f64), Cell::Text(format!("g{}", i % 5000))]).collect();
    let mut r = rs(&["n", "v", "g"], &[]);
    r.total_rows = rows.len() as u64;
    r.rows = rows;
    let line = ChartSpec { kind: ChartKind::Line, x: Some("n".into()), ys: vec!["v".into()], ..Default::default() };
    let Data::Points { series, .. } = chart(&r, &line).unwrap().data else { panic!() };
    assert_eq!(series[0].points.len(), 200_000);
    assert!(minmax(&series[0].points, 2000).len() <= 2002);
    let bars = ChartSpec { x: Some("g".into()), ys: vec!["v".into()], aggregate: Aggregate::Sum, ..Default::default() };
    assert_eq!(cats(&chart(&r, &bars).unwrap()).0.len(), 31);
}

#[test]
fn downsampling_keeps_peaks_ends_and_gaps() {
    let mut pts: Vec<[f64; 2]> = (0..10_000).map(|i| [i as f64, 0.0]).collect();
    pts[4321][1] = 99.0;
    pts[1234][1] = -7.0;
    pts[8000][1] = f64::NAN;
    let out = minmax(&pts, 100);
    assert!(out.len() < 160);
    assert!(out.iter().any(|p| p[1] == 99.0) && out.iter().any(|p| p[1] == -7.0) && out.iter().any(|p| p[1].is_nan()));
    assert_eq!((out[0][0], out.last().unwrap()[0]), (0.0, 9999.0));
    assert!(out.windows(2).all(|w| w[0][0] <= w[1][0]));
    assert_eq!(window(&pts, 100.0, 102.0).len(), 5);
    let cloud: Vec<[f64; 2]> = (0..50_000).map(|i| [(i % 100) as f64, (i % 7) as f64]).collect();
    assert_eq!(thin(&cloud, (0.0, 100.0), (0.0, 7.0), 100, 7).len(), 700);
    assert!(thin(&cloud, (200.0, 300.0), (0.0, 7.0), 10, 10).is_empty());
}

#[test]
fn ticks_and_labels() {
    assert_eq!(nice_range(0.0, 93.0, 5), (0.0, 100.0));
    assert_eq!(nice_range(-12.0, 47.0, 5), (-20.0, 60.0));
    assert_eq!(nice_range(5.0, 5.0, 4), (2.0, 8.0));
    assert_eq!(nice_range(f64::NAN, 1.0, 4), (0.0, 1.0));
    let (t, step) = linear_ticks(0.0, 1.0, 5);
    assert_eq!((t.len(), tick_label(t[1], step)), (6, "0.2".to_string()));
    assert_eq!(log_ticks(1.0, 1000.0), [1.0, 10.0, 100.0, 1000.0]);
    assert!(log_ticks(0.0, 10.0).is_empty());
    assert_eq!((full(1234567.5), full(-0.0), full(0.25)), ("1,234,567.5".to_string(), "0".to_string(), "0.25".to_string()));
    assert_eq!((compact(1_250_000.0), compact(25_000.0), compact(-3.0)), ("1.25M".to_string(), "25K".to_string(), "-3".to_string()));
    let day = 86400.0;
    let months = time_ticks(0.0, 365.0 * day, 6, TimeKind::Date);
    assert_eq!(months[0].1, "1970");
    assert_eq!(months[1].1, "Mar");
    let days = time_ticks(0.0, 10.0 * day, 6, TimeKind::Date);
    assert!(days.iter().all(|t| t.0 % day == 0.0));
    let minutes = time_ticks(0.0, 600.0, 6, TimeKind::DateTime);
    assert_eq!(minutes[1].1, "00:05");
    assert_eq!(time_ticks(0.0, 4.0 * 3600.0, 4, TimeKind::Clock)[1].1, "01:00");
    assert_eq!(moment_text(3723.0, TimeKind::Clock), "01:02:03");
    assert_eq!(moment_text(day, TimeKind::Date), "1970-01-02");
}
