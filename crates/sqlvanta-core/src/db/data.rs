//! Table data browsing and editing.
//!
//! Filter values and edited cell values are always sent as bound
//! parameters. Updates and deletes are keyed on the primary key (or a
//! NOT NULL unique key); for tables without one, all original column values
//! are matched with the null-safe `<=>` operator and `LIMIT 1`.

use mysql_async::prelude::*;
use mysql_async::{Conn, Params, Value};
use serde::{Deserialize, Serialize};

use super::query::{CancelToken, ResultSet};
use super::value::{Cell, ColumnMeta};
use crate::engine::Dialect;
use crate::sql::{qualified, quote_ident};
use crate::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum FilterOp {
    #[default]
    Contains,
    Equals,
    NotEquals,
    Greater,
    GreaterEq,
    Less,
    LessEq,
    StartsWith,
    EndsWith,
    IsNull,
    IsNotNull,
}

impl FilterOp {
    pub const ALL: [FilterOp; 11] = [
        FilterOp::Contains,
        FilterOp::Equals,
        FilterOp::NotEquals,
        FilterOp::Greater,
        FilterOp::GreaterEq,
        FilterOp::Less,
        FilterOp::LessEq,
        FilterOp::StartsWith,
        FilterOp::EndsWith,
        FilterOp::IsNull,
        FilterOp::IsNotNull,
    ];

    pub fn label(self) -> &'static str {
        match self {
            FilterOp::Contains => "contains",
            FilterOp::Equals => "=",
            FilterOp::NotEquals => "<>",
            FilterOp::Greater => ">",
            FilterOp::GreaterEq => ">=",
            FilterOp::Less => "<",
            FilterOp::LessEq => "<=",
            FilterOp::StartsWith => "starts with",
            FilterOp::EndsWith => "ends with",
            FilterOp::IsNull => "is NULL",
            FilterOp::IsNotNull => "is not NULL",
        }
    }

    pub fn needs_value(self) -> bool {
        !matches!(self, FilterOp::IsNull | FilterOp::IsNotNull)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Filter {
    pub column: String,
    pub op: FilterOp,
    pub value: String,
}

impl Filter {
    /// `column <op> 'value'` in a dialect.
    pub fn condition(&self, d: Dialect) -> String {
        let c = d.quote_ident(&self.column);
        let like = |pattern: String| {
            let escape = match d {
                Dialect::MySql => String::new(),
                _ => format!(" ESCAPE {}", d.quote_literal("\\")),
            };
            if d == Dialect::Oracle {
                return format!("UPPER({c}) LIKE UPPER({}){escape}", d.quote_literal(&pattern));
            }
            let op = if d == Dialect::Postgres { "::text ILIKE" } else { " LIKE" };
            format!("{c}{op} {}{escape}", d.quote_literal(&pattern))
        };
        let v = like_escape(&self.value);
        let cmp = |op: &str| format!("{c} {op} {}", d.quote_literal(&self.value));
        match self.op {
            FilterOp::Contains => like(format!("%{v}%")),
            FilterOp::StartsWith => like(format!("{v}%")),
            FilterOp::EndsWith => like(format!("%{v}")),
            FilterOp::IsNull => format!("{c} IS NULL"),
            FilterOp::IsNotNull => format!("{c} IS NOT NULL"),
            FilterOp::Equals => cmp("="),
            FilterOp::NotEquals => cmp("<>"),
            FilterOp::Greater => cmp(">"),
            FilterOp::GreaterEq => cmp(">="),
            FilterOp::Less => cmp("<"),
            FilterOp::LessEq => cmp("<="),
        }
    }
}

/// Escape `%`, `_` and `\` for LIKE patterns.
fn like_escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '%' | '_' | '\\') {
            o.push('\\');
        }
        o.push(c);
    }
    o
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowseRequest {
    pub db: String,
    pub table: String,
    pub filters: Vec<Filter>,
    /// Conditions of which one has to hold (searching several columns).
    #[serde(default)]
    pub any: Vec<Filter>,
    /// Free-form WHERE condition typed by the user (their own SQL, like a
    /// query in the editor). Combined with `filters` using AND.
    pub raw_where: String,
    /// Sort keys, `(column, descending)`, first key first.
    pub order_by: Vec<(String, bool)>,
    pub offset: u64,
    pub limit: u64,
}

