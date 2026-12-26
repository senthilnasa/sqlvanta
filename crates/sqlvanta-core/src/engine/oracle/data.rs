//! Browsing and editing table data.
//!
//! Filter and edited values are bound parameters that Oracle converts with
//! the session's fixed `NLS_*` formats. Rows are identified by the primary
//! (or a `NOT NULL` unique) key, and by `ROWID` when a table has neither.

use std::collections::BTreeMap;

use super::{execute, map_err, query, text, Bind, OraConn};
use crate::db::data::{ApplyReport, BrowseRequest, Filter, FilterOp, Page, RowChange};
use crate::db::meta::ColumnInfo;
use crate::db::value::{parse_hex, Cell, ColumnMeta};
use crate::db::ResultSet;
use crate::engine::Dialect;
use crate::{Error, Result};

/// The pseudo column that identifies rows of tables without a key.
pub const ROWID: &str = "ROWID";

fn quote(name: &str) -> String {
    if name == ROWID {
        ROWID.into()
    } else {
        Dialect::Oracle.quote_ident(name)
    }
}

fn base(data_type: &str) -> &str {
    data_type.split('(').next().unwrap_or(data_type).trim()
}

fn is_binary(data_type: &str) -> bool {
    matches!(base(data_type), "RAW" | "LONG RAW" | "BLOB")
}

fn is_lob(data_type: &str) -> bool {
    matches!(base(data_type), "CLOB" | "NCLOB" | "BLOB")
}

fn is_numeric(data_type: &str) -> bool {
    matches!(base(data_type), "NUMBER" | "FLOAT" | "BINARY_FLOAT" | "BINARY_DOUBLE" | "INTEGER")
}

fn is_national(data_type: &str) -> bool {
    matches!(base(data_type), "NCHAR" | "NVARCHAR2" | "NCLOB")
}

/// How a column is read: types the driver cannot fetch are converted.
pub(crate) fn select_expr(c: &ColumnInfo) -> String {
    let n = quote(&c.name);
    let t = c.data_type.as_str();
    let q = format!("t.{n}");
    match t {
        "JSON" => format!("JSON_SERIALIZE({q} RETURNING CLOB) AS {n}"),
        "VECTOR" => format!("FROM_VECTOR({q} RETURNING CLOB) AS {n}"),
        "XMLTYPE" => format!("CASE WHEN {q} IS NOT NULL THEN XMLSERIALIZE(CONTENT {q} AS CLOB) END AS {n}"),
        "BOOLEAN" => format!("CASE WHEN {q} THEN 'TRUE' WHEN NOT {q} THEN 'FALSE' END AS {n}"),
        "BFILE" => format!("CASE WHEN {q} IS NOT NULL THEN '(BFILE)' END AS {n}"),
        // As the server writes them. The driver loses a region's name and fails
        // when its time zone files are not the server's (ORA-01805); a local
        // time it gives an offset that cannot be written back.
        _ if t.starts_with("TIMESTAMP") && t.ends_with("TIME ZONE") => {
            format!("TO_CHAR({q}) AS {n}")
        }
        _ if is_builtin(t) => q,
        // Object types, collections, spatial data.
        _ => format!("CASE WHEN {q} IS NOT NULL THEN '({})' END AS {n}", t.replace('\'', "''")),
    }
}

fn is_builtin(t: &str) -> bool {
    matches!(
        base(t),
        "VARCHAR2"
            | "NVARCHAR2"
            | "CHAR"
            | "NCHAR"
            | "NUMBER"
            | "FLOAT"
            | "BINARY_FLOAT"
            | "BINARY_DOUBLE"
            | "DATE"
            | "RAW"
            | "LONG"
            | "LONG RAW"
            | "CLOB"
            | "NCLOB"
            | "BLOB"
            | "ROWID"
            | "UROWID"
    ) || t.starts_with("TIMESTAMP")
        || t.starts_with("INTERVAL")
}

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

