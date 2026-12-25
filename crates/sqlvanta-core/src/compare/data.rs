//! Row-level comparison of one table between two databases of the same engine.
//!
//! Rows are matched by primary key (or the first unique key whose columns are
//! all `NOT NULL`). The table is walked in key ranges of
//! [`CompareOptions::chunk_rows`] source rows, so memory stays small. Between
//! two MySQL / MariaDB servers (and between two PostgreSQL servers) the two
//! sides first compare a checksum of each range on the server, and only the
//! ranges that differ are fetched.
//!
//! [`TablePlan`] is the engine; [`compare_table`] is the simple one-way form
//! that keeps every statement in memory.

use std::collections::{HashMap, HashSet};

use mysql_async::prelude::*;
use serde::{Deserialize, Serialize};

use super::sync::transaction_sql;
use crate::db::meta::ColumnInfo;
use crate::db::value::{looks_numeric, Cell};
use crate::db::{CancelToken, ExecOptions, ResultSet, Session};
use crate::engine::oracle::script::{terminated, Lobs};
use crate::engine::{Connection, Dialect, Session as AnySession};
use crate::sql::ident::hex_literal;
use crate::{Error, Result};

const KEY_SEP: char = '\u{1f}';
/// Rows per generated multi-row statement (SQL Server allows 1000).
const MAX_BATCH_ROWS: usize = 500;

/// Run one statement and return its first result set.
pub async fn fetch(conn: &mut Connection, sql: &str) -> Result<ResultSet> {
    let opts = ExecOptions { row_limit: 0, ..Default::default() };
    let out = conn.execute_script(sql, &opts, &CancelToken::new(), |_, _| {}).await;
    match out.into_iter().next() {
        Some(o) => match o.error {
            Some(e) => Err(Error::invalid(e)),
            None => Ok(o.result_sets.into_iter().next().unwrap_or_default()),
        },
        None => Ok(ResultSet::default()),
    }
}

/// Run one statement; returns the number of affected rows.
pub async fn exec(conn: &mut Connection, sql: &str) -> Result<u64> {
    let opts = ExecOptions { row_limit: 0, ..Default::default() };
    // SQL Server batches and MySQL scripts may hold several statements.
    let out = conn.execute_script(sql, &opts, &CancelToken::new(), |_, _| {}).await;
    let mut n = 0;
    for o in out {
        if let Some(e) = o.error {
            return Err(Error::invalid(e));
        }
        n += o.affected_rows;
    }
    Ok(n)
}

/// SQL literal of a value in a dialect. `numeric` writes number-like text unquoted.
pub fn literal(dialect: Dialect, cell: &Cell, numeric: bool) -> String {
    match dialect {
        Dialect::MySql => cell.to_sql_literal(numeric),
        Dialect::Oracle => dialect.literal(cell, numeric),
        _ => match cell {
            Cell::Null => "NULL".into(),
            Cell::Int(i) => i.to_string(),
            Cell::UInt(u) => u.to_string(),
            Cell::Double(d) if d.is_finite() => d.to_string(),
            Cell::Double(_) => "NULL".into(),
            Cell::Text(t) if numeric && looks_numeric(t) => t.clone(),
            Cell::Text(t) => dialect.text_literal(t),
            Cell::Bytes(b) => match dialect {
                Dialect::SqlServer => {
                    let h: String = b.iter().map(|x| format!("{x:02X}")).collect();
                    format!("0x{h}")
                }
                Dialect::Postgres => {
                    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
                    format!("{}::bytea", dialect.quote_literal(&format!("\\x{h}")))
                }
                _ => hex_literal(b),
            },
            Cell::Expr(e) => e.text(),
        },
    }
}

/// How one table is compared and copied.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TableSpec {
    pub table: String,
    /// Columns that identify a row. Empty = the primary key of the source.
    pub key_columns: Vec<String>,
    /// Columns that decide whether two rows differ. Empty = all.
    pub compare_columns: Vec<String>,
    /// Columns written to the other side. Empty = all.
    pub copy_columns: Vec<String>,
    /// Condition on the rows to copy. With one, nothing is deleted.
    pub where_clause: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Source,
    Target,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowState {
    OnlySource,
    OnlyTarget,
    Different,
    Same,
}

/// One key on both sides. `source` / `target` hold [`TablePlan::columns`].
#[derive(Debug, Clone, PartialEq)]
pub struct RowDiff {
    pub key: String,
    pub state: RowState,
    pub source: Option<Vec<Cell>>,
    pub target: Option<Vec<Cell>>,
}

/// A key range `(after, upto]` of literal key values; `None` is open.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Range {
    pub after: Option<Vec<String>>,
    pub upto: Option<Vec<String>>,
}

#[derive(Debug, Default)]
pub struct Chunk {
    pub source_rows: u64,
    pub target_rows: u64,
    pub same: u64,
    /// Rows that differ, and the identical ones if they were asked for.
    pub rows: Vec<RowDiff>,
}