impl BrowseRequest {
    /// The WHERE clause (with leading ` WHERE`) and its parameters.
    pub fn where_clause(&self) -> (String, Vec<Value>) {
        let mut conds = Vec::new();
        let mut params = Vec::new();
        let mut any = Vec::new();
        let all = self.filters.iter().map(|f| (f, false)).chain(self.any.iter().map(|f| (f, true)));
        for (f, or) in all {
            if f.column.is_empty() {
                continue;
            }
            let c = quote_ident(&f.column);
            let cond = match f.op {
                FilterOp::Contains => {
                    params.push(Value::from(format!("%{}%", like_escape(&f.value))));
                    format!("{c} LIKE ?")
                }
                FilterOp::StartsWith => {
                    params.push(Value::from(format!("{}%", like_escape(&f.value))));
                    format!("{c} LIKE ?")
                }
                FilterOp::EndsWith => {
                    params.push(Value::from(format!("%{}", like_escape(&f.value))));
                    format!("{c} LIKE ?")
                }
                FilterOp::IsNull => format!("{c} IS NULL"),
                FilterOp::IsNotNull => format!("{c} IS NOT NULL"),
                op => {
                    params.push(Value::from(f.value.clone()));
                    let sym = match op {
                        FilterOp::Equals => "=",
                        FilterOp::NotEquals => "<>",
                        FilterOp::Greater => ">",
                        FilterOp::GreaterEq => ">=",
                        FilterOp::Less => "<",
                        _ => "<=",
                    };
                    format!("{c} {sym} ?")
                }
            };
            if or {
                any.push(cond);
            } else {
                conds.push(cond);
            }
        }
        if !any.is_empty() {
            conds.push(format!("({})", any.join(" OR ")));
        }
        if !self.raw_where.trim().is_empty() {
            conds.push(format!("({})", self.raw_where.trim()));
        }
        if conds.is_empty() {
            (String::new(), params)
        } else {
            (format!(" WHERE {}", conds.join(" AND ")), params)
        }
    }

    /// ` ORDER BY ...`, or an empty string without sort keys.
    pub fn order_clause(&self, quote: impl Fn(&str) -> String) -> String {
        if self.order_by.is_empty() {
            return String::new();
        }
        let keys: Vec<String> = self.order_by.iter().map(|(c, desc)| format!("{}{}", quote(c), if *desc { " DESC" } else { "" })).collect();
        format!(" ORDER BY {}", keys.join(", "))
    }

    /// The query of this view with literal values, for showing and copying.
    pub fn display_sql(&self, d: Dialect) -> String {
        let mut sql = format!("SELECT * FROM {}", d.qualified(&self.db, &self.table));
        let conds: Vec<String> = self.filters.iter().filter(|f| !f.column.is_empty()).map(|f| f.condition(d)).collect();
        if !conds.is_empty() {
            sql.push_str(&format!(" WHERE {}", conds.join(" AND ")));
        }
        sql.push_str(&self.order_clause(|c| d.quote_ident(c)));
        if self.limit > 0 && d == Dialect::SqlServer {
            if self.order_by.is_empty() {
                sql.push_str(" ORDER BY (SELECT NULL)");
            }
            sql.push_str(&format!(" OFFSET {} ROWS FETCH NEXT {} ROWS ONLY", self.offset, self.limit));
        } else if self.limit > 0 && d == Dialect::Oracle {
            sql.push_str(&format!(" OFFSET {} ROWS FETCH NEXT {} ROWS ONLY", self.offset, self.limit));
        } else if self.limit > 0 {
            sql.push_str(&format!(" LIMIT {}, {}", self.offset, self.limit));
            if d != Dialect::MySql {
                sql.truncate(sql.rfind(" LIMIT ").unwrap_or(sql.len()));
                sql.push_str(&format!(" LIMIT {} OFFSET {}", self.limit, self.offset));
            }
        }
        sql
    }

    pub fn select_sql(&self) -> (String, Vec<Value>) {
        let (w, p) = self.where_clause();
        let mut sql = format!("SELECT * FROM {}{w}", qualified(&self.db, &self.table));
        sql.push_str(&self.order_clause(quote_ident));
        if self.limit > 0 {
            sql.push_str(&format!(" LIMIT {} OFFSET {}", self.limit, self.offset));
        }
        (sql, p)
    }
}

/// One page of table data plus the total row count for the filter.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Page {
    pub result: ResultSet,
    pub total: u64,
    /// Key columns used for editing (empty = whole-row matching).
    pub key_columns: Vec<String>,
}

fn params(v: Vec<Value>) -> Params {
    if v.is_empty() {
        Params::Empty
    } else {
        Params::Positional(v)
    }
}

