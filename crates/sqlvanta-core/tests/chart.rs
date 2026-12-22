//! Charts of real results: every driver returns numbers, dates and NULLs in its
//! own way. SQLite always runs; the servers are skipped without their URL.

use sqlvanta_core::chart::{self, ChartKind, ChartSpec, ColumnKind, Data};
use sqlvanta_core::db::{CancelToken, ExecOptions, ResultSet};
use sqlvanta_core::engine::Session;
use sqlvanta_core::profile::{ConnectionProfile, EngineKind, SslMode};

fn decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `scheme://user:password@host:port[/database]`
async fn connect(var: &str, engine: EngineKind) -> Option<Session> {
    let url = std::env::var(var).ok().filter(|u| !u.is_empty());
    let Some(url) = url else {
        println!("{var} not set: skipping");
        return None;
    };
    let rest = url.split_once("://").expect("URL").1;
    let (auth, tail) = rest.rsplit_once('@').expect("user:password@host");
    let (user, password) = auth.split_once(':').unwrap_or((auth, ""));
    let (hostport, db) = tail.split_once('/').unwrap_or((tail, ""));
    let (host, port) = hostport.split_once(':').expect("host:port");
    let p = ConnectionProfile {
        name: "chart-test".into(),
        engine,
        host: host.into(),
        port: port.parse().unwrap(),
        username: decode(user),
        database: decode(db),
        ssl_mode: SslMode::Preferred,
        ..Default::default()
    };
    Some(Session::connect(p, Some(&decode(password))).await.expect("connect"))
}

async fn query(s: &Session, sql: &str) -> ResultSet {
    let mut c = s.conn().await.expect("conn");
    let mut out = c.execute_script(sql, &ExecOptions::default(), &CancelToken::new(), |_, _| {}).await;
    let o = out.remove(0);
    assert!(o.error.is_none(), "{:?}", o.error);
    o.result_sets.into_iter().next().expect("a result")
}

/// Three rows: a decimal, a double, a date, a date-time, a time of day, a
/// word and a NULL, built from literals so no table is needed.
fn sql(cast: [&str; 5]) -> String {
    let [decimal, double, date, stamp, time] = cast;
    let row = |n: i32, word: &str, amount: &str| {
        let value = |t: &str, v: &str| if v == "NULL" { format!("CAST(NULL AS {t})") } else { format!("CAST('{v}' AS {t})") };
        format!(
            "SELECT {n} AS n, '{word}' AS city, {} AS amount, {} AS ratio, {} AS day, {} AS at_time, {} AS clock",
            value(decimal, amount),
            value(double, "0.5"),
            value(date, &format!("2024-01-0{n}")),
            value(stamp, &format!("2024-01-0{n} 12:30:00")),
            value(time, "12:30:00"),
        )
    };
    [row(1, "Oslo", "10.25"), row(2, "Rome", "-3.50"), row(3, "Oslo", "NULL")].join(" UNION ALL ")
}