/// Everything known about one table on both sides.
#[derive(Debug, Clone)]
pub struct TablePlan {
    pub table: String,
    pub source_db: String,
    pub target_db: String,
    pub dialect: Dialect,
    /// Columns read from both sides, in source table order.
    pub columns: Vec<String>,
    /// Columns present on only one side.
    pub skipped: Vec<String>,
    /// Indices into `columns`.
    pub key: Vec<usize>,
    pub compare: Vec<usize>,
    pub copy: Vec<usize>,
    numeric: Vec<bool>,
    json: Vec<bool>,
    pub where_clause: String,
    /// The keys cannot be NULL, so the table can be walked in ranges.
    chunkable: bool,
    /// The target has an identity column among `copy` (SQL Server).
    identity: bool,
    /// PostgreSQL "GENERATED ALWAYS AS IDENTITY" is being written.
    overriding: bool,
}

fn usable(c: &ColumnInfo) -> bool {
    !c.is_generated()
}

fn is_numeric_type(t: &str) -> bool {
    let t = t.to_ascii_lowercase();
    ["int", "integer", "tinyint", "smallint", "mediumint", "bigint", "decimal", "numeric", "float", "double", "real", "year"]
        .iter()
        .any(|p| t == *p || t.starts_with(&format!("{p}(")) || t.starts_with(&format!("{p} ")))
        || t == "double precision"
}

impl TablePlan {
    pub async fn load(
        source: &mut Connection,
        source_db: &str,
        target: &mut Connection,
        target_db: &str,
        spec: &TableSpec,
    ) -> Result<TablePlan> {
        let dialect = source.dialect();
        if dialect != target.dialect() {
            return Err(Error::invalid("Source and target must be the same kind of server"));
        }
        let table = spec.table.as_str();
        let scols = source.columns(source_db, table).await?;
        if scols.is_empty() {
            return Err(Error::invalid(format!("Table {source_db}.{table} does not exist")));
        }
        let tcols = target.columns(target_db, table).await?;
        if tcols.is_empty() {
            return Err(Error::invalid(format!("Table {target_db}.{table} does not exist in the target")));
        }
        let keys = match spec.key_columns.is_empty() {
            false => spec.key_columns.clone(),
            true => source.primary_key(source_db, table).await?,
        };
        if keys.is_empty() {
            return Err(Error::invalid(format!(
                "Table `{table}` has no primary key or NOT NULL unique key, so its rows cannot be matched. \
                 Choose key columns manually or add a primary key."
            )));
        }
        let wanted = |list: &[String], name: &str| list.is_empty() || list.iter().any(|w| w == name);
        let mut columns = Vec::new();
        let mut skipped = Vec::new();
        let (mut compare, mut copy, mut numeric, mut json) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let (mut identity, mut overriding) = (false, false);
        for c in scols.iter().filter(|c| usable(c)) {
            let Some(t) = tcols.iter().find(|d| d.name == c.name && usable(d)) else {
                skipped.push(c.name.clone());
                continue;
            };
            let is_key = keys.contains(&c.name);
            let (cmp, cpy) = (is_key || wanted(&spec.compare_columns, &c.name), is_key || wanted(&spec.copy_columns, &c.name));
            if !cmp && !cpy {
                continue;
            }
            let i = columns.len();
            columns.push(c.name.clone());
            numeric.push(is_numeric_type(&c.data_type));
            json.push(c.data_type.eq_ignore_ascii_case("json") || c.data_type.eq_ignore_ascii_case("jsonb"));
            if cmp {
                compare.push(i);
            }
            if cpy {
                copy.push(i);
                let extra = t.extra.to_ascii_lowercase();
                identity |= dialect == Dialect::SqlServer && extra.contains("auto_increment");
                overriding |= extra.contains("identity always");
            }
        }
        for d in tcols.iter().filter(|d| usable(d)) {
            if !scols.iter().any(|c| c.name == d.name) {
                skipped.push(d.name.clone());
            }
        }
        let mut key = Vec::new();
        for k in &keys {
            match columns.iter().position(|c| c == k) {
                Some(i) => key.push(i),
                None => return Err(Error::invalid(format!("Key column '{k}' does not exist on both sides of the comparison"))),
            }
        }
        let chunkable = keys.iter().all(|k| scols.iter().any(|c| &c.name == k && !c.nullable));
        Ok(TablePlan {
            table: table.to_string(),
            source_db: source_db.to_string(),
            target_db: target_db.to_string(),
            dialect,
            columns,
            skipped,
            key,
            compare,
            copy,
            numeric,
            json,
            where_clause: spec.where_clause.trim().to_string(),
            chunkable,
            identity,
            overriding,
        })
    }

    pub fn key_names(&self) -> Vec<String> {
        self.key.iter().map(|&i| self.columns[i].clone()).collect()
    }

    pub fn name(&self, side: Side) -> String {
        match side {
            Side::Source => self.dialect.qualified(&self.source_db, &self.table),
            Side::Target => self.dialect.qualified(&self.target_db, &self.table),
        }
    }

    fn quoted(&self, i: usize) -> String {
        self.dialect.quote_ident(&self.columns[i])
    }

