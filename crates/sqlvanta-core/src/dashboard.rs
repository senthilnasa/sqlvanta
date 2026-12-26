//! Server dashboard metrics.
//!
//! The UI polls `Connection::status()` every few seconds, wraps the result
//! in a [`Snapshot`] and feeds it to a [`Sampler`], which turns two
//! consecutive snapshots into per-second [`Metric`]s and keeps a ring buffer
//! of the last N points of every metric for charts.
//!
//! Recognised counters (matched case-insensitively):
//!
//! * MySQL / MariaDB `SHOW GLOBAL STATUS`: `Questions`, `Threads_connected`,
//!   `Threads_running`, `Bytes_received`, `Bytes_sent`,
//!   `Innodb_buffer_pool_read_requests`, `Innodb_buffer_pool_reads`,
//!   `Slow_queries`, `Uptime`, `Com_select/insert/update/delete/commit/rollback`.
//! * PostgreSQL (`pg_stat_database` row of the current database):
//!   `xact_commit`, `xact_rollback`, `blks_hit`, `blks_read` (with
//!   `block_size`), `numbackends`, `tup_returned`, `tup_fetched`,
//!   `tup_inserted`, `tup_updated`, `tup_deleted`, `temp_bytes`, `deadlocks`,
//!   `temp_files`, `stats_reset`. PostgreSQL counts no network bytes, so
//!   there is no traffic chart: rows and data read are shown instead.
//! * SQL Server: `Packets_received` and `Packets_sent` (`@@PACK_RECEIVED`,
//!   `@@PACK_SENT`), and, best effort, `sys.dm_os_performance_counters` by
//!   counter name: `Batch Requests/sec`, `Transactions/sec`,
//!   `User Connections`, `Buffer cache hit ratio` (+
//!   `Buffer cache hit ratio base`), `Page life expectancy`. The server counts
//!   network packets, not bytes.
//! * SQLite (best effort, from PRAGMAs): `page_count`, `page_size`,
//!   `freelist_count`.
//!
//! Metrics whose inputs are missing are simply omitted.

use std::collections::{BTreeMap, VecDeque};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Status name of a sentence the dashboard shows above the figures.
pub const NOTE: &str = "Dashboard_note";

