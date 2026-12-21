//! Row-level comparison of one table between two databases.
//!
//! Rows are matched by primary key (or the first unique key whose columns
//! are all `NOT NULL`). The *target* rows are loaded into a map of
//! `key -> row hash`; the *source* rows are then streamed and compared, so
//! memory is proportional to the target table's key size, not its width.
//!
//! The statements make the **target** equal to the **source**.

use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};

use mysql_async::prelude::*;
use serde::{Deserialize, Serialize};

use crate::db::meta::{self, ColumnInfo};
use crate::db::value::{Cell, ColumnMeta};
use crate::db::{CancelToken, Session};
use crate::sql::{qualified, quote_ident};
use crate::{Error, Result};

const KEY_SEP: char = '\u{1f}';

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataCompareOptions {
    /// Columns that identify a row. Default: the primary key of the source.
    pub key_columns: Option<Vec<String>>,
    /// Columns to compare. Default: all columns present on both sides
    /// (generated columns are never compared).
    pub columns: Option<Vec<String>>,
    /// Maximum number of generated statements kept in memory. Counts stay
    /// exact; `DataDiff::truncated` tells when statements were dropped.
    pub max_statements: usize,
}

impl Default for DataCompareOptions {
    fn default() -> Self {
        Self {
            key_columns: None,
            columns: None,
            max_statements: 100_000,
        }
    }
}