/// `WHERE` for the filters, with `:1`, `:2`, ... for their values.
fn where_clause(req: &BrowseRequest, types: &BTreeMap<String, ColumnInfo>) -> Result<(String, Vec<Bind>)> {
    let mut conds = Vec::new();
    let mut binds: Vec<Bind> = Vec::new();
    let mut any = Vec::new();
    let all = req.filters.iter().map(|f| (f, false)).chain(req.any.iter().map(|f| (f, true)));
    for (Filter { column, op, value }, or) in all {
        if column.is_empty() {
            continue;
        }
        let info = types.get(column).ok_or_else(|| Error::invalid(format!("Unknown column '{column}'")))?;
        let c = format!("t.{}", quote(column));
        let mut bind = |v: String| {
            binds.push(Bind::Text(v));
            binds.len()
        };
        let cond = match op {
            FilterOp::Contains | FilterOp::StartsWith | FilterOp::EndsWith => {
                let v = like_escape(value);
                let pat = match op {
                    FilterOp::Contains => format!("%{v}%"),
                    FilterOp::StartsWith => format!("{v}%"),
                    _ => format!("%{v}"),
                };
                let text = match info.data_type.as_str() {
                    "JSON" => format!("JSON_SERIALIZE({c} RETURNING CLOB)"),
                    "XMLTYPE" => format!("XMLSERIALIZE(CONTENT {c} AS CLOB)"),
                    t if is_lob(t) || t == "VARCHAR2" || t == "NVARCHAR2" => c.clone(),
                    _ => format!("TO_CHAR({c})"),
                };
                format!("UPPER({text}) LIKE UPPER(:{}) ESCAPE '\\'", bind(pat))
            }
            FilterOp::IsNull => format!("{c} IS NULL"),
            FilterOp::IsNotNull => format!("{c} IS NOT NULL"),
            op => {
                let sym = match op {
                    FilterOp::Equals => "=",
                    FilterOp::NotEquals => "<>",
                    FilterOp::Greater => ">",
                    FilterOp::GreaterEq => ">=",
                    FilterOp::Less => "<",
                    _ => "<=",
                };
                let n = bind(value.clone());
                if is_lob(&info.data_type) && info.data_type != "BLOB" {
                    format!("DBMS_LOB.COMPARE({c}, TO_CLOB(:{n})) {sym} 0")
                } else {
                    format!("{c} {sym} :{n}")
                }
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
    if !req.raw_where.trim().is_empty() {
        conds.push(format!("({})", req.raw_where.trim()));
    }
    let sql = if conds.is_empty() { String::new() } else { format!(" WHERE {}", conds.join(" AND ")) };
    Ok((sql, binds))
}

/// The page of a query: `OFFSET ... FETCH` from 12c, `ROWNUM` before.
fn paged(select: &str, offset: u64, limit: u64, major: u16) -> String {
    if limit == 0 {
        select.to_string()
    } else if major >= 12 {
        format!("{select} OFFSET {offset} ROWS FETCH NEXT {limit} ROWS ONLY")
    } else {
        format!("SELECT * FROM (SELECT q.*, ROWNUM AS sv_rn FROM ({select}) q WHERE ROWNUM <= {}) WHERE sv_rn > {offset}", offset + limit)
    }
}

/// How a bound value of a column is written in a statement, and its bind.
fn value_of(info: &ColumnInfo, cell: &Cell, n: usize) -> Result<(String, Bind)> {
    let binary = is_binary(&info.data_type);
    let bind = match cell {
        Cell::Null => Bind::Null,
        Cell::Bytes(b) => Bind::Bytes(b.clone()),
        other => {
            let t = other.as_text().unwrap_or_default();
            if binary {
                Bind::Bytes(
                    parse_hex(t.strip_prefix("0x").unwrap_or(&t))
                        .ok_or_else(|| Error::invalid(format!("Column '{}' takes bytes: write them as x'0A1B'", info.name)))?,
                )
            } else if is_national(&info.data_type) {
                Bind::National(t)
            } else {
                Bind::Text(t)
            }
        }
    };
    let mark = match info.data_type.as_str() {
        "XMLTYPE" => format!("XMLTYPE(:{n})"),
        "VECTOR" => format!("TO_VECTOR(:{n})"),
        t if !is_builtin(t) && t != "JSON" && t != "BOOLEAN" => {
            return Err(Error::invalid(format!("Column '{}' has type {t}, which cannot be edited here", info.name)))
        }
        _ => format!(":{n}"),
    };
    Ok((mark, bind))
}

/// XML and objects cannot be compared; a whole-row match leaves them out.
fn comparable(types: &BTreeMap<String, ColumnInfo>, column: &str) -> bool {
    types.get(column).is_some_and(|i| i.data_type != "XMLTYPE" && (is_builtin(&i.data_type) || i.data_type == "JSON"))
}

/// For a whole-row match that had to leave columns out: a query that counts
/// the rows it cannot tell apart.
fn look_alikes(table: &str, change: &RowChange, types: &BTreeMap<String, ColumnInfo>) -> Result<Option<(String, Vec<Bind>)>> {
    let (RowChange::Update { key, .. } | RowChange::Delete { key }) = change else { return Ok(None) };
    if key.iter().all(|(c, _)| comparable(types, c)) {
        return Ok(None);
    }
    let mut binds = Vec::new();
    let parts = key
        .iter()
        .filter(|(c, _)| comparable(types, c))
        .map(|(c, v)| equals(types.get(c), c, v, &mut binds))
        .collect::<Result<Vec<_>>>()?;
    Ok(Some((format!("SELECT COUNT(*) FROM {table} WHERE {}", parts.join(" AND ")), binds)))
}

/// `column` equals what was read, `NULL` included.
fn equals(info: Option<&ColumnInfo>, name: &str, cell: &Cell, binds: &mut Vec<Bind>) -> Result<String> {
    let c = quote(name);
    if cell.is_null() {
        return Ok(format!("{c} IS NULL"));
    }
    let n = binds.len() + 1;
    if name == ROWID {
        binds.push(Bind::Text(cell.as_text().unwrap_or_default()));
        return Ok(format!("ROWID = CHARTOROWID(:{n})"));
    }
    let info = info.ok_or_else(|| Error::invalid(format!("Unknown column '{name}'")))?;
    let (mark, bind) = value_of(info, cell, n)?;
    binds.push(bind);
    Ok(match info.data_type.as_str() {
        "CLOB" => format!("DBMS_LOB.COMPARE({c}, TO_CLOB({mark})) = 0"),
        "NCLOB" => format!("DBMS_LOB.COMPARE({c}, TO_NCLOB({mark})) = 0"),
        "BLOB" => format!("DBMS_LOB.COMPARE({c}, TO_BLOB({mark})) = 0"),
        // Not LIKE: `%` and `_` in the document would match other rows.
        "JSON" => format!("DBMS_LOB.COMPARE(JSON_SERIALIZE({c} RETURNING CLOB), TO_CLOB({mark})) = 0"),
        "XMLTYPE" => format!("XMLSERIALIZE(CONTENT {c} AS CLOB) LIKE XMLSERIALIZE(CONTENT {mark} AS CLOB)"),
        _ => format!("{c} = {mark}"),
    })
}

fn change_sql(table: &str, change: &RowChange, whole_row: bool, types: &BTreeMap<String, ColumnInfo>) -> Result<(String, Vec<Bind>)> {
    let mut binds = Vec::new();
    let info = |c: &str| types.get(c).ok_or_else(|| Error::invalid(format!("Unknown column '{c}'")));
    let mark = |c: &str, v: &Cell, binds: &mut Vec<Bind>| -> Result<String> {
        if c == ROWID {
            return Err(Error::invalid("ROWID is assigned by the server and cannot be changed"));
        }
        match v {
            Cell::Expr(e) => e.sql(Dialect::Oracle),
            v => {
                let (mark, bind) = value_of(info(c)?, v, binds.len() + 1)?;
                binds.push(bind);
                Ok(mark)
            }
        }
    };
    let condition = |key: &[(String, Cell)], binds: &mut Vec<Bind>| -> Result<String> {
        let parts = key
            .iter()
            .filter(|(c, _)| !whole_row || comparable(types, c))
            .map(|(c, v)| equals(types.get(c), c, v, binds))
            .collect::<Result<Vec<_>>>()?;
        if parts.is_empty() {
            return Err(Error::invalid("Cannot identify the row: no key values"));
        }
        let one = if whole_row { " AND ROWNUM = 1" } else { "" };
        Ok(format!("{}{one}", parts.join(" AND ")))
    };
    let sql = match change {
        RowChange::Insert { values } => {
            if values.is_empty() {
                let first = types.values().min_by_key(|c| c.ordinal).ok_or_else(|| Error::invalid("The table has no columns"))?;
                format!("INSERT INTO {table} ({}) VALUES (DEFAULT)", quote(&first.name))
            } else {
                let cols: Vec<String> = values.iter().map(|(c, _)| quote(c)).collect();
                let marks = values.iter().map(|(c, v)| mark(c, v, &mut binds)).collect::<Result<Vec<_>>>()?;
                format!("INSERT INTO {table} ({}) VALUES ({})", cols.join(", "), marks.join(", "))
            }
        }
        RowChange::Update { key, set } => {
            if set.is_empty() {
                return Err(Error::invalid("Nothing to update"));
            }
            let assigns = set.iter().map(|(c, v)| Ok(format!("{} = {}", quote(c), mark(c, v, &mut binds)?))).collect::<Result<Vec<_>>>()?;
            format!("UPDATE {table} SET {} WHERE {}", assigns.join(", "), condition(key, &mut binds)?)
        }
        RowChange::Delete { key } => format!("DELETE FROM {table} WHERE {}", condition(key, &mut binds)?),
    };
    Ok((sql, binds))
}

impl OraConn {
    pub async fn browse(&mut self, req: &BrowseRequest) -> Result<Page> {
        let cols = self.columns(&req.db, &req.table).await?;
        if cols.is_empty() {
            return Err(Error::invalid(format!("{}.{} not found", req.db, req.table)));
        }
        let mut key_columns = self.primary_key(&req.db, &req.table).await?;
        // Views and index-organized tables have no usable ROWID.
        let heap = key_columns.is_empty()
            && !self
                .rows(
                    "SELECT 1 FROM all_tables WHERE owner = :1 AND table_name = :2 AND iot_type IS NULL",
                    vec![text(&req.db), text(&req.table)],
                )
                .await?
                .is_empty();
        if heap {
            key_columns = vec![ROWID.into()];
        }
        let types: BTreeMap<String, ColumnInfo> = cols.iter().map(|c| (c.name.clone(), c.clone())).collect();
        let (where_sql, binds) = where_clause(req, &types)?;
        let mut list: Vec<String> = cols.iter().map(select_expr).collect();
        if heap {
            list.push("ROWIDTOCHAR(t.ROWID) AS \"ROWID\"".into());
        }
        let table = Dialect::Oracle.qualified(&req.db, &req.table);
        let order = req.order_clause(quote);
        let sql = paged(&format!("SELECT {} FROM {table} t{where_sql}{order}", list.join(", ")), req.offset, req.limit, self.major);
        let mut columns: Vec<ColumnMeta> = cols
            .iter()
            .map(|c| ColumnMeta {
                name: c.name.clone(),
                org_name: c.name.clone(),
                table: req.table.clone(),
                org_table: req.table.clone(),
                schema: req.db.clone(),
                type_name: c.column_type.clone(),
                numeric: is_numeric(&c.data_type),
                binary: is_binary(&c.data_type),
                primary_key: key_columns.contains(&c.name),
                not_null: !c.nullable,
                auto_increment: c.is_auto_increment(),
                unsigned: false,
            })
            .collect();
        if heap {
            let mut rowid = columns[0].clone();
            (rowid.name, rowid.org_name, rowid.type_name) = (ROWID.into(), ROWID.into(), ROWID.into());
            (rowid.numeric, rowid.binary, rowid.primary_key, rowid.not_null, rowid.auto_increment) = (false, false, true, true, true);
            columns.push(rowid);
        }
        let count = format!("SELECT COUNT(*) FROM {table} t{where_sql}");
        let width = columns.len();
        let binary: Vec<bool> = columns.iter().map(|c| c.binary).collect();
        let (rows, total) = self
            .call(move |c| {
                // Text values are exactly the server's; raw ones arrive as hex.
                let rows = query(c, &sql, &binds)?;
                let total = query(c, &count, &binds)?;
                Ok((rows, total))
            })
            .await?;
        let mut result = ResultSet { columns, ..Default::default() };
        for r in rows {
            // The ROWNUM form adds a row number at the end.
            result.rows.push(
                r.into_iter()
                    .take(width)
                    .zip(&binary)
                    .map(|(v, binary)| match v {
                        None => Cell::Null,
                        Some(t) if *binary => parse_hex(&t).map(Cell::Bytes).unwrap_or(Cell::Text(t)),
                        Some(t) => Cell::Text(t),
                    })
                    .collect(),
            );
        }
        result.total_rows = result.rows.len() as u64;
        let total = total.first().map(|r| super::num(r, 0)).unwrap_or(0);
        Ok(Page { result, total, key_columns })
    }

    pub async fn apply_changes(&mut self, db: &str, table: &str, changes: &[RowChange], whole_row: bool) -> Result<ApplyReport> {
        self.apply_changes_with(db, table, changes, whole_row, false).await
    }

    /// `nested`: inside the user's open transaction, using a savepoint.
    pub async fn apply_changes_with(
        &mut self,
        db: &str,
        table: &str,
        changes: &[RowChange],
        whole_row: bool,
        nested: bool,
    ) -> Result<ApplyReport> {
        let types: BTreeMap<String, ColumnInfo> = self.columns(db, table).await?.into_iter().map(|c| (c.name.clone(), c)).collect();
        let qualified = Dialect::Oracle.qualified(db, table);
        let built = changes.iter().map(|ch| change_sql(&qualified, ch, whole_row, &types)).collect::<Result<Vec<_>>>()?;
        let checks = match whole_row {
            true => changes.iter().map(|ch| look_alikes(&qualified, ch, &types)).collect::<Result<Vec<_>>>()?,
            false => vec![None; changes.len()],
        };
        let kinds: Vec<u8> = changes
            .iter()
            .map(|c| match c {
                RowChange::Insert { .. } => 0,
                RowChange::Update { .. } => 1,
                RowChange::Delete { .. } => 2,
            })
            .collect();
        self.call(move |c| {
            if nested {
                execute(c, "SAVEPOINT sqlvanta_grid", &[])?;
            }
            let written = (|| {
                let mut report = ApplyReport::default();
                for (((sql, binds), kind), check) in built.iter().zip(&kinds).zip(&checks) {
                    if let Some((count, binds)) = check {
                        if query(c, count, binds)?.first().map_or(0, |r| super::num(r, 0)) > 1 {
                            return Err(crate::db::data::ambiguous_row());
                        }
                    }
                    let n = execute(c, sql, binds)?;
                    if *kind == 0 {
                        report.inserted += n;
                        report.insert_ids.push(None);
                        continue;
                    }
                    if n != 1 {
                        return Err(Error::invalid(format!(
                            "A row to {} matched {n} rows instead of 1 — it was probably changed or deleted by someone else. \
                             Nothing was saved; reload the data and try again.",
                            if *kind == 1 { "update" } else { "delete" }
                        )));
                    }
                    if *kind == 1 {
                        report.updated += 1;
                    } else {
                        report.deleted += 1;
                    }
                }
                Ok(report)
            })();
            match (&written, nested) {
                (Ok(_), false) => c.commit().map_err(map_err)?,
                (Ok(_), true) => {}
                (Err(_), false) => c.rollback().map_err(map_err)?,
                (Err(_), true) => drop(execute(c, "ROLLBACK TO SAVEPOINT sqlvanta_grid", &[])?),
            }
            written
        })
        .await
    }

    /// Statements `apply_changes` would run, with the values written out.
    pub fn preview_changes(&self, db: &str, table: &str, changes: &[RowChange], whole_row: bool, numeric: &[String]) -> String {
        preview_sql(db, table, changes, whole_row, numeric)
    }
}

fn preview_sql(db: &str, table: &str, changes: &[RowChange], whole_row: bool, numeric: &[String]) -> String {
    let lit = |c: &str, v: &Cell| match v {
        Cell::Expr(e) => e.sql(Dialect::Oracle).unwrap_or_else(|_| "NULL".into()),
        v => Dialect::Oracle.literal(v, numeric.iter().any(|n| n == c)),
    };
    let table = Dialect::Oracle.qualified(db, table);
    let condition = |key: &[(String, Cell)]| {
        let mut parts: Vec<String> = key
            .iter()
            .map(|(c, v)| if v.is_null() { format!("{} IS NULL", quote(c)) } else { format!("{} = {}", quote(c), lit(c, v)) })
            .collect();
        if whole_row {
            parts.push("ROWNUM = 1".into());
        }
        parts.join(" AND ")
    };
    let mut out = String::new();
    for ch in changes {
        let sql = match ch {
            RowChange::Insert { values } => format!(
                "INSERT INTO {table} ({}) VALUES ({})",
                values.iter().map(|(c, _)| quote(c)).collect::<Vec<_>>().join(", "),
                values.iter().map(|(c, v)| lit(c, v)).collect::<Vec<_>>().join(", ")
            ),
            RowChange::Update { key, set } => format!(
                "UPDATE {table} SET {} WHERE {}",
                set.iter().map(|(c, v)| format!("{} = {}", quote(c), lit(c, v))).collect::<Vec<_>>().join(", "),
                condition(key)
            ),
            RowChange::Delete { key } => format!("DELETE FROM {table} WHERE {}", condition(key)),
        };
        out.push_str(&sql);
        out.push_str(";\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn types() -> BTreeMap<String, ColumnInfo> {
        ["ID:NUMBER", "NAME:VARCHAR2", "DATA:BLOB", "DOC:CLOB"]
            .iter()
            .enumerate()
            .map(|(i, d)| {
                let (n, t) = d.split_once(':').unwrap();
                (n.to_string(), ColumnInfo { name: n.into(), data_type: t.into(), ordinal: i as u32 + 1, ..Default::default() })
            })
            .collect()
    }

    #[test]
    fn statements_bind_every_value() {
        let change = RowChange::Update {
            key: vec![("ID".into(), Cell::Text("7".into()))],
            set: vec![("NAME".into(), Cell::Text("a'b".into())), ("DATA".into(), Cell::Bytes(vec![1])), ("DOC".into(), Cell::Null)],
        };
        let (sql, binds) = change_sql("\"S\".\"T\"", &change, false, &types()).unwrap();
        assert_eq!(sql, "UPDATE \"S\".\"T\" SET \"NAME\" = :1, \"DATA\" = :2, \"DOC\" = :3 WHERE \"ID\" = :4");
        assert_eq!(binds[2], Bind::Null);
        let delete = RowChange::Delete { key: vec![("ROWID".into(), Cell::Text("AAA".into()))] };
        assert_eq!(change_sql("t", &delete, false, &types()).unwrap().0, "DELETE FROM t WHERE ROWID = CHARTOROWID(:1)");
        let empty = RowChange::Insert { values: Vec::new() };
        assert_eq!(change_sql("t", &empty, false, &types()).unwrap().0, "INSERT INTO t (\"ID\") VALUES (DEFAULT)");
    }

    #[test]
    fn whole_row_matches_stay_exact() {
        let mut types = types();
        types.insert("J".into(), ColumnInfo { name: "J".into(), data_type: "JSON".into(), ..Default::default() });
        types.insert("X".into(), ColumnInfo { name: "X".into(), data_type: "XMLTYPE".into(), ..Default::default() });
        let key = |names: &[&str]| names.iter().map(|n| (n.to_string(), Cell::Text("a%_".into()))).collect();
        let delete = RowChange::Delete { key: key(&["J"]) };
        assert!(!change_sql("t", &delete, true, &types).unwrap().0.contains("LIKE"));
        assert!(look_alikes("t", &delete, &types).unwrap().is_none());
        // A column that cannot be compared: the others have to name one row.
        let delete = RowChange::Delete { key: key(&["NAME", "X"]) };
        let (count, binds) = look_alikes("t", &delete, &types).unwrap().unwrap();
        assert_eq!((count.as_str(), binds.len()), ("SELECT COUNT(*) FROM t WHERE \"NAME\" = :1", 1));
    }

    #[test]
    fn paging_by_version() {
        assert_eq!(paged("SELECT 1", 10, 5, 19), "SELECT 1 OFFSET 10 ROWS FETCH NEXT 5 ROWS ONLY");
        assert!(paged("SELECT 1", 10, 5, 11).contains("ROWNUM <= 15) WHERE sv_rn > 10"));
    }
}