/// Metric names (stable keys for charts and layouts).
pub mod names {
    pub const QUERIES_PER_SEC: &str = "Queries/sec";
    pub const TRANSACTIONS_PER_SEC: &str = "Transactions/sec";
    pub const COMMITS_PER_SEC: &str = "Commits/sec";
    pub const ROLLBACKS_PER_SEC: &str = "Rollbacks/sec";
    pub const SELECTS_PER_SEC: &str = "Selects/sec";
    pub const INSERTS_PER_SEC: &str = "Inserts/sec";
    pub const UPDATES_PER_SEC: &str = "Updates/sec";
    pub const DELETES_PER_SEC: &str = "Deletes/sec";
    pub const CONNECTIONS: &str = "Connections";
    pub const RUNNING_THREADS: &str = "Running threads";
    pub const BYTES_IN_PER_SEC: &str = "Bytes in/sec";
    pub const BYTES_OUT_PER_SEC: &str = "Bytes out/sec";
    pub const PACKETS_IN_PER_SEC: &str = "Packets in/sec";
    pub const PACKETS_OUT_PER_SEC: &str = "Packets out/sec";
    pub const ROWS_RETURNED_PER_SEC: &str = "Rows returned/sec";
    pub const ROWS_FETCHED_PER_SEC: &str = "Rows fetched/sec";
    pub const ROWS_INSERTED_PER_SEC: &str = "Rows inserted/sec";
    pub const ROWS_UPDATED_PER_SEC: &str = "Rows updated/sec";
    pub const ROWS_DELETED_PER_SEC: &str = "Rows deleted/sec";
    pub const DISK_READ_PER_SEC: &str = "Read into buffers/sec";
    pub const CACHE_READ_PER_SEC: &str = "Found in buffers/sec";
    pub const TEMP_WRITTEN_PER_SEC: &str = "Temp written/sec";
    pub const BUFFER_HIT_RATIO: &str = "Buffer pool hit ratio";
    pub const SLOW_QUERIES: &str = "Slow queries";
    pub const SLOW_QUERIES_PER_MIN: &str = "Slow queries/min";
    pub const UPTIME: &str = "Uptime";
    pub const DEADLOCKS: &str = "Deadlocks";
    pub const TEMP_FILES: &str = "Temp files";
    pub const PAGE_LIFE_EXPECTANCY: &str = "Page life expectancy";
    pub const DATABASE_SIZE: &str = "Database size";
    pub const FREE_PAGES: &str = "Free pages";
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Unit {
    /// Plain count (gauge or total).
    Count,
    PerSec,
    PerMin,
    BytesPerSec,
    Bytes,
    Percent,
    Seconds,
}

impl Unit {
    pub fn suffix(self) -> &'static str {
        match self {
            Unit::Count => "",
            Unit::PerSec => "/s",
            Unit::PerMin => "/min",
            Unit::BytesPerSec => "/s",
            Unit::Bytes => "",
            Unit::Percent => "%",
            Unit::Seconds => "s",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Metric {
    pub name: String,
    pub value: f64,
    pub unit: Unit,
}

impl Metric {
    fn new(name: &str, value: f64, unit: Unit) -> Self {
        Metric { name: name.to_string(), value, unit }
    }

    /// Value formatted for a tile: `1.2 MB/s`, `99.4%`, `3d 4h`.
    pub fn display(&self) -> String {
        match self.unit {
            Unit::Bytes => human_bytes(self.value),
            Unit::BytesPerSec => format!("{}/s", human_bytes(self.value)),
            Unit::Percent => format!("{:.1}%", self.value),
            Unit::Seconds => human_duration(self.value),
            Unit::PerSec => format!("{}/s", trim_number(self.value)),
            Unit::PerMin => format!("{}/min", trim_number(self.value)),
            Unit::Count => trim_number(self.value),
        }
    }
}

fn trim_number(v: f64) -> String {
    if v.abs() >= 100.0 || v.fract() == 0.0 {
        format!("{v:.0}")
    } else {
        format!("{v:.2}")
    }
}

pub fn human_bytes(v: f64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = v.abs();
    let mut i = 0;
    while value >= 1024.0 && i < UNITS.len() - 1 {
        value /= 1024.0;
        i += 1;
    }
    let sign = if v < 0.0 { "-" } else { "" };
    if i == 0 {
        format!("{sign}{value:.0} B")
    } else {
        format!("{sign}{value:.1} {}", UNITS[i])
    }
}

pub fn human_duration(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    let (d, h, m) = (s / 86_400, (s % 86_400) / 3600, (s % 3600) / 60);
    if d > 0 {
        format!("{d}d {h}h")
    } else if h > 0 {
        format!("{h}h {m}m")
    } else if m > 0 {
        format!("{m}m {}s", s % 60)
    } else {
        format!("{s}s")
    }
}

/// One reading of the server's counters.
#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot {
    pub at: DateTime<Utc>,
    /// Counter name (lower-cased) -> numeric value. Non-numeric values
    /// (`ON`, `OFF`, text) are dropped.
    pub values: BTreeMap<String, f64>,
}

impl Snapshot {
    pub fn from_status(pairs: &[(String, String)], at: DateTime<Utc>) -> Self {
        let mut values = BTreeMap::new();
        for (k, v) in pairs {
            if let Ok(n) = v.trim().parse::<f64>() {
                if n.is_finite() {
                    // Duplicates (e.g. one row per database) are summed.
                    *values.entry(k.trim().to_lowercase()).or_insert(0.0) += n;
                }
            }
        }
        Snapshot { at, values }
    }

    pub fn now(pairs: &[(String, String)]) -> Self {
        Self::from_status(pairs, Utc::now())
    }

    pub fn get(&self, name: &str) -> Option<f64> {
        self.values.get(&name.to_lowercase()).copied()
    }

    fn first(&self, names: &[&str]) -> Option<f64> {
        names.iter().find_map(|n| self.get(n))
    }