/// Run a statement with bound parameters and collect one result set.
pub async fn query_with_params(conn: &mut Conn, sql: &str, p: Vec<Value>, row_limit: usize) -> Result<ResultSet> {
    if p.is_empty() {
        let (mut sets, ..) = super::query::run_statement(conn, sql, row_limit, &CancelToken::new()).await?;
        return Ok(sets.pop().unwrap_or_default());
    }
    let mut result = conn.exec_iter(sql, params(p)).await?;
    let cols = result.columns().unwrap_or_else(|| Vec::new().into());
    let metas: Vec<ColumnMeta> = cols.iter().map(ColumnMeta::from_column).collect();
    let binary: Vec<bool> = metas.iter().map(|m| m.binary).collect();
    let mut rs = ResultSet { columns: metas, ..Default::default() };
    while let Some(row) = result.next().await? {
        rs.total_rows += 1;
        if row_limit > 0 && rs.rows.len() >= row_limit {
            rs.truncated = true;
            continue;
        }
        rs.rows.push(row.unwrap().into_iter().zip(binary.iter()).map(|(v, b)| Cell::from_value(v, *b)).collect());
    }
    drop(result);
    Ok(rs)
}

pub async fn browse(conn: &mut Conn, req: &BrowseRequest) -> Result<Page> {
    let key_columns = super::meta::primary_key(conn, &req.db, &req.table).await?;
    let (sql, p) = req.select_sql();
    let result = query_with_params(conn, &sql, p, 0).await?;
    let (w, p) = req.where_clause();
    let count_sql = format!("SELECT COUNT(*) FROM {}{w}", qualified(&req.db, &req.table));
    let total: Option<u64> = if p.is_empty() { conn.query_first(count_sql).await? } else { conn.exec_first(count_sql, params(p)).await? };
    Ok(Page { result, total: total.unwrap_or(0), key_columns })
}

/// A pending change to a table row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum RowChange {
    Insert {
        values: Vec<(String, Cell)>,
    },
    Update {
        /// Original values of the key columns (or of all columns when the
        /// table has no key).
        key: Vec<(String, Cell)>,
        set: Vec<(String, Cell)>,
    },
    Delete {
        key: Vec<(String, Cell)>,
    },
}

/// The same text, byte for byte: the column's collation would also take rows
/// that differ in case, accents or trailing spaces.
fn same_text(column: &str) -> String {
    // The second half is for numbers and dates, which have the charset `binary`.
    format!("(CAST(CONVERT({column} USING utf8mb4) AS BINARY) <=> CAST(? AS BINARY) OR (CHARSET({column}) = 'binary' AND {column} <=> ?))")
}

/// The condition that finds the row of `key`, with its parameters.
fn key_condition(key: &[(String, Cell)], whole_row: bool) -> Result<(String, Vec<(String, Value)>)> {
    if key.is_empty() {
        return Err(Error::invalid("Cannot identify the row: no key values"));
    }
    let mut parts = Vec::new();
    let mut p = Vec::new();
    for (c, v) in key {
        let q = quote_ident(c);
        // A primary key is unique under its collation; a whole row is not.
        if whole_row && matches!(v, Cell::Text(_)) {
            parts.push(same_text(&q));
            p.push((c.clone(), v.to_value()));
        } else {
            // `<=>` is NULL-safe equality and works on both MySQL and MariaDB.
            parts.push(format!("{q} <=> ?"));
        }
        p.push((c.clone(), v.to_value()));
    }
    Ok((parts.join(" AND "), p))
}

/// Refusal when a table without a key cannot tell one row from another.
pub(crate) fn ambiguous_row() -> Error {
    Error::invalid(
        "Cannot tell which row is meant: several rows look alike here but hold different values (for example rounded numbers). \
         Nothing was saved; add a primary key to the table to edit these rows.",
    )
}

/// Whole-row matching may hit several rows. Any one of them will do only if
/// they really are identical.
async fn check_identical(conn: &mut Conn, db: &str, table: &str, key: &[(String, Cell)]) -> Result<()> {
    let (w, p) = key_condition(key, true)?;
    let sql = format!("SELECT * FROM {} WHERE {w}", qualified(db, table));
    // The binary protocol of a prepared statement returns exact values.
    let rows: Vec<mysql_async::Row> = conn.exec(sql, params(p.into_iter().map(|p| p.1).collect())).await?;
    let mut rows = rows.into_iter().map(mysql_async::Row::unwrap);
    if let Some(first) = rows.next() {
        if rows.any(|r| r != first) {
            return Err(ambiguous_row());
        }
    }
    Ok(())
}