    fn column_list(&self, which: &[usize]) -> String {
        which.iter().map(|&i| self.quoted(i)).collect::<Vec<_>>().join(", ")
    }

    fn lit(&self, i: usize, cell: &Cell) -> String {
        literal(self.dialect, cell, self.numeric[i])
    }

    fn key_literals(&self, row: &[Cell]) -> Vec<String> {
        self.key.iter().map(|&i| self.lit(i, &row[i])).collect()
    }

    fn key_of(&self, row: &[Cell]) -> String {
        self.key_literals(row).join(&KEY_SEP.to_string())
    }

    /// `key > values` or `key <= values`, compared column by column.
    fn key_compare(&self, values: &[String], greater: bool) -> String {
        let mut parts = Vec::new();
        for n in 0..self.key.len() {
            let mut cond: Vec<String> = (0..n).map(|j| format!("{} = {}", self.quoted(self.key[j]), values[j])).collect();
            let op = match (greater, n + 1 == self.key.len()) {
                (true, _) => ">",
                (false, true) => "<=",
                (false, false) => "<",
            };
            cond.push(format!("{} {op} {}", self.quoted(self.key[n]), values[n]));
            parts.push(cond.join(" AND "));
        }
        format!("(({}))", parts.join(") OR ("))
    }

    /// `WHERE` clause of a range, optionally with the table's condition.
    fn where_of(&self, range: &Range, filtered: bool) -> String {
        let mut conds = Vec::new();
        if filtered && !self.where_clause.is_empty() {
            // On its own lines so that a trailing comment cannot swallow the rest.
            conds.push(format!("(\n{}\n)", self.where_clause));
        }
        if let Some(a) = &range.after {
            conds.push(self.key_compare(a, true));
        }
        if let Some(u) = &range.upto {
            conds.push(self.key_compare(u, false));
        }
        if conds.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", conds.join(" AND "))
        }
    }

    /// Condition matching one row by its key.
    fn key_condition(&self, row: &[Cell]) -> String {
        self.key
            .iter()
            .map(|&i| match &row[i] {
                Cell::Null => format!("{} IS NULL", self.quoted(i)),
                c => format!("{} = {}", self.quoted(i), self.lit(i, c)),
            })
            .collect::<Vec<_>>()
            .join(" AND ")
    }

    fn any_key(&self, rows: &[&Vec<Cell>]) -> String {
        if self.key.len() == 1 && rows.iter().all(|r| !r[self.key[0]].is_null()) {
            let i = self.key[0];
            let list: Vec<String> = rows.iter().map(|r| self.lit(i, &r[i])).collect();
            format!("{} IN ({})", self.quoted(i), list.join(", "))
        } else {
            rows.iter().map(|r| format!("({})", self.key_condition(r))).collect::<Vec<_>>().join(" OR ")
        }
    }

    async fn rows(&self, conn: &mut Connection, side: Side, condition: &str) -> Result<Vec<Vec<Cell>>> {
        let all: Vec<usize> = (0..self.columns.len()).collect();
        let sql = format!("SELECT {} FROM {}{condition}", self.column_list(&all), self.name(side));
        let mut rows = fetch(conn, &sql).await?.rows;
        for r in &mut rows {
            for (c, json) in r.iter_mut().zip(&self.json) {
                // MySQL sends JSON as binary; it must be written back as text.
                if let (true, Cell::Bytes(b)) = (*json, &*c) {
                    if let Ok(s) = std::str::from_utf8(b) {
                        *c = Cell::Text(s.to_string());
                    }
                }
            }
        }
        Ok(rows)
    }

    /// The last key of the range of up to `chunk_rows` source rows that starts
    /// after `after`; `None` when the rest of the table fits in one range.
    pub async fn next_bound(&self, source: &mut Connection, after: &Option<Vec<String>>, chunk_rows: usize) -> Result<Option<Vec<String>>> {
        if !self.chunkable || chunk_rows == 0 {
            return Ok(None);
        }
        let range = Range { after: after.clone(), upto: None };
        let keys = self.column_list(&self.key);
        let page = match self.dialect {
            Dialect::SqlServer | Dialect::Oracle => format!("OFFSET {} ROWS FETCH NEXT 1 ROWS ONLY", chunk_rows - 1),
            _ => format!("LIMIT 1 OFFSET {}", chunk_rows - 1),
        };
        let sql = format!("SELECT {keys} FROM {}{} ORDER BY {keys} {page}", self.name(Side::Source), self.where_of(&range, true));
        let rows = fetch(source, &sql).await?.rows;
        Ok(rows.first().map(|r| r.iter().zip(&self.key).map(|(c, &i)| self.lit(i, c)).collect()))
    }

    fn checksum_sql(&self, side: Side, range: &Range) -> Option<String> {
        // Only the compared columns, keys included.
        let cols: Vec<String> = self.compare.iter().map(|&i| self.quoted(i)).collect();
        let expr = match self.dialect {
            Dialect::MySql => {
                let each = cols.iter().map(|c| format!("IFNULL(MD5({c}),'N')")).collect::<Vec<_>>().join(", ");
                format!("COALESCE(BIT_XOR(CAST(CONV(SUBSTRING(MD5(CONCAT({each})),1,16),16,10) AS UNSIGNED)),0)")
            }
            Dialect::Postgres => {
                format!("COALESCE(SUM(('x' || SUBSTR(MD5(ROW({})::text),1,15))::bit(60)::bigint),0)::text", cols.join(", "))
            }
            _ => return None,
        };
        Some(format!("SELECT COUNT(*), {expr} FROM {}{}", self.name(side), self.where_of(range, true)))
    }

    async fn checksum(&self, conn: &mut Connection, side: Side, range: &Range) -> Result<Option<(String, String)>> {
        let Some(sql) = self.checksum_sql(side, range) else { return Ok(None) };
        let rs = fetch(conn, &sql).await?;
        Ok(rs.rows.first().map(|r| (r[0].display(), r[1].display())))
    }

    fn differs(&self, a: &[Cell], b: &[Cell]) -> bool {
        self.compare.iter().any(|&i| a[i].is_null() != b[i].is_null() || a[i].as_text() != b[i].as_text())
    }

    /// Look rows up by key on one side, keyed by exact and by folded key text
    /// (the server may consider keys equal that differ in case or padding).
    async fn lookup(&self, conn: &mut Connection, side: Side, rows: &[&Vec<Cell>]) -> Result<HashMap<String, Vec<Cell>>> {
        let mut found = HashMap::new();
        for part in rows.chunks(MAX_BATCH_ROWS) {
            for r in self.rows(conn, side, &format!(" WHERE {}", self.any_key(part))).await? {
                found.insert(self.key_of(&r), r);
            }
        }
        Ok(found)
    }

    /// Compare one range. With `checksums`, a range whose checksums agree is
    /// counted and not fetched. `keep_same` also returns identical rows.
    /// `both_ways` = rows only in the target are wanted even with a condition.
    pub async fn chunk(
        &self,
        source: &mut Connection,
        target: &mut Connection,
        range: &Range,
        checksums: bool,
        keep_same: bool,
    ) -> Result<Chunk> {
        let mut out = Chunk::default();
        if checksums && !keep_same {
            let a = self.checksum(source, Side::Source, range).await?;
            if let Some(a) = a {
                if self.checksum(target, Side::Target, range).await?.as_ref() == Some(&a) {
                    out.source_rows = a.0.parse().unwrap_or(0);
                    out.target_rows = out.source_rows;
                    out.same = out.source_rows;
                    return Ok(out);
                }
            }
        }
        let srows = self.rows(source, Side::Source, &self.where_of(range, true)).await?;
        let trows = self.rows(target, Side::Target, &self.where_of(range, false)).await?;
        (out.source_rows, out.target_rows) = (srows.len() as u64, trows.len() as u64);
        let order: Vec<String> = trows.iter().map(|r| self.key_of(r)).collect();
        let mut tmap: HashMap<String, Vec<Cell>> = order.iter().cloned().zip(trows).collect();

        let mut pairs: Vec<(String, Vec<Cell>, Option<Vec<Cell>>)> = Vec::with_capacity(srows.len());
        for s in srows {
            let key = self.key_of(&s);
            let t = tmap.remove(&key);
            pairs.push((key, s, t));
        }
        // Source keys outside the target's range (different collation).
        let missing: Vec<&Vec<Cell>> = pairs.iter().filter(|p| p.2.is_none()).map(|p| &p.1).collect();
        if !missing.is_empty() {
            let found = self.lookup(target, Side::Target, &missing).await?;
            if !found.is_empty() {
                let folded: HashMap<String, &Vec<Cell>> = found.iter().map(|(k, v)| (fold(k), v)).collect();
                for p in pairs.iter_mut().filter(|p| p.2.is_none()) {
                    if let Some(t) = found.get(&p.0).or_else(|| folded.get(&fold(&p.0)).copied()) {
                        tmap.remove(&self.key_of(t));
                        p.2 = Some(t.clone());
                    }
                }
            }
        }
        for (key, s, t) in pairs {
            let state = match &t {
                None => RowState::OnlySource,
                Some(t) if self.differs(&s, t) => RowState::Different,
                Some(_) => RowState::Same,
            };
            if state == RowState::Same {
                out.same += 1;
                if !keep_same {
                    continue;
                }
            }
            out.rows.push(RowDiff { key, state, source: Some(s), target: t });
        }
        // Target rows whose key the source does not have at all.
        let extra: Vec<(&String, &Vec<Cell>)> = order.iter().filter_map(|k| tmap.get_key_value(k)).collect();
        if !extra.is_empty() {
            let rows: Vec<&Vec<Cell>> = extra.iter().map(|e| e.1).collect();
            let found = self.lookup(source, Side::Source, &rows).await?;
            let folded: HashSet<String> = found.keys().map(|k| fold(k)).collect();
            for (key, t) in extra {
                if !found.contains_key(key) && !folded.contains(&fold(key)) {
                    out.rows.push(RowDiff { key: key.clone(), state: RowState::OnlyTarget, source: None, target: Some(t.clone()) });
                }
            }
        }
        Ok(out)
    }

    // ------------------------------------------------------------ statements

    /// Multi-row `INSERT`s of at most `max_bytes` each (a single larger row
    /// still goes alone). Returns each statement with its row count.
    pub fn inserts(&self, side: Side, rows: &[&Vec<Cell>], max_bytes: usize) -> Vec<(String, u64)> {
        // Oracle takes one row per VALUES, and large values need a block.
        if self.dialect == Dialect::Oracle {
            let (t, cols) = (self.name(side), self.column_list(&self.copy));
            let one = |r: &&Vec<Cell>| {
                let mut lobs = Lobs::default();
                let v: Vec<String> = self.copy.iter().map(|&i| lobs.literal(&r[i], self.numeric[i])).collect();
                (lobs.wrap(format!("INSERT INTO {t} ({cols}) VALUES ({})", v.join(", "))), 1)
            };
            return rows.iter().map(one).collect();
        }
        let overriding = if self.overriding { " OVERRIDING SYSTEM VALUE" } else { "" };
        let head = format!("INSERT INTO {} ({}){overriding} VALUES ", self.name(side), self.column_list(&self.copy));
        let tuples = rows.iter().map(|r| format!("({})", self.copy.iter().map(|&i| self.lit(i, &r[i])).collect::<Vec<_>>().join(", ")));
        batch(&head, tuples, ", ", "", max_bytes)
            .into_iter()
            .map(|(sql, n)| match self.identity {
                true => {
                    let t = self.name(side);
                    (format!("SET IDENTITY_INSERT {t} ON; {sql}; SET IDENTITY_INSERT {t} OFF"), n)
                }
                false => (sql, n),
            })
            .collect()
    }

    /// `UPDATE` writing the copied non-key columns; `None` if there are none.
    pub fn update(&self, side: Side, row: &[Cell]) -> Option<String> {
        let mut lobs = Lobs::default();
        let set: Vec<String> = self
            .copy
            .iter()
            .filter(|i| !self.key.contains(i))
            .map(|&i| {
                let value = match self.dialect {
                    Dialect::Oracle => lobs.literal(&row[i], self.numeric[i]),
                    _ => self.lit(i, &row[i]),
                };
                format!("{} = {value}", self.quoted(i))
            })
            .collect();
        (!set.is_empty()).then(|| lobs.wrap(format!("UPDATE {} SET {} WHERE {}", self.name(side), set.join(", "), self.key_condition(row))))
    }

    pub fn deletes(&self, side: Side, rows: &[&Vec<Cell>], max_bytes: usize) -> Vec<(String, u64)> {
        let t = self.name(side);
        rows.chunks(MAX_BATCH_ROWS)
            .flat_map(|part| {
                let sql = format!("DELETE FROM {t} WHERE {}", self.any_key(part));
                if sql.len() > max_bytes && part.len() > 1 {
                    part.iter().map(|r| (format!("DELETE FROM {t} WHERE {}", self.key_condition(r)), 1)).collect()
                } else {
                    vec![(sql, part.len() as u64)]
                }
            })
            .collect()
    }
}