    /// Seconds between two snapshots.
    pub fn elapsed_since(&self, earlier: &Snapshot) -> f64 {
        (self.at - earlier.at).num_milliseconds() as f64 / 1000.0
    }
}

/// Gauges that need only the current snapshot.
pub fn gauges(cur: &Snapshot) -> Vec<Metric> {
    use names::*;
    let mut out = Vec::new();
    if let Some(v) = cur.first(&["Threads_connected", "numbackends", "User Connections"]) {
        out.push(Metric::new(CONNECTIONS, v, Unit::Count));
    }
    if let Some(v) = cur.get("Threads_running") {
        out.push(Metric::new(RUNNING_THREADS, v, Unit::Count));
    }
    if let Some(v) = cur.get("Slow_queries") {
        out.push(Metric::new(SLOW_QUERIES, v, Unit::Count));
    }
    if let Some(v) = cur.get("Uptime") {
        out.push(Metric::new(UPTIME, v, Unit::Seconds));
    }
    if let Some(v) = cur.get("deadlocks") {
        out.push(Metric::new(DEADLOCKS, v, Unit::Count));
    }
    if let Some(v) = cur.get("temp_files") {
        out.push(Metric::new(TEMP_FILES, v, Unit::Count));
    }
    if let Some(v) = cur.get("Page life expectancy") {
        out.push(Metric::new(PAGE_LIFE_EXPECTANCY, v, Unit::Seconds));
    }
    // SQL Server reports the hit ratio as value / base.
    if let (Some(v), Some(base)) = (cur.get("Buffer cache hit ratio"), cur.get("Buffer cache hit ratio base")) {
        if base > 0.0 {
            out.push(Metric::new(BUFFER_HIT_RATIO, (100.0 * v / base).clamp(0.0, 100.0), Unit::Percent));
        }
    }
    if let (Some(pages), Some(size)) = (cur.get("page_count"), cur.get("page_size")) {
        out.push(Metric::new(DATABASE_SIZE, pages * size, Unit::Bytes));
    }
    if let (Some(free), Some(size)) = (cur.get("freelist_count"), cur.get("page_size")) {
        out.push(Metric::new(FREE_PAGES, free * size, Unit::Bytes));
    }
    out
}

/// Delta of a cumulative counter; `None` when it is missing or went
/// backwards (server restart / statistics reset).
fn delta(prev: &Snapshot, cur: &Snapshot, names: &[&str]) -> Option<f64> {
    for n in names {
        if let (Some(a), Some(b)) = (prev.get(n), cur.get(n)) {
            return if b >= a { Some(b - a) } else { None };
        }
    }
    None
}

fn sum_delta(prev: &Snapshot, cur: &Snapshot, names: &[&str]) -> Option<f64> {
    let parts: Vec<f64> = names.iter().filter_map(|n| delta(prev, cur, &[n])).collect();
    if parts.is_empty() {
        None
    } else {
        Some(parts.iter().sum())
    }
}

/// Metrics for the interval between `prev` and `cur` (`elapsed` seconds):
/// per-second rates, hit ratios over the interval, plus the [`gauges`] of
/// `cur`. Rates are omitted when `elapsed <= 0` or a counter was reset.
pub fn rates(prev: &Snapshot, cur: &Snapshot, elapsed: f64) -> Vec<Metric> {
    use names::*;
    let mut out = gauges(cur);
    // A restart or a statistics reset: the totals started over, even where
    // they have already passed the earlier reading again.
    let restarted =
        matches!((prev.get("Uptime"), cur.get("Uptime")), (Some(a), Some(b)) if b < a) || prev.get("stats_reset") != cur.get("stats_reset");
    if restarted {
        return out;
    }
    let per_sec = |d: Option<f64>| d.filter(|_| elapsed > 0.0).map(|d| d / elapsed);
    let push_rate = |out: &mut Vec<Metric>, name: &str, value: Option<f64>, unit: Unit| {
        if let Some(v) = value {
            out.push(Metric::new(name, v, unit));
        }
    };

    // Statement / transaction throughput. PostgreSQL has no statement counter,
    // and SQL Server counts transactions started, not commits.
    push_rate(&mut out, QUERIES_PER_SEC, per_sec(delta(prev, cur, &["Questions", "Queries", "Batch Requests/sec"])), Unit::PerSec);
    let transactions = sum_delta(prev, cur, &["xact_commit", "xact_rollback"]).or_else(|| delta(prev, cur, &["Transactions/sec"]));
    push_rate(&mut out, TRANSACTIONS_PER_SEC, per_sec(transactions), Unit::PerSec);
    push_rate(&mut out, COMMITS_PER_SEC, per_sec(delta(prev, cur, &["Com_commit", "xact_commit"])), Unit::PerSec);
    push_rate(&mut out, ROLLBACKS_PER_SEC, per_sec(delta(prev, cur, &["Com_rollback", "xact_rollback"])), Unit::PerSec);
    // Statements on MySQL and MariaDB, rows on PostgreSQL.
    for (name, counter) in [
        (SELECTS_PER_SEC, "Com_select"),
        (INSERTS_PER_SEC, "Com_insert"),
        (UPDATES_PER_SEC, "Com_update"),
        (DELETES_PER_SEC, "Com_delete"),
        (ROWS_RETURNED_PER_SEC, "tup_returned"),
        (ROWS_FETCHED_PER_SEC, "tup_fetched"),
        (ROWS_INSERTED_PER_SEC, "tup_inserted"),
        (ROWS_UPDATED_PER_SEC, "tup_updated"),
        (ROWS_DELETED_PER_SEC, "tup_deleted"),
    ] {
        push_rate(&mut out, name, per_sec(delta(prev, cur, &[counter])), Unit::PerSec);
    }
    let block = cur.get("block_size");
    let bytes = |counter: &str| Some(delta(prev, cur, &[counter])? * block?);
    push_rate(&mut out, DISK_READ_PER_SEC, per_sec(bytes("blks_read")), Unit::BytesPerSec);
    push_rate(&mut out, CACHE_READ_PER_SEC, per_sec(bytes("blks_hit")), Unit::BytesPerSec);
    push_rate(&mut out, TEMP_WRITTEN_PER_SEC, per_sec(delta(prev, cur, &["temp_bytes"])), Unit::BytesPerSec);

    // Network.
    push_rate(&mut out, BYTES_IN_PER_SEC, per_sec(delta(prev, cur, &["Bytes_received"])), Unit::BytesPerSec);
    push_rate(&mut out, BYTES_OUT_PER_SEC, per_sec(delta(prev, cur, &["Bytes_sent"])), Unit::BytesPerSec);
    push_rate(&mut out, PACKETS_IN_PER_SEC, per_sec(delta(prev, cur, &["Packets_received"])), Unit::PerSec);
    push_rate(&mut out, PACKETS_OUT_PER_SEC, per_sec(delta(prev, cur, &["Packets_sent"])), Unit::PerSec);

    // Slow queries.
    if elapsed > 0.0 {
        if let Some(d) = delta(prev, cur, &["Slow_queries"]) {
            out.push(Metric::new(SLOW_QUERIES_PER_MIN, d * 60.0 / elapsed, Unit::PerMin));
        }
    }

    // Cache hit ratio over the interval (falls back to the lifetime ratio
    // when nothing was read in the interval).
    let hit = |misses: &str, requests_or_hits: &str, hits_are_hits: bool| -> Option<f64> {
        let (m_prev, m_cur) = (prev.get(misses)?, cur.get(misses)?);
        let (r_prev, r_cur) = (prev.get(requests_or_hits)?, cur.get(requests_or_hits)?);
        if m_cur < m_prev || r_cur < r_prev {
            return None;
        }
        let (dm, dr) = (m_cur - m_prev, r_cur - r_prev);
        let ratio = |m: f64, r: f64| -> Option<f64> {
            let total = if hits_are_hits { r + m } else { r };
            (total > 0.0).then(|| (100.0 * (1.0 - m / total)).clamp(0.0, 100.0))
        };
        ratio(dm, dr).or_else(|| ratio(m_cur, r_cur))
    };
    let ratio = hit("Innodb_buffer_pool_reads", "Innodb_buffer_pool_read_requests", false).or_else(|| hit("blks_read", "blks_hit", true));
    if let Some(r) = ratio {
        // A SQL Server gauge may already have been added by `gauges`.
        out.retain(|m| m.name != BUFFER_HIT_RATIO);
        out.push(Metric::new(BUFFER_HIT_RATIO, r, Unit::Percent));
    }
    out
}

/// One point of a chart series.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Point {
    pub at: DateTime<Utc>,
    pub value: f64,
}

/// Ring buffer of the last `capacity` points of every metric.
#[derive(Debug, Clone)]
pub struct History {
    capacity: usize,
    /// First-seen order, so charts keep a stable layout.
    order: Vec<String>,
    series: BTreeMap<String, VecDeque<Point>>,
}

impl History {
    pub fn new(capacity: usize) -> Self {
        History { capacity: capacity.max(1), order: Vec::new(), series: BTreeMap::new() }
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn push(&mut self, at: DateTime<Utc>, metrics: &[Metric]) {
        for m in metrics {
            if !m.value.is_finite() {
                continue;
            }
            let s = match self.series.get_mut(&m.name) {
                Some(s) => s,
                None => {
                    self.order.push(m.name.clone());
                    self.series.entry(m.name.clone()).or_default()
                }
            };
            if s.len() == self.capacity {
                s.pop_front();
            }
            s.push_back(Point { at, value: m.value });
        }
    }

    /// Metric names in first-seen order.
    pub fn names(&self) -> &[String] {
        &self.order
    }

    pub fn points(&self, name: &str) -> impl Iterator<Item = &Point> {
        self.series.get(name).into_iter().flat_map(|s| s.iter())
    }

    pub fn values(&self, name: &str) -> Vec<f64> {
        self.points(name).map(|p| p.value).collect()
    }

    pub fn latest(&self, name: &str) -> Option<f64> {
        self.series.get(name).and_then(|s| s.back()).map(|p| p.value)
    }

    pub fn len(&self, name: &str) -> usize {
        self.series.get(name).map(|s| s.len()).unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.series.values().all(|s| s.is_empty())
    }

    /// `(min, max)` of a series, for chart axes.
    pub fn range(&self, name: &str) -> Option<(f64, f64)> {
        let mut it = self.points(name).map(|p| p.value);
        let first = it.next()?;
        Some(it.fold((first, first), |(lo, hi), v| (lo.min(v), hi.max(v))))
    }

    pub fn clear(&mut self) {
        self.order.clear();
        self.series.clear();
    }
}

/// Keeps the previous snapshot and the history; call [`Sampler::feed`] once
/// per poll.
#[derive(Debug, Clone)]
pub struct Sampler {
    prev: Option<Snapshot>,
    pub history: History,
    /// Metrics of the latest poll, for the tiles.
    pub latest: Vec<Metric>,
}

impl Sampler {
    pub fn new(capacity: usize) -> Self {
        Sampler { prev: None, history: History::new(capacity), latest: Vec::new() }
    }