/// Build the SQL and parameters of one change. `whole_row` = key holds every
/// column (no primary key), which compares text exactly and adds `LIMIT 1`.
pub fn change_sql(db: &str, table: &str, change: &RowChange, whole_row: bool) -> Result<(String, Vec<Value>)> {
    let t = qualified(db, table);
    let where_of = |key: &[(String, Cell)], p: &mut Vec<Value>| -> Result<String> {
        let (sql, values) = key_condition(key, whole_row)?;
        p.extend(values.into_iter().map(|v| v.1));
        Ok(sql)
    };
    let mut p = Vec::new();
    // A placeholder for a value, or the SQL of an expression.
    let mark = |v: &Cell, p: &mut Vec<Value>| -> Result<String> {
        match v {
            Cell::Expr(e) => e.sql(Dialect::MySql),
            v => {
                p.push(v.to_value());
                Ok("?".into())
            }
        }
    };
    let sql = match change {
        RowChange::Insert { values } => {
            if values.is_empty() {
                format!("INSERT INTO {t} () VALUES ()")
            } else {
                let cols: Vec<String> = values.iter().map(|(c, _)| quote_ident(c)).collect();
                let marks = values.iter().map(|(_, v)| mark(v, &mut p)).collect::<Result<Vec<_>>>()?.join(", ");
                format!("INSERT INTO {t} ({}) VALUES ({marks})", cols.join(", "))
            }
        }
        RowChange::Update { key, set } => {
            if set.is_empty() {
                return Err(Error::invalid("Nothing to update"));
            }
            let assigns = set.iter().map(|(c, v)| Ok(format!("{} = {}", quote_ident(c), mark(v, &mut p)?))).collect::<Result<Vec<_>>>()?;
            let w = where_of(key, &mut p)?;
            format!("UPDATE {t} SET {} WHERE {w}{}", assigns.join(", "), if whole_row { " LIMIT 1" } else { "" })
        }
        RowChange::Delete { key } => {
            let w = where_of(key, &mut p)?;
            format!("DELETE FROM {t} WHERE {w}{}", if whole_row { " LIMIT 1" } else { "" })
        }
    };
    Ok((sql, p))
}

/// Outcome of saving a set of changes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplyReport {
    pub inserted: u64,
    pub updated: u64,
    pub deleted: u64,
    /// Auto-increment ids of inserted rows, in order.
    pub insert_ids: Vec<Option<u64>>,
}

/// Apply changes atomically. If any UPDATE/DELETE does not match exactly
/// one row (the row was changed or deleted by someone else), everything is
/// rolled back.
pub async fn apply_changes(conn: &mut Conn, db: &str, table: &str, changes: &[RowChange], whole_row: bool) -> Result<ApplyReport> {
    conn.query_drop("START TRANSACTION").await?;
    let r = write_changes(conn, db, table, changes, whole_row).await;
    let ended = conn.query_drop(if r.is_ok() { "COMMIT" } else { "ROLLBACK" }).await;
    let report = r?;
    ended?;
    Ok(report)
}

/// [`apply_changes`] inside the transaction the user has open: a savepoint
/// undoes a failed save, and committing stays with the user.
pub async fn apply_changes_nested(conn: &mut Conn, db: &str, table: &str, changes: &[RowChange], whole_row: bool) -> Result<ApplyReport> {
    conn.query_drop("SAVEPOINT sqlvanta_grid").await?;
    let r = write_changes(conn, db, table, changes, whole_row).await;
    let end = if r.is_ok() { "RELEASE SAVEPOINT sqlvanta_grid" } else { "ROLLBACK TO SAVEPOINT sqlvanta_grid" };
    let ended = conn.query_drop(end).await;
    let report = r?;
    ended?;
    Ok(report)
}

async fn write_changes(conn: &mut Conn, db: &str, table: &str, changes: &[RowChange], whole_row: bool) -> Result<ApplyReport> {
    let mut report = ApplyReport::default();
    for ch in changes {
        let (sql, p) = change_sql(db, table, ch, whole_row)?;
        if let (true, RowChange::Update { key, .. } | RowChange::Delete { key }) = (whole_row, ch) {
            check_identical(conn, db, table, key).await?;
        }
        conn.exec_drop(sql, params(p)).await?;
        let n = conn.affected_rows();
        match ch {
            RowChange::Insert { .. } => {
                report.inserted += n;
                report.insert_ids.push(conn.last_insert_id());
            }
            RowChange::Update { .. } | RowChange::Delete { .. } => {
                if n != 1 {
                    return Err(Error::invalid(format!(
                        "A row to {} matched {n} rows instead of 1 — it was probably changed or deleted by someone else. Nothing was saved; reload the data and try again.",
                        if matches!(ch, RowChange::Update { .. }) { "update" } else { "delete" }
                    )));
                }
                if matches!(ch, RowChange::Update { .. }) {
                    report.updated += 1;
                } else {
                    report.deleted += 1;
                }
            }
        }
    }
    Ok(report)
}

