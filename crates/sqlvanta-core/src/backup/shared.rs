//! What the PostgreSQL, SQL Server and SQLite dumps have in common: writing,
//! progress, `INSERT` batching and dependency order.

use std::collections::{BTreeSet, HashMap};

use super::{DumpOptions, DumpPhase, DumpProgress, DumpStats, Sink};
use crate::db::CancelToken;
use crate::{Error, Result};

/// The state of one running dump.
pub(super) struct Dump<'a, 'o> {
    pub opts: &'a DumpOptions,
    pub sink: &'a mut Sink<'o>,
    progress: &'a mut (dyn FnMut(DumpProgress) + Send),
    cancel: &'a CancelToken,
    pub stats: &'a mut DumpStats,
    /// The database (or schema) being written.
    pub database: String,
    files: usize,
}

impl<'a, 'o> Dump<'a, 'o> {
    pub fn new(
        opts: &'a DumpOptions,
        sink: &'a mut Sink<'o>,
        progress: &'a mut (dyn FnMut(DumpProgress) + Send),
        cancel: &'a CancelToken,
        stats: &'a mut DumpStats,
    ) -> Self {
        Dump { opts, sink, progress, cancel, stats, database: String::new(), files: 0 }
    }

    pub fn w(&mut self, s: &str) -> Result<()> {
        self.sink.w(s)
    }

    /// With one file per object: start the next file. Files are numbered,
    /// because they have to be run in the order they were written.
    pub fn file(&mut self, name: &str, context: &str) -> Result<()> {
        if !self.sink.out.split() {
            return Ok(());
        }
        self.files += 1;
        self.sink.file_with(&format!("{:04}_{name}", self.files), context)
    }

    pub fn check(&self) -> Result<()> {
        if self.cancel.is_cancelled() {
            Err(Error::Cancelled)
        } else {
            Ok(())
        }
    }

    pub fn progress(&mut self, phase: DumpPhase, object: &str, done: usize, total: usize) {
        (self.progress)(DumpProgress {
            phase,
            database: self.database.clone(),
            object: object.to_string(),
            objects_done: done,
            objects_total: total,
            rows: self.stats.rows,
            bytes: self.sink.bytes,
        });
    }

    /// Something that cannot be written: a warning, or the end of the dump.
    pub fn skip(&mut self, what: impl std::fmt::Display) -> Result<()> {
        if self.opts.abort_on_error {
            return Err(Error::invalid(format!("Cannot back up {what}")));
        }
        self.warn(format!("{what} skipped"));
        Ok(())
    }

    pub fn warn(&mut self, text: impl Into<String>) {
        let text = text.into();
        if !self.stats.warnings.contains(&text) {
            self.stats.warnings.push(text);
        }
    }

    /// Count one written row, checking for cancellation now and then.
    pub fn row(&mut self, object: &str, done: usize, total: usize) -> Result<()> {
        self.stats.rows += 1;
        if self.stats.rows % 1024 == 0 {
            self.check()?;
        }
        if self.stats.rows % 5000 == 0 {
            self.progress(DumpPhase::Tables, object, done, total);
        }
        Ok(())
    }
}

/// Collects value tuples into `INSERT` statements.
pub(super) struct Inserts {
    /// `INSERT INTO t (cols) VALUES` without the newline.
    head: String,
    /// Written after each statement.
    end: &'static str,
    buf: String,
    count: usize,
    per_statement: usize,
    max_bytes: usize,
}

impl Inserts {
    /// `max_rows` is the engine's own limit per statement.
    pub fn new(opts: &DumpOptions, head: String, end: &'static str, max_rows: usize) -> Self {
        Self {
            head,
            end,
            buf: String::new(),
            count: 0,
            per_statement: if opts.bulk_insert { opts.rows_per_insert.clamp(1, max_rows) } else { 1 },
            max_bytes: opts.max_insert_bytes.clamp(1024, 16 << 20),
        }
    }

    /// Add `(...)`.
    pub fn push(&mut self, dump: &mut Dump<'_, '_>, tuple: &str) -> Result<()> {
        if self.count == 0 {
            self.buf.push_str(&self.head);
            self.buf.push('\n');
        } else {
            self.buf.push_str(",\n");
        }
        self.buf.push_str(tuple);
        self.count += 1;
        if self.count >= self.per_statement || self.buf.len() >= self.max_bytes {
            self.flush(dump)?;
        }
        Ok(())
    }

    pub fn flush(&mut self, dump: &mut Dump<'_, '_>) -> Result<()> {
        if self.count > 0 {
            self.buf.push_str(self.end);
            dump.w(&self.buf)?;
            self.buf.clear();
            self.count = 0;
        }
        Ok(())
    }
}

/// Indexes `0..n` ordered so that each comes after what it depends on;
/// `edges` holds `(item, depends on)`. Otherwise the original order is kept,
/// and a cycle is broken at its first item.
pub(super) fn dependency_order(n: usize, edges: &[(usize, usize)]) -> Vec<usize> {
    let mut waiting = vec![0usize; n];
    let mut users: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut seen = BTreeSet::new();
    for &(item, on) in edges {
        if item != on && item < n && on < n && seen.insert((item, on)) {
            waiting[item] += 1;
            users.entry(on).or_default().push(item);
        }
    }
    let mut ready: BTreeSet<usize> = (0..n).filter(|i| waiting[*i] == 0).collect();
    let mut left: BTreeSet<usize> = (0..n).collect();
    let mut out = Vec::with_capacity(n);
    while !left.is_empty() {
        let next = ready.pop_first().unwrap_or_else(|| in_cycle(edges, &left));
        if !left.remove(&next) {
            continue;
        }
        out.push(next);
        for u in users.get(&next).into_iter().flatten() {
            waiting[*u] = waiting[*u].saturating_sub(1);
            if waiting[*u] == 0 && left.contains(u) {
                ready.insert(*u);
            }
        }
    }
    out
}

/// An item of a dependency cycle: follow what the first one left waits for.
fn in_cycle(edges: &[(usize, usize)], left: &BTreeSet<usize>) -> usize {
    let mut at = *left.first().expect("not empty");
    let mut seen = BTreeSet::new();
    while seen.insert(at) {
        match edges.iter().find(|(item, on)| *item == at && *on != at && left.contains(on)) {
            Some((_, on)) => at = *on,
            None => break,
        }
    }
    at
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orders_dependencies_and_survives_cycles() {
        assert_eq!(dependency_order(4, &[(0, 2), (2, 3)]), [1, 3, 2, 0]);
        assert_eq!(dependency_order(3, &[(0, 1), (1, 0), (2, 0)]), [0, 1, 2]);
        // What only waits for a cycle still comes after it.
        assert_eq!(dependency_order(3, &[(0, 1), (1, 2), (2, 1)]), [1, 0, 2]);
    }
}