    /// Process a new snapshot and return its metrics. The first poll only
    /// yields gauges (there is nothing to diff against).
    pub fn feed(&mut self, snapshot: Snapshot) -> &[Metric] {
        let metrics = match &self.prev {
            Some(prev) => rates(prev, &snapshot, snapshot.elapsed_since(prev)),
            None => gauges(&snapshot),
        };
        self.history.push(snapshot.at, &metrics);
        self.latest = metrics;
        self.prev = Some(snapshot);
        &self.latest
    }

    /// Forget the previous snapshot (after reconnecting).
    pub fn reset(&mut self) {
        self.prev = None;
        self.latest.clear();
        self.history.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, TimeZone};

    fn snap(secs: i64, pairs: &[(&str, &str)]) -> Snapshot {
        let at = Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap() + Duration::seconds(secs);
        let p: Vec<(String, String)> = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        Snapshot::from_status(&p, at)
    }

    fn get(m: &[Metric], name: &str) -> f64 {
        m.iter().find(|x| x.name == name).unwrap_or_else(|| panic!("{name} missing in {m:?}")).value
    }

    fn has(m: &[Metric], name: &str) -> bool {
        m.iter().any(|x| x.name == name)
    }

    #[allow(clippy::too_many_arguments)]
    fn mysql(t: i64, q: u64, bytes_in: u64, bytes_out: u64, reads: u64, reqs: u64, slow: u64, commits: u64) -> Snapshot {
        snap(
            t,
            &[
                ("Questions", &q.to_string()),
                ("Threads_connected", "12"),
                ("Threads_running", "3"),
                ("Bytes_received", &bytes_in.to_string()),
                ("Bytes_sent", &bytes_out.to_string()),
                ("Innodb_buffer_pool_reads", &reads.to_string()),
                ("Innodb_buffer_pool_read_requests", &reqs.to_string()),
                ("Slow_queries", &slow.to_string()),
                ("Uptime", "93784"),
                ("Com_select", &(q / 2).to_string()),
                ("Com_insert", &(q / 10).to_string()),
                ("Com_update", "0"),
                ("Com_delete", "0"),
                ("Com_commit", &commits.to_string()),
                ("Com_rollback", "1"),
                ("Innodb_buffer_pool_pages_total", "8192"),
                ("Version", "8.4.0"),
                ("Ssl_cipher", ""),
            ],
        )
    }