/// Generate the script of a set of changes as text, for preview ("Show SQL").
/// Values are inlined as literals for readability; execution never uses this.
pub fn preview_sql(db: &str, table: &str, changes: &[RowChange], whole_row: bool, numeric_cols: &[String]) -> String {
    let mut out = String::new();
    for ch in changes {
        if let Ok((sql, params)) = change_sql(db, table, ch, whole_row) {
            // Expressions are already in the text; they have no parameter.
            let value = |v: &(String, Cell)| !matches!(v.1, Cell::Expr(_));
            // One name per parameter: a key column may take two.
            let keys = |key: &[(String, Cell)]| -> Vec<String> {
                key_condition(key, whole_row).map(|k| k.1.into_iter().map(|p| p.0).collect()).unwrap_or_default()
            };
            let names: Vec<String> = match ch {
                RowChange::Insert { values } => values.iter().filter(|v| value(v)).map(|(c, _)| c.clone()).collect(),
                RowChange::Update { key, set } => set.iter().filter(|v| value(v)).map(|(c, _)| c.clone()).chain(keys(key)).collect(),
                RowChange::Delete { key } => keys(key),
            };
            let mut it = params.into_iter().zip(names);
            let mut s = String::new();
            for part in sql.split('?') {
                s.push_str(part);
                if let Some((v, name)) = it.next() {
                    let cell = Cell::from_value(v, false);
                    s.push_str(&cell.to_sql_literal(numeric_cols.contains(&name)));
                }
            }
            out.push_str(&s);
            out.push_str(";\n");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn where_clause_binds_values() {
        let req = BrowseRequest {
            db: "d".into(),
            table: "t".into(),
            filters: vec![
                Filter { column: "name".into(), op: FilterOp::Contains, value: "50%_off'".into() },
                Filter { column: "age".into(), op: FilterOp::GreaterEq, value: "18".into() },
                Filter { column: "deleted_at".into(), op: FilterOp::IsNull, value: String::new() },
            ],
            order_by: vec![("id".into(), true)],
            limit: 100,
            offset: 200,
            ..Default::default()
        };
        let (sql, p) = req.select_sql();
        assert_eq!(
            sql,
            "SELECT * FROM `d`.`t` WHERE `name` LIKE ? AND `age` >= ? AND `deleted_at` IS NULL ORDER BY `id` DESC LIMIT 100 OFFSET 200"
        );
        assert_eq!(p[0], Value::from("%50\\%\\_off'%"));
        assert_eq!(p[1], Value::from("18"));
    }

    #[test]
    fn change_statements() {
        let (sql, p) = change_sql(
            "d",
            "t",
            &RowChange::Update {
                key: vec![("id".into(), Cell::Int(5))],
                set: vec![("name".into(), Cell::Text("x".into())), ("n".into(), Cell::Null)],
            },
            false,
        )
        .unwrap();
        assert_eq!(sql, "UPDATE `d`.`t` SET `name` = ?, `n` = ? WHERE `id` <=> ?");
        assert_eq!(p.len(), 3);

        let (sql, _) = change_sql("d", "t", &RowChange::Delete { key: vec![("a".into(), Cell::Null)] }, true).unwrap();
        assert_eq!(sql, "DELETE FROM `d`.`t` WHERE `a` <=> ? LIMIT 1");

        let (sql, p) = change_sql(
            "d",
            "t",
            &RowChange::Insert { values: vec![("a".into(), Cell::Text("1".into())), ("b`".into(), Cell::Null)] },
            false,
        )
        .unwrap();
        assert_eq!(sql, "INSERT INTO `d`.`t` (`a`, `b```) VALUES (?, ?)");
        assert_eq!(p[1], Value::NULL);

        assert!(change_sql("d", "t", &RowChange::Delete { key: vec![] }, false).is_err());
    }

    #[test]
    fn preview() {
        let s = preview_sql(
            "d",
            "t",
            &[RowChange::Update {
                key: vec![("id".into(), Cell::Text("5".into()))],
                set: vec![("name".into(), Cell::Text("O'Brien".into()))],
            }],
            false,
            &["id".to_string()],
        );
        assert_eq!(s, "UPDATE `d`.`t` SET `name` = 'O''Brien' WHERE `id` <=> 5;\n");
    }
}