/// Join `items` after `head` into statements of bounded size.
pub(crate) fn batch(head: &str, items: impl Iterator<Item = String>, sep: &str, tail: &str, max_bytes: usize) -> Vec<(String, u64)> {
    let mut out = Vec::new();
    let mut sql = String::new();
    let mut n = 0u64;
    for item in items {
        if n > 0 && (n as usize >= MAX_BATCH_ROWS || sql.len() + sep.len() + item.len() + tail.len() > max_bytes) {
            sql.push_str(tail);
            out.push((std::mem::take(&mut sql), n));
            n = 0;
        }
        sql.push_str(if n == 0 { head } else { sep });
        sql.push_str(&item);
        n += 1;
    }
    if n > 0 {
        sql.push_str(tail);
        out.push((sql, n));
    }
    out
}

fn fold(key: &str) -> String {
    key.split(KEY_SEP).map(|k| k.trim_end_matches([' ', '\'']).to_lowercase()).collect::<Vec<_>>().join("\u{1f}")
}

/// Make both sessions format times the same way.
pub async fn prepare(conn: &mut Connection) -> Result<()> {
    match conn.dialect() {
        Dialect::MySql => {
            exec(conn, "SET time_zone = '+00:00'").await?;
        }
        Dialect::Postgres => {
            exec(conn, "SET TIME ZONE 'UTC'").await?;
        }
        Dialect::Oracle => {
            exec(conn, "ALTER SESSION SET TIME_ZONE = '+00:00'").await?;
        }
        _ => {}
    }
    Ok(())
}