    #[test]
    fn mysql_rates() {
        let a = mysql(0, 1000, 10_000, 50_000, 100, 10_000, 5, 40);
        let b = mysql(10, 2000, 30_000, 150_000, 110, 20_000, 8, 90);
        let m = rates(&a, &b, 10.0);
        assert_eq!(get(&m, names::QUERIES_PER_SEC), 100.0);
        assert_eq!(get(&m, names::BYTES_IN_PER_SEC), 2000.0);
        assert_eq!(get(&m, names::BYTES_OUT_PER_SEC), 10_000.0);
        assert_eq!(get(&m, names::COMMITS_PER_SEC), 5.0);
        assert_eq!(get(&m, names::ROLLBACKS_PER_SEC), 0.0);
        assert_eq!(get(&m, names::SELECTS_PER_SEC), 50.0);
        assert_eq!(get(&m, names::INSERTS_PER_SEC), 10.0);
        assert_eq!(get(&m, names::CONNECTIONS), 12.0);
        assert_eq!(get(&m, names::RUNNING_THREADS), 3.0);
        assert_eq!(get(&m, names::SLOW_QUERIES), 8.0);
        assert_eq!(get(&m, names::SLOW_QUERIES_PER_MIN), 18.0);
        assert_eq!(get(&m, names::UPTIME), 93784.0);
        // interval: 10 misses out of 10_000 requests
        assert!((get(&m, names::BUFFER_HIT_RATIO) - 99.9).abs() < 1e-9);
        let unit = m.iter().find(|x| x.name == names::BUFFER_HIT_RATIO).unwrap().unit;
        assert_eq!(unit, Unit::Percent);
    }