async fn check(s: &Session, cast: [&str; 5]) {
    let rs = query(s, &sql(cast)).await;
    let columns = chart::profile(&rs, None);
    let kinds: Vec<ColumnKind> = columns.iter().map(|c| c.kind).collect();
    use ColumnKind::*;
    assert_eq!(kinds, [Number, Text, Number, Number, Date, DateTime, Time], "{:?}", rs.rows);

    let spec = chart::suggest(&columns, rs.rows.len()).expect("a chart");
    assert_eq!((spec.kind, spec.x.as_deref()), (ChartKind::Column, Some("day")), "{spec:?}");
    chart::prepare(&rs, None, &columns, &spec).expect("auto chart");

    let sum = ChartSpec {
        x: Some("city".into()),
        ys: vec!["amount".into()],
        aggregate: chart::Aggregate::Sum,
        ..Default::default()
    };
    let Data::Categories { labels, series, .. } = chart::prepare(&rs, None, &columns, &sum).unwrap().data else { panic!() };
    assert_eq!(labels, ["Oslo", "Rome"]);
    assert_eq!(series[0].values, [Some(10.25), Some(-3.5)]);

    let line = ChartSpec { kind: ChartKind::Line, x: Some("at_time".into()), ys: vec!["amount".into()], ..Default::default() };
    let Data::Points { time: Some(_), series } = chart::prepare(&rs, None, &columns, &line).unwrap().data else { panic!() };
    let p = &series[0].points;
    assert_eq!(p.len(), 3);
    assert_eq!(p[1][0] - p[0][0], 86400.0);
    assert!(p[2][1].is_nan());

    // Aggregates of the server come back as decimals.
    let totals = query(s, "SELECT COUNT(*) AS users, SUM(x) AS total FROM (SELECT 1.50 AS x UNION ALL SELECT 2.25) t").await;
    let columns = chart::profile(&totals, None);
    let spec = chart::suggest(&columns, 1).unwrap();
    let Data::Cards(cards) = chart::prepare(&totals, None, &columns, &spec).unwrap().data else { panic!("{spec:?}") };
    assert_eq!(cards.iter().map(|c| c.value).collect::<Vec<_>>(), [Some(2.0), Some(3.75)]);
}

#[tokio::test]
async fn mysql() {
    if let Some(s) = connect("SQLVANTA_TEST_MYSQL_URL", EngineKind::MySql).await {
        check(&s, ["DECIMAL(10,2)", "DOUBLE", "DATE", "DATETIME", "TIME"]).await;
    }
}

#[tokio::test]
async fn mariadb() {
    if let Some(s) = connect("SQLVANTA_TEST_MARIADB_URL", EngineKind::MySql).await {
        check(&s, ["DECIMAL(10,2)", "DOUBLE", "DATE", "DATETIME", "TIME"]).await;
    }
}

#[tokio::test]
async fn postgres() {
    if let Some(s) = connect("SQLVANTA_TEST_POSTGRES_URL", EngineKind::Postgres).await {
        check(&s, ["numeric(10,2)", "double precision", "date", "timestamp", "time"]).await;
        // Zoned moments are placed on the axis in UTC.
        let rs = query(&s, "SELECT TIMESTAMPTZ '2024-01-01 00:00:00+00' AS a, TIMESTAMPTZ '2024-01-01 02:00:00+02' AS b").await;
        let at = |c| chart::moment(&rs.rows[0][c]).expect("a moment").0;
        assert_eq!(at(0), at(1));
    }
}

#[tokio::test]
async fn mssql() {
    if let Some(s) = connect("SQLVANTA_TEST_MSSQL_URL", EngineKind::SqlServer).await {
        check(&s, ["DECIMAL(10,2)", "FLOAT", "DATE", "DATETIME2", "TIME"]).await;
        let rs = query(&s, "SELECT CAST('2024-01-01 02:00:00 +02:00' AS DATETIMEOFFSET) AS a").await;
        assert_eq!(chart::moment(&rs.rows[0][0]).map(|m| m.0), Some(1_704_067_200.0), "{:?}", rs.rows);
    }
}

#[tokio::test]
async fn sqlite() {
    let dir = tempfile::tempdir().unwrap();
    let p = ConnectionProfile {
        engine: EngineKind::Sqlite,
        host: dir.path().join("t.db").to_string_lossy().into_owned(),
        port: 0,
        username: String::new(),
        ..Default::default()
    };
    let s = Session::connect(p, None).await.expect("open");
    // SQLite has no date types: text is what a column holds.
    let rs = query(
        &s,
        "SELECT 'Oslo' AS city, 1.5 AS amount, '2024-01-01' AS day UNION ALL SELECT 'Rome', NULL, '2024-01-02'",
    )
    .await;
    let columns = chart::profile(&rs, None);
    let kinds: Vec<ColumnKind> = columns.iter().map(|c| c.kind).collect();
    assert_eq!(kinds, [ColumnKind::Text, ColumnKind::Number, ColumnKind::Date]);
    let spec = chart::suggest(&columns, 2).unwrap();
    chart::prepare(&rs, None, &columns, &spec).unwrap();
}