// ------------------------------------------------------------ chosen rows

/// Which way one row is synchronised.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    ToTarget,
    ToSource,
}

impl TablePlan {
    /// Statements for rows the user picked, as `(on the target, on the
    /// source)`; deletes first, then updates, then inserts.
    pub fn statements_for<'a>(&self, choices: impl IntoIterator<Item = (&'a RowDiff, Direction)>) -> (Vec<String>, Vec<String>) {
        let mut out: [Vec<(DataOp, String)>; 2] = [Vec::new(), Vec::new()];
        for (row, direction) in choices {
            let (from, to, side, list) = match direction {
                Direction::ToTarget => (&row.source, &row.target, Side::Target, 0),
                Direction::ToSource => (&row.target, &row.source, Side::Source, 1),
            };
            match (from, to) {
                (Some(new), None) => out[list].extend(self.inserts(side, &[new], usize::MAX).into_iter().map(|(s, _)| (DataOp::Insert, s))),
                (Some(new), Some(_)) if row.state == RowState::Different => {
                    out[list].extend(self.update(side, new).map(|s| (DataOp::Update, s)))
                }
                (None, Some(old)) => out[list].extend(self.deletes(side, &[old], usize::MAX).into_iter().map(|(s, _)| (DataOp::Delete, s))),
                _ => {}
            }
        }
        let [t, s] = out.map(|mut v| {
            v.sort_by_key(|x| x.0);
            v.into_iter().map(|x| x.1).collect::<Vec<_>>()
        });
        (t, s)
    }
}