    #[test]
    fn counter_reset_and_zero_elapsed() {
        let a = mysql(0, 5000, 1, 1, 1, 100, 9, 10);
        let restarted = mysql(10, 20, 1, 1, 1, 100, 0, 1);
        let m = rates(&a, &restarted, 10.0);
        assert!(!has(&m, names::QUERIES_PER_SEC), "no negative rate after a restart");
        assert!(!has(&m, names::SLOW_QUERIES_PER_MIN));
        assert!(has(&m, names::CONNECTIONS), "gauges survive");
        let m = rates(&a, &a, 0.0);
        assert!(!has(&m, names::QUERIES_PER_SEC));
        assert!(has(&m, names::UPTIME));
    }

    #[test]
    fn hit_ratio_falls_back_to_lifetime_when_idle() {
        let a = mysql(0, 0, 0, 0, 50, 1000, 0, 0);
        let b = mysql(5, 0, 0, 0, 50, 1000, 0, 0);
        let m = rates(&a, &b, 5.0);
        assert!((get(&m, names::BUFFER_HIT_RATIO) - 95.0).abs() < 1e-9);
        // nothing ever read: no ratio at all
        let z = mysql(0, 0, 0, 0, 0, 0, 0, 0);
        assert!(!has(&rates(&z, &z, 5.0), names::BUFFER_HIT_RATIO));
    }

    #[test]
    fn postgres_rates() {
        let a = snap(
            0,
            &[
                ("xact_commit", "1000"),
                ("xact_rollback", "10"),
                ("blks_hit", "9000"),
                ("blks_read", "1000"),
                ("numbackends", "7"),
                ("tup_returned", "500"),
                ("tup_inserted", "50"),
                ("tup_updated", "5"),
                ("tup_deleted", "1"),
                ("deadlocks", "0"),
                ("temp_files", "2"),
            ],
        );
        let b = snap(
            5,
            &[
                ("xact_commit", "1100"),
                ("xact_rollback", "15"),
                ("blks_hit", "9900"),
                ("blks_read", "1010"),
                ("numbackends", "9"),
                ("tup_returned", "1500"),
                ("tup_inserted", "100"),
                ("tup_updated", "5"),
                ("tup_deleted", "1"),
                ("deadlocks", "1"),
                ("temp_files", "2"),
            ],
        );
        let m = rates(&a, &b, 5.0);
        assert_eq!(get(&m, names::COMMITS_PER_SEC), 20.0);
        assert_eq!(get(&m, names::ROLLBACKS_PER_SEC), 1.0);
        assert_eq!(get(&m, names::TRANSACTIONS_PER_SEC), 21.0);
        assert!(!has(&m, names::QUERIES_PER_SEC), "no statement counter");
        assert_eq!(get(&m, names::CONNECTIONS), 9.0);
        assert_eq!(get(&m, names::ROWS_RETURNED_PER_SEC), 200.0);
        assert_eq!(get(&m, names::ROWS_INSERTED_PER_SEC), 10.0);
        assert!(!has(&m, names::SELECTS_PER_SEC), "rows are not statements");
        assert_eq!(get(&m, names::DEADLOCKS), 1.0);
        // 900 hits, 10 reads
        assert!((get(&m, names::BUFFER_HIT_RATIO) - 100.0 * 900.0 / 910.0).abs() < 1e-9);
        assert!(!has(&m, names::BYTES_IN_PER_SEC));
    }