/// Kind of a generated statement. Declared in apply order: deletes first
/// (frees unique values), then updates, then inserts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum DataOp {
    Delete,
    Update,
    Insert,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataStatement {
    pub op: DataOp,
    pub sql: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataDiff {
    pub target_db: String,
    pub table: String,
    pub key_columns: Vec<String>,
    /// Columns that were compared.
    pub columns: Vec<String>,
    /// Columns present on only one side (not compared).
    pub skipped_columns: Vec<String>,
    pub source_rows: u64,
    pub target_rows: u64,
    /// Rows only in the source (to insert).
    pub inserts: u64,
    /// Rows in both with different values (to update).
    pub updates: u64,
    /// Rows only in the target (to delete).
    pub deletes: u64,
    pub same: u64,
    pub statements: Vec<DataStatement>,
    pub truncated: bool,
}

impl DataDiff {
    pub fn is_identical(&self) -> bool {
        self.inserts == 0 && self.updates == 0 && self.deletes == 0
    }

    /// The statements as a script (deletes, updates, inserts).
    pub fn script(&self) -> String {
        let mut stmts: Vec<&DataStatement> = self.statements.iter().collect();
        stmts.sort_by_key(|s| s.op);
        let mut out = format!("-- Data synchronisation for {}\n", qualified(&self.target_db, &self.table));
        if self.truncated {
            out.push_str("-- WARNING: statement list truncated\n");
        }
        for s in stmts {
            out.push_str(&s.sql);
            out.push_str(";\n");
        }
        out
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DataApplyOptions {
    /// Run everything in one transaction and roll back on the first error.
    pub transaction: bool,
    pub include_deletes: bool,
    pub stop_on_error: bool,
}

impl Default for DataApplyOptions {
    fn default() -> Self {
        Self {
            transaction: true,
            include_deletes: true,
            stop_on_error: true,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataApplyReport {
    pub inserted: u64,
    pub updated: u64,
    pub deleted: u64,
    /// `(statement, error)`
    pub failures: Vec<(String, String)>,
    pub rolled_back: bool,
    pub cancelled: bool,
}

fn hash_row(cells: &[Cell]) -> u64 {
    let mut h = DefaultHasher::new();
    for c in cells {
        match c {
            Cell::Null => 0u8.hash(&mut h),
            Cell::Text(s) => {
                1u8.hash(&mut h);
                s.as_bytes().hash(&mut h);
            }
            Cell::Bytes(b) => {
                1u8.hash(&mut h);
                b.hash(&mut h);
            }
            Cell::Int(i) => {
                1u8.hash(&mut h);
                i.to_string().as_bytes().hash(&mut h);
            }
            Cell::UInt(i) => {
                1u8.hash(&mut h);
                i.to_string().as_bytes().hash(&mut h);
            }
            Cell::Double(d) => {
                1u8.hash(&mut h);
                d.to_string().as_bytes().hash(&mut h);
            }
        }
    }
    h.finish()
}

fn key_condition(keys: &[String], literals: &[&str]) -> String {
    keys.iter()
        .zip(literals)
        .map(|(k, l)| format!("{} = {l}", quote_ident(k)))
        .collect::<Vec<_>>()
        .join(" AND ")
}

fn usable(c: &ColumnInfo) -> bool {
    !c.is_generated()
}

/// Compare `table` of `src_db` (on `src`) with `dst_db` (on `dst`).
pub async fn compare_table(
    src: &Session,
    src_db: &str,
    dst: &Session,
    dst_db: &str,
    table: &str,
    opts: &DataCompareOptions,
    cancel: &CancelToken,
) -> Result<DataDiff> {
    let mut sconn = src.dedicated().await?;
    let mut dconn = dst.dedicated().await?;
    let scols = meta::columns(&mut sconn, src_db, table).await?;
    if scols.is_empty() {
        return Err(Error::invalid(format!("Table {src_db}.{table} does not exist")));
    }
    let dcols = meta::columns(&mut dconn, dst_db, table).await?;
    if dcols.is_empty() {
        return Err(Error::invalid(format!("Table {dst_db}.{table} does not exist in the target")));
    }
    let keys = match &opts.key_columns {
        Some(k) if !k.is_empty() => k.clone(),
        _ => meta::primary_key(&mut sconn, src_db, table).await?,
    };
    if keys.is_empty() {
        return Err(Error::invalid(format!(
            "Table `{table}` has no primary key or NOT NULL unique key, so its rows cannot be matched. \
             Choose key columns manually or add a primary key."
        )));
    }

    let mut columns: Vec<String> = Vec::new();
    let mut skipped = Vec::new();
    for c in scols.iter().filter(|c| usable(c)) {
        let in_target = dcols.iter().any(|d| d.name == c.name && usable(d));
        let wanted = opts.columns.as_ref().map(|w| w.contains(&c.name)).unwrap_or(true) || keys.contains(&c.name);
        if !in_target {
            skipped.push(c.name.clone());
        } else if wanted {
            columns.push(c.name.clone());
        }
    }
    for d in dcols.iter().filter(|d| usable(d)) {
        if !scols.iter().any(|c| c.name == d.name) {
            skipped.push(d.name.clone());
        }
    }
    for k in &keys {
        if !columns.contains(k) {
            return Err(Error::invalid(format!(
                "Key column '{k}' does not exist on both sides of the comparison"
            )));
        }
    }
    let key_idx: Vec<usize> = keys
        .iter()
        .map(|k| columns.iter().position(|c| c == k).unwrap())
        .collect();
    let value_idx: Vec<usize> = (0..columns.len()).filter(|i| !key_idx.contains(i)).collect();
    let col_list = columns.iter().map(|c| quote_ident(c)).collect::<Vec<_>>().join(", ");

    let mut diff = DataDiff {
        target_db: dst_db.to_string(),
        table: table.to_string(),
        key_columns: keys.clone(),
        columns: columns.clone(),
        skipped_columns: skipped,
        ..Default::default()
    };

    // 1. target: key -> row hash
    let mut target: HashMap<String, u64> = HashMap::new();
    {
        let mut res = dconn
            .query_iter(format!("SELECT {col_list} FROM {}", qualified(dst_db, table)))
            .await?;
        let metas: Vec<ColumnMeta> = res
            .columns()
            .map(|c| c.iter().map(ColumnMeta::from_column).collect())
            .unwrap_or_default();
        let mut n = 0u64;
        while let Some(row) = res.next().await? {
            n += 1;
            if n % 2048 == 0 && cancel.is_cancelled() {
                return Err(Error::Cancelled);
            }
            let cells: Vec<Cell> = row
                .unwrap()
                .into_iter()
                .zip(&metas)
                .map(|(v, m)| Cell::from_value(v, m.binary))
                .collect();
            let key = key_idx
                .iter()
                .map(|&i| cells[i].to_sql_literal(metas[i].numeric))
                .collect::<Vec<_>>()
                .join(&KEY_SEP.to_string());
            target.insert(key, hash_row(&cells));
        }
        diff.target_rows = n;
    }

    // 2. source: stream and compare
    let qtable = qualified(dst_db, table);
    let insert_head = format!("INSERT INTO {qtable} ({col_list}) VALUES ");
    {
        let mut res = sconn
            .query_iter(format!("SELECT {col_list} FROM {}", qualified(src_db, table)))
            .await?;
        let metas: Vec<ColumnMeta> = res
            .columns()
            .map(|c| c.iter().map(ColumnMeta::from_column).collect())
            .unwrap_or_default();
        let mut n = 0u64;
        while let Some(row) = res.next().await? {
            n += 1;
            if n % 2048 == 0 && cancel.is_cancelled() {
                return Err(Error::Cancelled);
            }
            let cells: Vec<Cell> = row
                .unwrap()
                .into_iter()
                .zip(&metas)
                .map(|(v, m)| Cell::from_value(v, m.binary))
                .collect();
            let lits: Vec<String> = cells
                .iter()
                .zip(&metas)
                .map(|(c, m)| c.to_sql_literal(m.numeric))
                .collect();
            let key = key_idx.iter().map(|&i| lits[i].as_str()).collect::<Vec<_>>().join(&KEY_SEP.to_string());
            match target.remove(&key) {
                None => {
                    diff.inserts += 1;
                    push(&mut diff, opts, DataOp::Insert, || format!("{insert_head}({})", lits.join(", ")));
                }
                Some(h) if h == hash_row(&cells) => diff.same += 1,
                Some(_) => {
                    diff.updates += 1;
                    push(&mut diff, opts, DataOp::Update, || {
                        let set = value_idx
                            .iter()
                            .map(|&i| format!("{} = {}", quote_ident(&columns[i]), lits[i]))
                            .collect::<Vec<_>>()
                            .join(", ");
                        let key_lits: Vec<&str> = key_idx.iter().map(|&i| lits[i].as_str()).collect();
                        format!("UPDATE {qtable} SET {set} WHERE {}", key_condition(&keys, &key_lits))
                    });
                }
            }
        }
        diff.source_rows = n;
    }

    // 3. what is left in the target only
    let mut leftovers: Vec<String> = target.into_keys().collect();
    leftovers.sort();
    for key in leftovers {
        diff.deletes += 1;
        push(&mut diff, opts, DataOp::Delete, || {
            let lits: Vec<&str> = key.split(KEY_SEP).collect();
            format!("DELETE FROM {qtable} WHERE {}", key_condition(&keys, &lits))
        });
    }
    let _ = sconn.disconnect().await;
    let _ = dconn.disconnect().await;
    Ok(diff)
}

fn push(diff: &mut DataDiff, opts: &DataCompareOptions, op: DataOp, build: impl FnOnce() -> String) {
    if diff.statements.len() < opts.max_statements {
        diff.statements.push(DataStatement { op, sql: build() });
    } else {
        diff.truncated = true;
    }
}

impl DataDiff {
    /// Apply the statements to the target. Refuses a truncated diff because
    /// the target would only be partially synchronised.
    pub async fn apply(&self, target: &Session, opts: DataApplyOptions, cancel: &CancelToken) -> Result<DataApplyReport> {
        if self.truncated {
            return Err(Error::invalid(
                "The comparison produced more statements than were kept; raise the statement limit to apply it",
            ));
        }
        let mut stmts: Vec<&DataStatement> = self
            .statements
            .iter()
            .filter(|s| opts.include_deletes || s.op != DataOp::Delete)
            .collect();
        stmts.sort_by_key(|s| s.op);
        let mut report = DataApplyReport::default();
        let mut conn = target.dedicated().await?;
        conn.query_drop("SET FOREIGN_KEY_CHECKS = 0").await?;
        conn.query_drop("SET UNIQUE_CHECKS = 0").await?;
        if opts.transaction {
            conn.query_drop("START TRANSACTION").await?;
        }
        for s in stmts {
            if cancel.is_cancelled() {
                report.cancelled = true;
                break;
            }
            match conn.query_drop(&s.sql).await {
                Ok(()) => match s.op {
                    DataOp::Insert => report.inserted += 1,
                    DataOp::Update => report.updated += 1,
                    DataOp::Delete => report.deleted += 1,
                },
                Err(e) => {
                    let err = Error::from(e);
                    if err.is_connection_lost() {
                        return Err(err);
                    }
                    report.failures.push((s.sql.clone(), err.to_string()));
                    if opts.stop_on_error || opts.transaction {
                        break;
                    }
                }
            }
        }
        if opts.transaction {
            if report.failures.is_empty() && !report.cancelled {
                conn.query_drop("COMMIT").await?;
            } else {
                conn.query_drop("ROLLBACK").await?;
                report.rolled_back = true;
                report.inserted = 0;
                report.updated = 0;
                report.deleted = 0;
            }
        }
        let _ = conn.query_drop("SET FOREIGN_KEY_CHECKS = 1").await;
        let _ = conn.disconnect().await;
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn row_hash_distinguishes_null_and_empty() {
        assert_ne!(hash_row(&[Cell::Null]), hash_row(&[Cell::Text(String::new())]));
        assert_eq!(hash_row(&[Cell::Text("1".into())]), hash_row(&[Cell::Int(1)]));
        assert_ne!(
            hash_row(&[Cell::Text("a".into()), Cell::Text("bc".into())]),
            hash_row(&[Cell::Text("ab".into()), Cell::Text("c".into())])
        );
    }

    #[test]
    fn key_conditions() {
        let keys = vec!["a".to_string(), "b".to_string()];
        assert_eq!(key_condition(&keys, &["1", "'x'"]), "`a` = 1 AND `b` = 'x'");
    }

    #[test]
    fn script_orders_ops() {
        let d = DataDiff {
            target_db: "d".into(),
            table: "t".into(),
            statements: vec![
                DataStatement { op: DataOp::Insert, sql: "INSERT".into() },
                DataStatement { op: DataOp::Delete, sql: "DELETE".into() },
                DataStatement { op: DataOp::Update, sql: "UPDATE".into() },
            ],
            ..Default::default()
        };
        let s = d.script();
        let (a, b, c) = (s.find("DELETE").unwrap(), s.find("UPDATE").unwrap(), s.find("INSERT").unwrap());
        assert!(a < b && b < c);
    }
}