/// Run both statement lists, each in a transaction; any failure undoes both.
pub async fn apply_both(source: &AnySession, target: &AnySession, on_target: &[String], on_source: &[String]) -> Result<()> {
    let mut jobs = Vec::new();
    for (session, statements) in [(target, on_target), (source, on_source)] {
        if statements.is_empty() {
            continue;
        }
        if session.profile().read_only {
            return Err(Error::invalid("The connection is read-only"));
        }
        let mut conn = session.dedicated(0).await?;
        prepare(&mut conn).await?;
        conn.backslash_escapes().await?;
        match conn.dialect() {
            Dialect::MySql => {
                exec(&mut conn, "SET FOREIGN_KEY_CHECKS = 0").await?;
            }
            Dialect::Sqlite => {
                exec(&mut conn, "PRAGMA foreign_keys = OFF").await?;
            }
            _ => {}
        }
        jobs.push((conn, statements));
    }
    let mut outcome = Ok(());
    let mut open = 0;
    'run: for (conn, statements) in &mut jobs {
        let (begin, ..) = transaction_sql(conn.dialect());
        if let Err(e) = exec(conn, begin).await {
            outcome = Err(e);
            break;
        }
        open += 1;
        for s in statements.iter() {
            if let Err(e) = exec(conn, s).await {
                outcome = Err(Error::invalid(format!("{e} -- {}", s.chars().take(200).collect::<String>())));
                break 'run;
            }
        }
    }
    for (conn, _) in jobs.iter_mut().take(open) {
        let (_, commit, rollback) = transaction_sql(conn.dialect());
        let end = exec(conn, if outcome.is_ok() { commit } else { rollback }).await;
        if outcome.is_ok() {
            outcome = end.map(|_| ());
        }
    }
    outcome
}

// ------------------------------------------------------------ simple form

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataCompareOptions {
    /// Columns that identify a row. Default: the primary key of the source.
    pub key_columns: Option<Vec<String>>,
    /// Columns to compare and copy. Default: all columns present on both sides
    /// (generated columns are never compared).
    pub columns: Option<Vec<String>>,
    /// Maximum number of generated statements kept in memory. Counts stay
    /// exact; `DataDiff::truncated` tells when statements were dropped.
    pub max_statements: usize,
}