    #[test]
    fn sql_server_best_effort() {
        let a = snap(
            0,
            &[
                ("Batch Requests/sec", "1000"),
                ("User Connections", "20"),
                ("Buffer cache hit ratio", "990"),
                ("Buffer cache hit ratio base", "1000"),
                ("Page life expectancy", "3600"),
                ("Transactions/sec", "300"),
            ],
        );
        let b = snap(
            10,
            &[
                ("Batch Requests/sec", "1500"),
                ("User Connections", "22"),
                ("Buffer cache hit ratio", "990"),
                ("Buffer cache hit ratio base", "1000"),
                ("Page life expectancy", "3700"),
                ("Transactions/sec", "400"),
            ],
        );
        let m = rates(&a, &b, 10.0);
        assert_eq!(get(&m, names::QUERIES_PER_SEC), 50.0);
        assert_eq!(get(&m, names::TRANSACTIONS_PER_SEC), 10.0);
        assert!(!has(&m, names::COMMITS_PER_SEC));
        assert_eq!(get(&m, names::CONNECTIONS), 22.0);
        assert_eq!(get(&m, names::PAGE_LIFE_EXPECTANCY), 3700.0);
        assert!((get(&m, names::BUFFER_HIT_RATIO) - 99.0).abs() < 1e-9);
        assert_eq!(m.iter().filter(|x| x.name == names::BUFFER_HIT_RATIO).count(), 1);
    }

    #[test]
    fn postgres_data_rates_and_reset() {
        let at = |t, reset: &str, n: u64| {
            let n = n.to_string();
            snap(
                t,
                &[
                    ("block_size", "8192"),
                    ("stats_reset", reset),
                    ("blks_read", &n),
                    ("blks_hit", &n),
                    ("temp_bytes", &n),
                    ("tup_fetched", &n),
                ],
            )
        };
        let m = rates(&at(0, "0", 100), &at(2, "0", 300), 2.0);
        assert_eq!(get(&m, names::DISK_READ_PER_SEC), 819_200.0);
        assert_eq!(get(&m, names::CACHE_READ_PER_SEC), 819_200.0);
        assert_eq!(get(&m, names::TEMP_WRITTEN_PER_SEC), 100.0);
        assert_eq!(get(&m, names::ROWS_FETCHED_PER_SEC), 100.0);
        // Reset between two polls, with the totals already past the last ones.
        let m = rates(&at(0, "0", 100), &at(2, "1700000000.5", 300), 2.0);
        assert!(!has(&m, names::DISK_READ_PER_SEC) && !has(&m, names::ROWS_FETCHED_PER_SEC), "{m:?}");
    }

    #[test]
    fn packets_and_their_wrap() {
        let at = |t, up: &str, i: &str, o: &str| snap(t, &[("Uptime", up), ("Packets_received", i), ("Packets_sent", o)]);
        let m = rates(&at(0, "10", "100", "2147483600"), &at(2, "12", "500", "-2147483000"), 2.0);
        assert_eq!(get(&m, names::PACKETS_IN_PER_SEC), 200.0);
        assert!(!has(&m, names::PACKETS_OUT_PER_SEC), "no rate over a wrap");
        assert!(!has(&m, names::BYTES_IN_PER_SEC), "packets are not bytes");
        let m = rates(&at(0, "500", "100", "100"), &at(2, "1", "900", "900"), 2.0);
        assert!(!has(&m, names::PACKETS_IN_PER_SEC), "restarted");
    }

    #[test]
    fn sqlite_gauges() {
        let s = snap(0, &[("page_count", "100"), ("page_size", "4096"), ("freelist_count", "5")]);
        let m = gauges(&s);
        assert_eq!(get(&m, names::DATABASE_SIZE), 409_600.0);
        assert_eq!(get(&m, names::FREE_PAGES), 20_480.0);
        assert_eq!(m.len(), 2);
    }

    #[test]
    fn snapshot_parsing() {
        let s = snap(0, &[("Questions", " 42 "), ("Version", "8.4"), ("Flag", "ON"), ("Empty", ""), ("Questions", "8"), ("nan", "NaN")]);
        assert_eq!(s.get("questions"), Some(50.0), "duplicates are summed, case-insensitive");
        assert_eq!(s.get("QUESTIONS"), Some(50.0));
        assert_eq!(s.get("Flag"), None);
        assert_eq!(s.get("nan"), None);
        assert_eq!(s.get("Version"), Some(8.4));
    }

    #[test]
    fn history_is_a_ring_buffer() {
        let mut h = History::new(3);
        assert!(h.is_empty());
        let t0 = Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap();
        for i in 0..5 {
            h.push(t0 + Duration::seconds(i), &[Metric::new("a", i as f64, Unit::Count), Metric::new("b", 10.0 - i as f64, Unit::PerSec)]);
        }
        assert_eq!(h.values("a"), vec![2.0, 3.0, 4.0]);
        assert_eq!(h.values("b"), vec![8.0, 7.0, 6.0]);
        assert_eq!(h.latest("a"), Some(4.0));
        assert_eq!(h.len("a"), 3);
        assert_eq!(h.range("b"), Some((6.0, 8.0)));
        assert_eq!(h.names(), &["a".to_string(), "b".to_string()]);
        assert_eq!(h.points("a").next().unwrap().at, t0 + Duration::seconds(2));
        assert!(h.values("zzz").is_empty());
        assert_eq!(h.range("zzz"), None);
        h.push(t0, &[Metric::new("c", f64::NAN, Unit::Count)]);
        assert!(!h.names().contains(&"c".to_string()), "non-finite values are dropped");
        h.clear();
        assert!(h.is_empty());
        assert_eq!(History::new(0).capacity(), 1);
    }

    #[test]
    fn sampler_feeds_history() {
        let mut s = Sampler::new(10);
        let first = s.feed(mysql(0, 1000, 0, 0, 0, 1000, 0, 0)).to_vec();
        assert!(!first.iter().any(|m| m.name == names::QUERIES_PER_SEC));
        assert!(first.iter().any(|m| m.name == names::CONNECTIONS));
        let second = s.feed(mysql(2, 1400, 0, 0, 0, 2000, 0, 0)).to_vec();
        assert_eq!(get(&second, names::QUERIES_PER_SEC), 200.0);
        assert_eq!(s.history.values(names::QUERIES_PER_SEC), vec![200.0]);
        assert_eq!(s.history.len(names::CONNECTIONS), 2);
        s.reset();
        assert!(s.history.is_empty() && s.latest.is_empty());
        assert!(!s.feed(mysql(5, 1, 0, 0, 0, 1, 0, 0)).iter().any(|m| m.name == names::QUERIES_PER_SEC));
    }

    #[test]
    fn display_formatting() {
        assert_eq!(Metric::new("x", 1_572_864.0, Unit::BytesPerSec).display(), "1.5 MB/s");
        assert_eq!(Metric::new("x", 512.0, Unit::Bytes).display(), "512 B");
        assert_eq!(Metric::new("x", 99.44, Unit::Percent).display(), "99.4%");
        assert_eq!(Metric::new("x", 93_784.0, Unit::Seconds).display(), "1d 2h");
        assert_eq!(Metric::new("x", 3725.0, Unit::Seconds).display(), "1h 2m");
        assert_eq!(Metric::new("x", 125.0, Unit::Seconds).display(), "2m 5s");
        assert_eq!(Metric::new("x", 12.5, Unit::PerSec).display(), "12.50/s");
        assert_eq!(Metric::new("x", 300.0, Unit::PerSec).display(), "300/s");
        assert_eq!(Metric::new("x", 7.0, Unit::Count).display(), "7");
        assert_eq!(Unit::Percent.suffix(), "%");
    }
}