impl Default for DataCompareOptions {
    fn default() -> Self {
        Self { key_columns: None, columns: None, max_statements: 100_000 }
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
    /// The kind of server, for how the script is written.
    #[serde(default)]
    pub dialect: Dialect,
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
        let table = self.dialect.qualified(&self.target_db, &self.table);
        let mut out = format!(
            "-- Data synchronisation for {}
",
            crate::sql::comment_text(&table)
        );
        if self.truncated {
            out.push_str("-- WARNING: statement list truncated\n");
        }
        out.push_str(&Dialect::MySql.script_setup());
        for s in stmts {
            out.push_str(&terminated(&s.sql));
            out.push('\n');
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
        Self { transaction: true, include_deletes: true, stop_on_error: true }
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

/// Compare `table` of `src_db` (on `src`) with `dst_db` (on `dst`), MySQL / MariaDB.
pub async fn compare_table(
    src: &Session,
    src_db: &str,
    dst: &Session,
    dst_db: &str,
    table: &str,
    opts: &DataCompareOptions,
    cancel: &CancelToken,
) -> Result<DataDiff> {
    let sconn = Connection::MySql(src.dedicated().await?.into());
    let dconn = Connection::MySql(dst.dedicated().await?.into());
    compare_on(sconn, src_db, dconn, dst_db, table, opts, cancel).await
}

/// [`compare_table`] between two servers of the same kind, for every SQL
/// engine.
pub async fn compare_table_any(
    src: &AnySession,
    src_db: &str,
    dst: &AnySession,
    dst_db: &str,
    table: &str,
    opts: &DataCompareOptions,
    cancel: &CancelToken,
) -> Result<DataDiff> {
    compare_on(src.dedicated(0).await?, src_db, dst.dedicated(0).await?, dst_db, table, opts, cancel).await
}

async fn compare_on(
    mut sconn: Connection,
    src_db: &str,
    mut dconn: Connection,
    dst_db: &str,
    table: &str,
    opts: &DataCompareOptions,
    cancel: &CancelToken,
) -> Result<DataDiff> {
    prepare(&mut sconn).await?;
    prepare(&mut dconn).await?;
    sconn.backslash_escapes().await?;
    dconn.backslash_escapes().await?;
    let columns = opts.columns.clone().unwrap_or_default();
    let spec = TableSpec {
        table: table.into(),
        key_columns: opts.key_columns.clone().unwrap_or_default(),
        compare_columns: columns.clone(),
        copy_columns: columns,
        where_clause: String::new(),
    };
    let plan = TablePlan::load(&mut sconn, src_db, &mut dconn, dst_db, &spec).await?;
    let mut diff = DataDiff {
        dialect: plan.dialect,
        target_db: dst_db.to_string(),
        table: table.to_string(),
        key_columns: plan.key_names(),
        columns: plan.columns.clone(),
        skipped_columns: plan.skipped.clone(),
        ..Default::default()
    };
    let mut range = Range::default();
    loop {
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        range.upto = plan.next_bound(&mut sconn, &range.after, 2000).await?;
        let chunk = plan.chunk(&mut sconn, &mut dconn, &range, true, false).await?;
        diff.source_rows += chunk.source_rows;
        diff.target_rows += chunk.target_rows;
        diff.same += chunk.same;
        for r in chunk.rows {
            let (op, sql) = match (r.state, &r.source, &r.target) {
                (RowState::OnlySource, Some(s), _) => {
                    diff.inserts += 1;
                    (DataOp::Insert, plan.inserts(Side::Target, &[s], usize::MAX).pop().map(|x| x.0))
                }
                (RowState::Different, Some(s), _) => {
                    diff.updates += 1;
                    (DataOp::Update, plan.update(Side::Target, s))
                }
                (RowState::OnlyTarget, _, Some(t)) => {
                    diff.deletes += 1;
                    (DataOp::Delete, Some(format!("DELETE FROM {} WHERE {}", plan.name(Side::Target), plan.key_condition(t))))
                }
                _ => continue,
            };
            let Some(sql) = sql else { continue };
            if diff.statements.len() < opts.max_statements {
                diff.statements.push(DataStatement { op, sql });
            } else {
                diff.truncated = true;
            }
        }
        match range.upto.take() {
            Some(bound) => range.after = Some(bound),
            None => break,
        }
    }
    Ok(diff)
}

impl DataDiff {
    /// Apply the statements to the target. Refuses a truncated diff because
    /// the target would only be partially synchronised.
    pub async fn apply(&self, target: &Session, opts: DataApplyOptions, cancel: &CancelToken) -> Result<DataApplyReport> {
        if self.truncated {
            return Err(Error::invalid("The comparison produced more statements than were kept; raise the statement limit to apply it"));
        }
        let mut stmts: Vec<&DataStatement> = self.statements.iter().filter(|s| opts.include_deletes || s.op != DataOp::Delete).collect();
        stmts.sort_by_key(|s| s.op);
        let mut report = DataApplyReport::default();
        let mut conn = target.dedicated().await?;
        conn.query_drop(crate::sql::BACKSLASH_ESCAPES_ON).await?;
        conn.query_drop("SET time_zone = '+00:00'").await?;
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

/// Join single-row `INSERT`s into statements of up to `rows` rows (and about
/// 1 MiB), so that a synchronization sends fewer statements.
pub fn chunk_inserts(statements: Vec<DataStatement>, rows: usize) -> Vec<DataStatement> {
    let rows = rows.max(1);
    if rows == 1 {
        return statements;
    }
    let mut out: Vec<DataStatement> = Vec::with_capacity(statements.len());
    let (mut head, mut count) = (String::new(), 0);
    for s in statements {
        // SQL Server: what switches identity inserts off again stays last.
        let tail = match s.sql.starts_with("SET IDENTITY_INSERT ") {
            true => s.sql.rfind("; SET IDENTITY_INSERT ").map_or(0, |p| s.sql.len() - p),
            false => 0,
        };
        let split = s.sql.find(") VALUES (").map(|p| p + ") VALUES ".len());
        match split {
            Some(at) if s.op == DataOp::Insert => {
                let (h, values) = s.sql[..s.sql.len() - tail].split_at(at);
                match out.last_mut() {
                    Some(last) if last.op == DataOp::Insert && head == h && count < rows && last.sql.len() < 1 << 20 => {
                        last.sql.insert_str(last.sql.len() - tail, &format!(", {values}"));
                        count += 1;
                    }
                    _ => {
                        head = h.to_string();
                        count = 1;
                        out.push(s);
                    }
                }
            }
            _ => out.push(s),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(dialect: Dialect) -> TablePlan {
        TablePlan {
            table: "t".into(),
            source_db: "s".into(),
            target_db: "d".into(),
            dialect,
            columns: vec!["a".into(), "b".into(), "c".into()],
            skipped: Vec::new(),
            key: vec![0, 1],
            compare: vec![0, 1, 2],
            copy: vec![0, 1, 2],
            numeric: vec![true, false, false],
            json: vec![false; 3],
            where_clause: "c > 1 -- note".into(),
            chunkable: true,
            identity: false,
            overriding: false,
        }
    }

    #[test]
    fn ranges_and_keys() {
        let p = plan(Dialect::MySql);
        let r = Range { after: Some(vec!["1".into(), "'x'".into()]), upto: Some(vec!["5".into(), "'y'".into()]) };
        assert_eq!(p.where_of(&r, false), " WHERE ((`a` > 1) OR (`a` = 1 AND `b` > 'x')) AND ((`a` < 5) OR (`a` = 5 AND `b` <= 'y'))");
        assert!(p.where_of(&Range::default(), true).starts_with(" WHERE (\nc > 1 -- note\n)"));
        let row = vec![Cell::Int(1), Cell::Text("o'k".into()), Cell::Null];
        assert_eq!(p.update(Side::Target, &row).unwrap(), "UPDATE `d`.`t` SET `c` = NULL WHERE `a` = 1 AND `b` = 'o''k'");
        assert_eq!(
            plan(Dialect::Sqlite).deletes(Side::Source, &[&row], 1000)[0].0,
            "DELETE FROM \"s\".\"t\" WHERE (\"a\" = 1 AND \"b\" = 'o''k')"
        );
    }

    #[test]
    fn batches_by_size() {
        let p = plan(Dialect::MySql);
        let row = vec![Cell::Int(1), Cell::Text("x".repeat(20)), Cell::Null];
        let rows: Vec<&Vec<Cell>> = (0..10).map(|_| &row).collect();
        let all = p.inserts(Side::Target, &rows, 100_000);
        assert_eq!((all.len(), all[0].1), (1, 10));
        let small = p.inserts(Side::Target, &rows, 120);
        assert!(small.len() > 3 && small.iter().all(|s| s.0.len() <= 120), "{small:?}");
        assert_eq!(small.iter().map(|s| s.1).sum::<u64>(), 10);
        assert_eq!(p.inserts(Side::Target, &rows[..1], 1).len(), 1);
    }

    #[test]
    fn literals_per_dialect() {
        let bytes = Cell::Bytes(vec![0, 255]);
        assert_eq!(literal(Dialect::SqlServer, &bytes, false), "0x00FF");
        assert_eq!(literal(Dialect::Postgres, &bytes, false), "E'\\\\x00ff'::bytea");
        assert_eq!(literal(Dialect::Sqlite, &bytes, false), "X'00FF'");
        assert_eq!(literal(Dialect::SqlServer, &Cell::Text("é'".into()), false), "N'é'''");
        assert_eq!(literal(Dialect::Postgres, &Cell::Text("12".into()), true), "12");
    }

    #[test]
    fn chosen_rows_by_direction() {
        let p = plan(Dialect::MySql);
        let row = |a: i64| vec![Cell::Int(a), Cell::Text("k".into()), Cell::Int(a)];
        let diff = |state, s: Option<Vec<Cell>>, t: Option<Vec<Cell>>| RowDiff { key: String::new(), state, source: s, target: t };
        let only_s = diff(RowState::OnlySource, Some(row(1)), None);
        let only_t = diff(RowState::OnlyTarget, None, Some(row(2)));
        let changed = diff(RowState::Different, Some(row(3)), Some(row(3)));
        let (t, s) = p.statements_for([(&only_s, Direction::ToTarget), (&only_t, Direction::ToTarget), (&changed, Direction::ToSource)]);
        assert!(t[0].starts_with("DELETE FROM `d`.`t`") && t[1].starts_with("INSERT INTO `d`.`t`"), "{t:?}");
        assert!(s[0].starts_with("UPDATE `s`.`t`"), "{s:?}");
        let (t, s) = p.statements_for([(&only_s, Direction::ToSource), (&only_t, Direction::ToSource)]);
        assert!(t.is_empty());
        assert!(s[0].starts_with("DELETE FROM `s`.`t`") && s[1].starts_with("INSERT INTO `s`.`t`"), "{s:?}");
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

    #[test]
    fn inserts_are_chunked() {
        let ins = |v: &str| DataStatement { op: DataOp::Insert, sql: format!("INSERT INTO `d`.`t` (`a`) VALUES ({v})") };
        let upd = DataStatement { op: DataOp::Update, sql: "UPDATE t".into() };
        let out = chunk_inserts(vec![upd.clone(), ins("1"), ins("2"), ins("3")], 2);
        assert_eq!(out.len(), 3);
        assert_eq!(out[1].sql, "INSERT INTO `d`.`t` (`a`) VALUES (1), (2)");
        assert_eq!(out[2].sql, "INSERT INTO `d`.`t` (`a`) VALUES (3)");
        assert_eq!(chunk_inserts(vec![ins("1"), ins("2")], 1).len(), 2);
    }
}
