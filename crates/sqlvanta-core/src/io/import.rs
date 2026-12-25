//! Import into tables: from files ([`super::reader`]), from another
//! connection and (on Windows) from ODBC sources, into existing or new tables
//! of any engine.
//!
//! Rows arrive through a [`RowSource`], so memory use is one batch for
//! streamed sources. Values are written as literals in the target's dialect.

use std::collections::HashSet;
use std::sync::Arc;

use mysql_async::prelude::*;
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};

pub use super::reader::{FileOptions, ImportFormat, LineEnd, Record, Records};
use crate::compare::data::{batch, exec, fetch, literal};
use crate::db::ddl::{ColumnDef, DefaultValue, ForeignKeyDef, IndexDef, IndexKind, IndexPart, TableDesign};
use crate::db::meta::ColumnInfo;
use crate::db::value::{looks_numeric, ColumnMeta};
use crate::db::{CancelToken, Cell, ExecOptions};
use crate::engine::oracle::script::Lobs;
use crate::engine::{Connection, Dialect, Session};
use crate::sql::classify::is_read_only;
use crate::{Error, Result};

// ----------------------------------------------------------------- sources

/// Rows being imported.
pub enum RowSource {
    Iter(Box<dyn Iterator<Item = Result<Record>> + Send>),
    /// Fed by a task reading from a server.
    Channel(mpsc::Receiver<Result<Record>>),
}

impl RowSource {
    pub async fn next(&mut self) -> Option<Result<Record>> {
        match self {
            RowSource::Iter(i) => i.next(),
            RowSource::Channel(c) => c.recv().await,
        }
    }
}

impl From<Records> for RowSource {
    fn from(r: Records) -> Self {
        RowSource::Iter(r.rows)
    }
}

/// `SELECT` of a table (or some of its columns) with an optional condition.
pub fn select_sql(dialect: Dialect, db: &str, table: &str, columns: &[String], where_clause: &str) -> String {
    let cols = match columns.is_empty() {
        true => "*".to_string(),
        false => columns.iter().map(|c| dialect.quote_ident(c)).collect::<Vec<_>>().join(", "),
    };
    let mut sql = format!("SELECT {cols} FROM {}", dialect.qualified(db, table));
    if !where_clause.trim().is_empty() {
        sql.push_str(&format!("\nWHERE {}", where_clause.trim().trim_end_matches(';')));
    }
    sql
}

/// MySQL sends JSON as binary; keep it text so that it can be written again.
fn readable(cell: Cell, meta: &ColumnMeta) -> Cell {
    match cell {
        Cell::Bytes(b) if meta.type_name.eq_ignore_ascii_case("json") => match String::from_utf8(b) {
            Ok(s) => Cell::Text(s),
            Err(e) => Cell::Bytes(e.into_bytes()),
        },
        other => other,
    }
}

/// The columns and the first `limit` rows of a query on a connected server.
pub async fn query_preview(session: &Session, db: &str, sql: &str, limit: usize) -> Result<(Vec<String>, Vec<Record>)> {
    if !is_read_only(sql, session.dialect()) {
        return Err(Error::invalid("The source query must be a SELECT"));
    }
    let mut conn = session.dedicated(0).await?;
    if !db.is_empty() {
        conn.use_database(db).await?;
    }
    let opts = ExecOptions { row_limit: limit.max(1), ..Default::default() };
    let out = conn.execute_script(sql, &opts, &CancelToken::new(), |_, _| {}).await;
    let o = out.into_iter().next().ok_or_else(|| Error::invalid("The source query is empty"))?;
    if let Some(e) = o.error {
        return Err(Error::invalid(e));
    }
    let rs = o.result_sets.into_iter().next().ok_or_else(|| Error::invalid("The source query returns no result"))?;
    let columns = rs.columns.iter().map(|c| c.name.clone()).collect();
    let rows = rs
        .rows
        .into_iter()
        .enumerate()
        .map(|(i, r)| Record { line: i as u64 + 1, values: r.into_iter().zip(&rs.columns).map(|(c, m)| readable(c, m)).collect() })
        .collect();
    Ok((columns, rows))
}

/// Run a query on the source server. MySQL / MariaDB rows are streamed; other
/// engines read the whole result first.
pub async fn query_source(session: Arc<Session>, db: String, sql: String) -> Result<(Vec<String>, RowSource)> {
    if !is_read_only(&sql, session.dialect()) {
        return Err(Error::invalid("The source query must be a SELECT"));
    }
    if session.as_mysql().is_none() {
        let (columns, rows) = query_preview(&session, &db, &sql, usize::MAX).await?;
        return Ok((columns, RowSource::Iter(Box::new(rows.into_iter().map(Ok)))));
    }
    let mut conn = session.dedicated(0).await?;
    if !db.is_empty() {
        conn.use_database(&db).await?;
    }
    crate::compare::data::prepare(&mut conn).await?;
    let (ready, columns) = oneshot::channel::<Result<Vec<String>>>();
    let (send, receive) = mpsc::channel(1024);
    tokio::spawn(async move {
        let Ok(c) = conn.as_mysql() else { return };
        let mut result = match c.query_iter(sql).await {
            Ok(r) => r,
            Err(e) => {
                let _ = ready.send(Err(e.into()));
                return;
            }
        };
        let metas: Vec<ColumnMeta> = result.columns().map(|c| c.iter().map(ColumnMeta::from_column).collect()).unwrap_or_default();
        let _ = ready.send(Ok(metas.iter().map(|m| m.name.clone()).collect()));
        let mut line = 0;
        loop {
            let next = match result.next().await {
                Ok(Some(row)) => {
                    line += 1;
                    let values = row.unwrap().into_iter().zip(&metas).map(|(v, m)| readable(Cell::from_value(v, m.binary), m)).collect();
                    Ok(Record { line, values })
                }
                Ok(None) => break,
                Err(e) => Err(e.into()),
            };
            let failed = next.is_err();
            // A closed channel means the import stopped.
            if send.send(next).await.is_err() || failed {
                break;
            }
        }
    });
    let columns = columns.await.map_err(|_| Error::invalid("The source connection was lost"))??;
    Ok((columns, RowSource::Channel(receive)))
}

// --------------------------------------------------------------- new tables

/// An engine-independent column type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColType {
    Bool,
    Int,
    BigInt,
    Decimal(u32, u32),
    Double,
    Date,
    DateTime,
    Time,
    /// Variable text of at most this many characters.
    Text(u32),
    LongText,
    Binary,
}

impl ColType {
    /// Read a type name of any engine or ODBC driver. `size` and `scale` are
    /// used when the name has no parentheses.
    pub fn parse(name: &str, size: Option<u32>, scale: Option<u32>) -> ColType {
        let n = name.trim().to_ascii_lowercase();
        let (base, args) = match n.split_once('(') {
            Some((b, a)) => (b.trim().to_string(), a.split(')').next().unwrap_or("")),
            None => (n.clone(), ""),
        };
        let mut nums = args.split(',').filter_map(|p| p.trim().parse::<u32>().ok());
        let (size, scale) = (nums.next().or(size), nums.next().or(scale));
        let unsigned = n.contains("unsigned");
        let base = base.split_whitespace().next().unwrap_or("");
        match base {
            "binary_double" | "binary_float" => ColType::Double,
            "raw" => ColType::Binary,
            "bool" | "boolean" | "bit" if size.unwrap_or(1) <= 1 => ColType::Bool,
            "tinyint" if size == Some(1) => ColType::Bool,
            "tinyint" | "smallint" | "mediumint" | "int2" | "year" | "smallserial" | "byte" | "short" => ColType::Int,
            "int" | "integer" | "int4" | "serial" | "counter" | "long" => match unsigned {
                true => ColType::BigInt,
                false => ColType::Int,
            },
            "bigint" | "int8" | "bigserial" => match unsigned {
                true => ColType::Decimal(20, 0),
                false => ColType::BigInt,
            },
            "decimal" | "numeric" | "number" => ColType::Decimal(size.unwrap_or(38).clamp(1, 65), scale.unwrap_or(10).min(30)),
            "money" | "smallmoney" | "currency" => ColType::Decimal(19, 4),
            "float" | "double" | "real" | "float4" | "float8" => ColType::Double,
            "date" => ColType::Date,
            "datetime" | "datetime2" | "smalldatetime" | "timestamp" | "timestamptz" | "datetimeoffset" => ColType::DateTime,
            "time" | "timetz" => ColType::Time,
            "char" | "nchar" | "varchar" | "nvarchar" | "character" | "varchar2" | "bpchar" => match size {
                Some(n) if n > 0 && n <= 4000 => ColType::Text(n),
                _ => ColType::LongText,
            },
            "uniqueidentifier" | "uuid" | "guid" => ColType::Text(36),
            "binary" | "varbinary" | "blob" | "tinyblob" | "mediumblob" | "longblob" | "bytea" | "image" | "longvarbinary"
            | "rowversion" => ColType::Binary,
            _ => ColType::LongText,
        }
    }

    /// `(type, length)` in a dialect.
    pub fn in_dialect(self, d: Dialect) -> (String, String) {
        use Dialect::*;
        let (t, len): (&str, String) = match (self, d) {
            (ColType::Bool, Oracle) => ("number", "1".into()),
            (ColType::Int, Oracle) => ("number", "10".into()),
            (ColType::BigInt, Oracle) => ("number", "19".into()),
            (ColType::Decimal(p, s), Oracle) => ("number", format!("{},{}", p.min(38), s.min(p.min(38)))),
            (ColType::Double, Oracle) => ("binary_double", String::new()),
            (ColType::Date, Oracle) => ("date", String::new()),
            (ColType::DateTime, Oracle) => ("timestamp", String::new()),
            // Oracle has no time-of-day type.
            (ColType::Time, Oracle) => ("varchar2", "18".into()),
            (ColType::Text(n), Oracle) => ("varchar2", n.min(4000).to_string()),
            (ColType::LongText, Oracle) => ("clob", String::new()),
            (ColType::Binary, Oracle) => ("blob", String::new()),
            (ColType::Bool, MySql) => ("tinyint", "1".into()),
            (ColType::Bool, Postgres) => ("boolean", String::new()),
            (ColType::Bool, SqlServer) => ("bit", String::new()),
            (ColType::Bool | ColType::Int | ColType::BigInt, Sqlite) => ("INTEGER", String::new()),
            (ColType::Int, Postgres) => ("integer", String::new()),
            (ColType::Int, _) => ("int", String::new()),
            (ColType::BigInt, _) => ("bigint", String::new()),
            (ColType::Decimal(p, s), Sqlite) => ("NUMERIC", format!("{p},{s}")),
            (ColType::Decimal(p, s), Postgres) => ("numeric", format!("{p},{s}")),
            (ColType::Decimal(p, s), SqlServer) => ("decimal", format!("{},{}", p.min(38), s.min(p.min(38)))),
            (ColType::Decimal(p, s), MySql) => ("decimal", format!("{p},{s}")),
            (ColType::Double, MySql) => ("double", String::new()),
            (ColType::Double, Postgres) => ("double precision", String::new()),
            (ColType::Double, SqlServer) => ("float", String::new()),
            (ColType::Double, Sqlite) => ("REAL", String::new()),
            (ColType::Date, _) => ("date", String::new()),
            (ColType::DateTime, MySql) => ("datetime", String::new()),
            (ColType::DateTime, Postgres) => ("timestamp", String::new()),
            (ColType::DateTime, SqlServer) => ("datetime2", String::new()),
            (ColType::DateTime, Sqlite) => ("datetime", String::new()),
            (ColType::Time, _) => ("time", String::new()),
            (ColType::Text(_) | ColType::LongText, Sqlite) => ("TEXT", String::new()),
            (ColType::Text(n), SqlServer) => ("nvarchar", n.min(4000).to_string()),
            (ColType::Text(n), _) => ("varchar", n.to_string()),
            (ColType::LongText, MySql) => ("longtext", String::new()),
            (ColType::LongText, Postgres) => ("text", String::new()),
            (ColType::LongText, SqlServer) => ("nvarchar", "max".into()),
            (ColType::Binary, MySql) => ("longblob", String::new()),
            (ColType::Binary, Postgres) => ("bytea", String::new()),
            (ColType::Binary, SqlServer) => ("varbinary", "max".into()),
            (ColType::Binary, Sqlite) => ("BLOB", String::new()),
        };
        (t.to_string(), len)
    }
}

/// Guesses the type of a file column from its values.
#[derive(Debug, Clone, Default)]
pub struct Detector {
    values: u64,
    nulls: u64,
    not_int: bool,
    big: bool,
    not_decimal: bool,
    int_digits: u32,
    scale: u32,
    not_double: bool,
    not_date: bool,
    not_datetime: bool,
    not_time: bool,
    max_len: u32,
    binary: bool,
}

fn date_ok(s: &str) -> bool {
    s.len() == 10 && chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").is_ok()
}

/// `2026-01-02 03:04:05.6+05:30` (or `Z`, `+05`, ` +05:30`) as UTC without the
/// offset; `None` when there is no offset.
fn to_utc(s: &str) -> Option<String> {
    let s = s.trim();
    let time = s.get(10..)?;
    let at = 10 + time.rfind(['+', '-']).or_else(|| time.ends_with(['Z', 'z']).then(|| time.len() - 1))?;
    let base = s[..at].trim_end().replacen('T', " ", 1);
    let naive = chrono::NaiveDateTime::parse_from_str(&base, "%Y-%m-%d %H:%M:%S%.f").ok()?;
    let offset = &s[at..];
    let secs = match offset {
        "Z" | "z" => 0,
        _ => {
            let digits: Vec<i64> = offset[1..].split(':').map(|p| p.parse().ok()).collect::<Option<_>>()?;
            let secs = match digits[..] {
                [n] if offset.len() == 5 => (n / 100) * 3600 + (n % 100) * 60,
                [h] => h * 3600,
                [h, m] => h * 3600 + m * 60,
                [h, m, s] => h * 3600 + m * 60 + s,
                _ => return None,
            };
            if offset.starts_with('-') {
                -secs
            } else {
                secs
            }
        }
    };
    let utc = naive.checked_sub_signed(chrono::TimeDelta::seconds(secs))?;
    Some(utc.format("%Y-%m-%d %H:%M:%S%.f").to_string())
}

fn time_ok(s: &str) -> bool {
    chrono::NaiveTime::parse_from_str(s, "%H:%M:%S%.f").is_ok() || chrono::NaiveTime::parse_from_str(s, "%H:%M").is_ok()
}

impl Detector {
    pub fn add(&mut self, cell: &Cell) {
        let text = match cell {
            Cell::Null => {
                self.nulls += 1;
                return;
            }
            Cell::Bytes(_) => {
                self.binary = true;
                return;
            }
            c => c.display(),
        };
        let s = text.as_str();
        // Empty values do not decide the type (they become NULL in typed columns).
        if s.is_empty() {
            self.nulls += 1;
            return;
        }
        self.values += 1;
        self.max_len = self.max_len.max(s.chars().count().min(u32::MAX as usize) as u32);
        let digits = s.strip_prefix('-').unwrap_or(s);
        // "007" is a code, not a number.
        let padded = digits.len() > 1 && digits.starts_with('0') && !digits.starts_with("0.");
        let numeric = looks_numeric(s) && !padded;
        match s.parse::<i64>() {
            Ok(n) if numeric => {
                self.big |= n < i32::MIN as i64 || n > i32::MAX as i64;
                self.int_digits = self.int_digits.max(digits.len() as u32);
            }
            _ => self.not_int = true,
        }
        if numeric && !s.contains(['e', 'E']) {
            let (i, f) = digits.split_once('.').unwrap_or((digits, ""));
            self.int_digits = self.int_digits.max(i.len() as u32);
            self.scale = self.scale.max(f.len() as u32);
        } else {
            self.not_decimal = true;
        }
        self.not_double |= !numeric;
        self.not_date |= !date_ok(s);
        self.not_time |= !time_ok(s);
        let datetime = s.get(..10).is_some_and(date_ok)
            && (s.len() == 10 || (matches!(s.as_bytes()[10], b' ' | b'T') && s.get(11..).is_some_and(time_ok)));
        self.not_datetime |= !datetime;
    }

    pub fn finish(&self) -> ColType {
        if self.binary {
            return ColType::Binary;
        }
        let text = || match self.max_len {
            n if n > 2000 => ColType::LongText,
            // Room for longer values than those seen.
            n => ColType::Text([10, 20, 50, 100, 255, 500, 1000, 2000].into_iter().find(|&l| n <= l).unwrap_or(2000)),
        };
        if self.values == 0 {
            return ColType::Text(255);
        }
        if !self.not_int {
            return if self.big { ColType::BigInt } else { ColType::Int };
        }
        let precision = self.int_digits + self.scale;
        if !self.not_decimal && precision <= 65 && self.scale <= 30 {
            return ColType::Decimal(precision.max(1), self.scale);
        }
        if !self.not_double {
            ColType::Double
        } else if !self.not_date {
            ColType::Date
        } else if !self.not_datetime {
            ColType::DateTime
        } else if !self.not_time {
            ColType::Time
        } else {
            text()
        }
    }

    pub fn has_nulls(&self) -> bool {
        self.nulls > 0
    }
}

/// A column of a table to create.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NewColumn {
    pub name: String,
    /// Type without length, such as `varchar`.
    pub data_type: String,
    pub length: String,
    /// SQL after `DEFAULT` (`'x'`, `0`, `CURRENT_TIMESTAMP`); empty = none.
    pub default: String,
    pub primary: bool,
    pub not_null: bool,
    /// MySQL / MariaDB only.
    pub unsigned: bool,
    pub auto_increment: bool,
}

impl NewColumn {
    pub fn of(name: &str, ty: ColType, dialect: Dialect) -> Self {
        let (data_type, length) = ty.in_dialect(dialect);
        NewColumn { name: name.into(), data_type, length, ..Default::default() }
    }

    pub fn full_type(&self) -> String {
        let mut t = self.data_type.trim().to_string();
        if !self.length.trim().is_empty() && !t.contains('(') {
            t = format!("{t}({})", self.length.trim());
        }
        if self.unsigned && !t.to_ascii_lowercase().contains("unsigned") {
            t.push_str(" unsigned");
        }
        t
    }

    fn default_value(&self) -> DefaultValue {
        let d = self.default.trim();
        if d.is_empty() {
            DefaultValue::None
        } else if d.eq_ignore_ascii_case("null") {
            DefaultValue::Null
        } else if d.len() >= 2 && d.starts_with('\'') && d.ends_with('\'') {
            DefaultValue::Literal(d[1..d.len() - 1].replace("''", "'"))
        } else if looks_numeric(d) {
            DefaultValue::Literal(d.into())
        } else {
            DefaultValue::Expression(d.into())
        }
    }
}

/// A table to create for imported rows.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NewTable {
    pub columns: Vec<NewColumn>,
    /// MySQL / MariaDB storage engine; empty = server default.
    pub engine: String,
    /// Secondary indexes (the primary key is in the columns).
    pub indexes: Vec<IndexDef>,
    pub foreign_keys: Vec<ForeignKeyDef>,
}

impl NewTable {
    pub fn design(&self, name: &str, dialect: Dialect) -> TableDesign {
        let columns = self
            .columns
            .iter()
            .map(|c| ColumnDef {
                name: c.name.clone(),
                data_type: c.full_type(),
                nullable: !c.not_null && !c.primary,
                default: c.default_value(),
                auto_increment: c.auto_increment,
                ..Default::default()
            })
            .collect();
        let key: Vec<IndexPart> =
            self.columns.iter().filter(|c| c.primary).map(|c| IndexPart { column: c.name.clone(), ..Default::default() }).collect();
        let mut indexes = Vec::new();
        if !key.is_empty() {
            indexes.push(IndexDef { name: "PRIMARY".into(), kind: IndexKind::Primary, parts: key, ..Default::default() });
        }
        indexes.extend(self.indexes.iter().filter(|i| i.kind != IndexKind::Primary).cloned().map(|mut i| {
            i.original_name = None;
            i
        }));
        TableDesign {
            name: name.into(),
            engine: if dialect == Dialect::MySql { self.engine.clone() } else { String::new() },
            columns,
            indexes,
            // SQLite cannot add them later.
            foreign_keys: if dialect == Dialect::Sqlite { self.foreign_keys_new() } else { Vec::new() },
            ..Default::default()
        }
    }

    fn foreign_keys_new(&self) -> Vec<ForeignKeyDef> {
        self.foreign_keys.iter().cloned().map(|f| ForeignKeyDef { original_name: None, ..f }).collect()
    }

    /// The statements creating the table (without foreign keys, except SQLite).
    pub fn create_sql(&self, conn: &Connection, db: &str, name: &str) -> Result<Vec<String>> {
        conn.design_sql(db, None, &self.design(name, conn.dialect()))
    }

    /// Statements adding the foreign keys once all tables exist.
    pub fn foreign_key_sql(&self, conn: &Connection, db: &str, name: &str) -> Result<Vec<String>> {
        if self.foreign_keys.is_empty() || conn.dialect() == Dialect::Sqlite {
            return Ok(Vec::new());
        }
        let mut old = self.design(name, conn.dialect());
        old.original_name = Some(name.into());
        for c in &mut old.columns {
            c.original_name = Some(c.name.clone());
        }
        for i in &mut old.indexes {
            i.original_name = Some(i.name.clone());
        }
        let mut new = old.clone();
        new.foreign_keys = self.foreign_keys_new();
        conn.design_sql(db, Some(&old), &new)
    }

    /// Columns from the values of a file.
    pub fn detect(columns: &[String], detectors: &[Detector], dialect: Dialect) -> NewTable {
        let mut seen = HashSet::new();
        let columns = columns
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let mut name: String = c.trim().chars().take(64).collect();
                if name.is_empty() {
                    name = format!("column_{}", i + 1);
                }
                let base = name.clone();
                let mut n = 2;
                while !seen.insert(name.to_lowercase()) {
                    name = format!("{base}_{n}");
                    n += 1;
                }
                NewColumn::of(&name, detectors.get(i).map_or(ColType::Text(255), Detector::finish), dialect)
            })
            .collect();
        NewTable { columns, engine: if dialect == Dialect::MySql { "InnoDB".into() } else { String::new() }, ..Default::default() }
    }
}

/// The definition, indexes and keys of a table on a connected server, ready
/// to be created on a server of dialect `target`.
pub async fn describe_table(conn: &mut Connection, db: &str, table: &str, target: Dialect) -> Result<NewTable> {
    let from = conn.dialect();
    let cols: Vec<ColumnInfo> = conn.columns(db, table).await?.into_iter().filter(|c| !c.is_generated()).collect();
    if cols.is_empty() {
        return Err(Error::invalid(format!("Table {db}.{table} does not exist")));
    }
    let key = conn.primary_key(db, table).await?;
    let design = match from == target {
        true => Some(conn.table_design(db, table).await?),
        false => None,
    };
    let columns = cols
        .iter()
        .map(|c| {
            let same = design.as_ref().and_then(|d| d.columns.iter().find(|x| x.name == c.name));
            let primary = key.contains(&c.name);
            match same {
                Some(d) => {
                    let text = match &d.default {
                        DefaultValue::None => String::new(),
                        DefaultValue::Null => "NULL".into(),
                        DefaultValue::Literal(v) if looks_numeric(v) => v.clone(),
                        // Read back by `default_value`, not SQL yet: only the quotes.
                        DefaultValue::Literal(v) => format!("'{}'", v.replace('\'', "''")),
                        // Sequences belong to the source; identity replaces them.
                        DefaultValue::Expression(e) if e.contains("nextval(") => String::new(),
                        DefaultValue::Expression(e) => e.clone(),
                    };
                    NewColumn {
                        name: d.name.clone(),
                        data_type: d.data_type.clone(),
                        default: text,
                        primary,
                        not_null: !d.nullable,
                        auto_increment: d.auto_increment,
                        ..Default::default()
                    }
                }
                None => {
                    let ty = ColType::parse(&c.column_type, None, None);
                    let mut n = NewColumn::of(&c.name, ty, target);
                    // Long text cannot be a MySQL key.
                    if primary && ty == ColType::LongText {
                        n = NewColumn::of(&c.name, ColType::Text(255), target);
                    }
                    // MySQL drops fractions of a second unless told otherwise.
                    if ty == ColType::DateTime && target == Dialect::MySql {
                        n.length = "6".into();
                    }
                    n.primary = primary;
                    n.not_null = !c.nullable;
                    n.auto_increment = c.is_auto_increment() && primary && matches!(ty, ColType::Int | ColType::BigInt);
                    n
                }
            }
        })
        .collect();
    let mut indexes: Vec<IndexDef> =
        conn.indexes(db, table).await?.iter().map(IndexDef::from_info).filter(|i| i.kind != IndexKind::Primary).collect();
    if from != target {
        // Prefix lengths and special index types do not carry over.
        indexes.retain(|i| matches!(i.kind, IndexKind::Index | IndexKind::Unique) && i.parts.iter().all(|p| !p.column.is_empty()));
        indexes.iter_mut().flat_map(|i| &mut i.parts).for_each(|p| p.length = None);
    }
    let foreign_keys = conn.foreign_keys(db, table).await?.iter().map(|f| ForeignKeyDef::from_info(f, db)).collect();
    let engine = design.map(|d| d.engine).unwrap_or_default();
    Ok(NewTable { columns, engine, indexes, foreign_keys })
}

// ------------------------------------------------------------------ writing

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ImportMode {
    /// `INSERT` (a duplicate key is an error).
    #[default]
    Insert,
    /// Only rows whose key is not there yet.
    InsertIgnore,
    /// Delete the old row, then insert.
    Replace,
    /// Update the existing row.
    Upsert,
}

impl ImportMode {
    pub const ALL: [ImportMode; 4] = [ImportMode::Insert, ImportMode::InsertIgnore, ImportMode::Replace, ImportMode::Upsert];
    pub fn label(self) -> &'static str {
        match self {
            ImportMode::Insert => "Insert",
            ImportMode::InsertIgnore => "Insert new rows only",
            ImportMode::Replace => "Replace existing rows",
            ImportMode::Upsert => "Insert or update existing rows",
        }
    }
    pub fn supported(self, d: Dialect) -> bool {
        match self {
            ImportMode::Insert | ImportMode::InsertIgnore | ImportMode::Upsert => true,
            ImportMode::Replace => matches!(d, Dialect::MySql | Dialect::Sqlite),
        }
    }

    /// Where a mode that not every server has can be used.
    pub fn limit_note(self) -> Option<&'static str> {
        (self == ImportMode::Replace).then_some("Replacing rows is possible on MySQL, MariaDB and SQLite only.")
    }
}

/// What to do when the target table exists.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Existing {
    #[default]
    Append,
    /// Remove its rows first.
    Truncate,
    /// Drop it and create it again.
    Drop,
    Skip,
}

impl Existing {
    pub const ALL: [Existing; 4] = [Existing::Append, Existing::Truncate, Existing::Drop, Existing::Skip];
    pub fn label(self) -> &'static str {
        match self {
            Existing::Append => "Append",
            Existing::Truncate => "Truncate first",
            Existing::Drop => "Drop and recreate",
            Existing::Skip => "Skip",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ImportOptions {
    pub mode: ImportMode,
    /// Rows per `INSERT` statement.
    pub batch_size: usize,
    /// Run each table in one transaction; any error rolls it back.
    pub transaction: bool,
    /// Stop at the first failing row. Ignored (always true) with `transaction`.
    pub stop_on_error: bool,
    pub disable_fk_checks: bool,
    /// Maximum number of individual errors kept in the report.
    pub max_errors: usize,
}

impl Default for ImportOptions {
    fn default() -> Self {
        Self {
            mode: ImportMode::Insert,
            batch_size: 500,
            transaction: false,
            stop_on_error: true,
            disable_fk_checks: false,
            max_errors: 100,
        }
    }
}

/// One table to fill.
#[derive(Debug, Clone, Default)]
pub struct TargetTable {
    pub name: String,
    /// `(source column, target column)`. Empty = by name, or by position.
    pub mapping: Vec<(usize, String)>,
    /// Statements creating the table when it does not exist (or is dropped).
    pub create: Vec<String>,
    pub existing: Existing,
    pub structure_only: bool,
    /// Source columns whose values are returned in [`ImportReport::keys`].
    pub keep: Vec<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportError {
    /// Line (or row) of the source.
    pub line: u64,
    pub message: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ImportProgress {
    pub rows_read: u64,
    pub rows_affected: u64,
    pub rows_failed: u64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ImportReport {
    pub table: String,
    pub rows_read: u64,
    /// Rows reported as affected by the server.
    pub rows_affected: u64,
    pub rows_failed: u64,
    /// The first errors (see `ImportOptions::max_errors`).
    pub errors: Vec<ImportError>,
    pub created: bool,
    pub note: String,
    /// The import was undone (transaction mode with an error or cancel).
    pub rolled_back: bool,
    pub aborted: bool,
    pub cancelled: bool,
    /// Kept source values of the rows written (see [`TargetTable::keep`]).
    pub keys: Vec<Vec<Cell>>,
}

impl ImportReport {
    pub fn ok(&self) -> bool {
        self.rows_failed == 0 && !self.aborted && !self.cancelled
    }
}

/// By name (ignoring case); with `by_position`, column by column.
pub fn auto_mapping(source: &[String], target: &[String], by_position: bool) -> Vec<Option<String>> {
    source
        .iter()
        .enumerate()
        .map(|(i, s)| {
            if by_position {
                return target.get(i).cloned();
            }
            target.iter().find(|t| *t == s).or_else(|| target.iter().find(|t| t.eq_ignore_ascii_case(s.trim()))).cloned()
        })
        .collect()
}

/// What happens to `+02:00` in a value for a column that cannot keep it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NoOffset {
    /// The column keeps offsets, or is no date and time.
    Keep,
    /// The value is written as UTC.
    Utc,
    /// MySQL `timestamp`: the same moment, in the session's time zone.
    MySqlTimestamp,
}

impl NoOffset {
    fn of(dialect: Dialect, column_type: &str) -> NoOffset {
        let t = column_type.to_ascii_lowercase();
        if ColType::parse(&t, None, None) != ColType::DateTime
            || dialect == Dialect::Sqlite
            || t.contains("with time zone")
            || t.starts_with("timestamptz")
            || t.starts_with("datetimeoffset")
        {
            NoOffset::Keep
        } else if dialect == Dialect::MySql && t.starts_with("timestamp") {
            NoOffset::MySqlTimestamp
        } else {
            NoOffset::Utc
        }
    }
}

/// The bytes of text such as `0x00FF` or `00ff`.
fn hex_bytes(cell: &Cell) -> Option<Vec<u8>> {
    let Cell::Text(text) = cell else { return None };
    let t = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")).unwrap_or(text);
    if t.is_empty() || t.len() % 2 != 0 || !t.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    (0..t.len()).step_by(2).map(|i| u8::from_str_radix(&t[i..i + 2], 16).ok()).collect()
}

struct Writer<'a> {
    conn: &'a mut Connection,
    /// Oracle blocks in the last batch that carried large values.
    blocks: usize,
    opts: &'a ImportOptions,
    dialect: Dialect,
    table: String,
    columns: Vec<String>,
    source: Vec<usize>,
    /// Per imported column: number-like values go unquoted.
    numeric: Vec<bool>,
    /// Oracle: `BLOB` and `RAW` columns, where text is hex.
    binary: Vec<bool>,
    /// Per imported column: empty text means NULL (new typed columns).
    empty_null: Vec<bool>,
    /// Per imported column: a date and time type that keeps no UTC offset.
    no_offset: Vec<NoOffset>,
    key: Vec<String>,
    identity: bool,
    /// SQL Server: the identity column, which an update cannot set.
    identity_column: Option<String>,
    overriding: bool,
    max_bytes: usize,
    report: ImportReport,
}

impl Writer<'_> {
    fn values(&self, r: &Record) -> Vec<String> {
        self.values_with(r, &mut |c, numeric| literal(self.dialect, c, numeric))
    }

    fn values_with(&self, r: &Record, literal: &mut dyn FnMut(&Cell, bool) -> String) -> Vec<String> {
        self.source
            .iter()
            .zip(&self.numeric)
            .zip(&self.empty_null)
            .zip(&self.no_offset)
            .map(|(((&i, &numeric), &empty_null), &no_offset)| {
                let Some(c) = r.values.get(i) else { return "NULL".into() };
                if empty_null && matches!(c, Cell::Text(t) if t.is_empty()) {
                    return "NULL".into();
                }
                let utc = match (no_offset, c) {
                    (NoOffset::Keep, _) | (_, Cell::Null | Cell::Bytes(_)) => None,
                    (_, c) => to_utc(&c.display()),
                };
                match utc {
                    None => literal(c, numeric),
                    Some(t) => match (self.dialect.quote_literal(&t), no_offset) {
                        (t, NoOffset::MySqlTimestamp) => format!("CONVERT_TZ({t}, '+00:00', @@session.time_zone)"),
                        (t, _) => t,
                    },
                }
            })
            .collect()
    }

    fn statements(&self, rows: &[Record]) -> Vec<String> {
        let d = self.dialect;
        let cols = self.columns.iter().map(|c| d.quote_ident(c)).collect::<Vec<_>>().join(", ");
        let t = &self.table;
        let mode = self.opts.mode;
        if d == Dialect::Oracle {
            return self.oracle_statements(rows);
        }
        if d == Dialect::SqlServer && mode == ImportMode::Upsert {
            return rows.iter().map(|r| self.merge(&cols, r)).collect();
        }
        if d == Dialect::SqlServer && mode == ImportMode::InsertIgnore {
            let one = |r: &Record| {
                let v = self.values(r);
                let cond: Vec<String> = self
                    .key
                    .iter()
                    .filter_map(|k| self.columns.iter().position(|c| c == k))
                    .map(|i| format!("{} = {}", d.quote_ident(&self.columns[i]), v[i]))
                    .collect();
                let guard = match cond.is_empty() {
                    true => String::new(),
                    false => format!(" WHERE NOT EXISTS (SELECT 1 FROM {t} WHERE {})", cond.join(" AND ")),
                };
                format!("INSERT INTO {t} ({cols}) SELECT {}{guard};\nSET @sv_rows += @@ROWCOUNT;", v.join(", "))
            };
            // The server would only report the last statement's rows.
            let all = rows.iter().map(one).collect::<Vec<_>>().join("\n");
            return vec![format!("DECLARE @sv_rows bigint = 0;\n{all}\nSELECT @sv_rows;")];
        }
        let verb = match (d, mode) {
            (Dialect::MySql, ImportMode::InsertIgnore) => "INSERT IGNORE INTO",
            (Dialect::MySql, ImportMode::Replace) => "REPLACE INTO",
            (Dialect::Sqlite, ImportMode::InsertIgnore) => "INSERT OR IGNORE INTO",
            (Dialect::Sqlite, ImportMode::Replace) => "INSERT OR REPLACE INTO",
            _ => "INSERT INTO",
        };
        let overriding = if self.overriding { " OVERRIDING SYSTEM VALUE" } else { "" };
        let set: Vec<String> = self.columns.iter().filter(|c| !self.key.contains(c)).map(|c| d.quote_ident(c)).collect();
        let keys = self.key.iter().map(|c| d.quote_ident(c)).collect::<Vec<_>>().join(", ");
        let tail = match (d, mode) {
            (Dialect::MySql, ImportMode::Upsert) => {
                let all: Vec<String> = self.columns.iter().map(|c| d.quote_ident(c)).collect();
                let upd: Vec<String> = all.iter().map(|c| format!("{c} = VALUES({c})")).collect();
                format!(" ON DUPLICATE KEY UPDATE {}", upd.join(", "))
            }
            (Dialect::Postgres, ImportMode::InsertIgnore) => " ON CONFLICT DO NOTHING".into(),
            (Dialect::Postgres | Dialect::Sqlite, ImportMode::Upsert) if !self.key.is_empty() => match set.is_empty() {
                true => format!(" ON CONFLICT ({keys}) DO NOTHING"),
                false => {
                    let upd: Vec<String> = set.iter().map(|c| format!("{c} = excluded.{c}")).collect();
                    format!(" ON CONFLICT ({keys}) DO UPDATE SET {}", upd.join(", "))
                }
            },
            _ => String::new(),
        };
        let head = format!("{verb} {t} ({cols}){overriding} VALUES ");
        let tuples = rows.iter().map(|r| format!("({})", self.values(r).join(", ")));
        batch(&head, tuples, ", ", &tail, self.max_bytes).into_iter().map(|s| s.0).collect()
    }

    /// SQL Server: update the row with this key or insert it, as one
    /// statement. `HOLDLOCK` keeps another writer from adding the same key in
    /// between. The values are written where they are used, so that each
    /// takes the type of its column, `NULL` included.
    fn merge(&self, cols: &str, r: &Record) -> String {
        let d = self.dialect;
        let v = self.values(r);
        let (mut on, mut set) = (Vec::new(), Vec::new());
        for (column, value) in self.columns.iter().zip(&v) {
            let name = d.quote_ident(column);
            if self.key.contains(column) {
                on.push(format!("d.{name} = {value}"));
            } else if self.identity_column.as_ref() != Some(column) {
                set.push(format!("d.{name} = {value}"));
            }
        }
        let update = if set.is_empty() { String::new() } else { format!(" WHEN MATCHED THEN UPDATE SET {}", set.join(", ")) };
        format!(
            "MERGE INTO {} WITH (HOLDLOCK) AS d USING (SELECT 1 AS one) AS s ON {}{update} \
             WHEN NOT MATCHED THEN INSERT ({cols}) VALUES ({});",
            self.table,
            on.join(" AND "),
            v.join(", ")
        )
    }

    /// Oracle takes one row per `VALUES`. Plain inserts go in one PL/SQL
    /// block per batch (all or nothing, one round trip); the other modes send
    /// one statement per row so that the row count stays exact.
    fn oracle_statements(&self, rows: &[Record]) -> Vec<String> {
        let d = self.dialect;
        let t = &self.table;
        let cols: Vec<String> = self.columns.iter().map(|c| d.quote_ident(c)).collect();
        let list = cols.join(", ");
        let keys: Vec<usize> = self.key.iter().filter_map(|k| self.columns.iter().position(|c| c == k)).collect();
        // Values too large for a literal turn their statement into a block.
        let values = |r: &Record, lobs: &mut Lobs| {
            let mut r = r.clone();
            for (i, _) in self.source.iter().zip(&self.binary).filter(|(_, binary)| **binary) {
                if let Some(cell) = r.values.get_mut(*i) {
                    if let Some(bytes) = hex_bytes(cell) {
                        *cell = Cell::Bytes(bytes);
                    }
                }
            }
            self.values_with(&r, &mut |c, numeric| lobs.literal(c, numeric))
        };
        match self.opts.mode {
            ImportMode::InsertIgnore if !keys.is_empty() => rows
                .iter()
                .map(|r| {
                    let mut lobs = Lobs::default();
                    let v = values(r, &mut lobs);
                    let cond: Vec<String> = keys.iter().map(|&i| format!("{} = {}", cols[i], v[i])).collect();
                    lobs.wrap(format!(
                        "INSERT INTO {t} ({list}) SELECT {} FROM dual WHERE NOT EXISTS (SELECT 1 FROM {t} WHERE {})",
                        v.join(", "),
                        cond.join(" AND ")
                    ))
                })
                .collect(),
            ImportMode::Upsert if !keys.is_empty() => rows
                .iter()
                .map(|r| {
                    let mut lobs = Lobs::default();
                    let v = values(r, &mut lobs);
                    let source: Vec<String> = v.iter().zip(&cols).map(|(v, c)| format!("{v} AS {c}")).collect();
                    let on: Vec<String> = keys.iter().map(|&i| format!("d.{0} = s.{0}", cols[i])).collect();
                    let set: Vec<String> =
                        (0..cols.len()).filter(|i| !keys.contains(i)).map(|i| format!("d.{0} = s.{0}", cols[i])).collect();
                    let update = if set.is_empty() { String::new() } else { format!(" WHEN MATCHED THEN UPDATE SET {}", set.join(", ")) };
                    let from: Vec<String> = cols.iter().map(|c| format!("s.{c}")).collect();
                    lobs.wrap(format!(
                        "MERGE INTO {t} d USING (SELECT {} FROM dual) s ON ({}){update} WHEN NOT MATCHED THEN INSERT ({list}) VALUES ({})",
                        source.join(", "),
                        on.join(" AND "),
                        from.join(", ")
                    ))
                })
                .collect(),
            _ => {
                let mut lobs = Lobs::default();
                let mut inserts: Vec<String> =
                    rows.iter().map(|r| format!("INSERT INTO {t} ({list}) VALUES ({})", values(r, &mut lobs).join(", "))).collect();
                match inserts.len() {
                    1 => vec![lobs.wrap(inserts.remove(0))],
                    _ => vec![lobs.wrap_all(inserts)],
                }
            }
        }
    }

    /// Send rows as one unit; in a PostgreSQL transaction a savepoint keeps
    /// the transaction usable after an error.
    async fn send(&mut self, rows: &[Record]) -> Result<u64> {
        let savepoint = self.opts.transaction && self.dialect == Dialect::Postgres;
        if savepoint {
            exec(self.conn, "SAVEPOINT sv_import").await?;
        }
        let mut n = 0;
        let mut outcome = Ok(());
        self.blocks = 0;
        // SQL Server: switched around the statements, not in their batch,
        // where the `SET` would hide the row count.
        let identity = self.identity && self.dialect == Dialect::SqlServer;
        let counted_by_batch = self.dialect == Dialect::SqlServer && self.opts.mode == ImportMode::InsertIgnore;
        if identity {
            exec(self.conn, &format!("SET IDENTITY_INSERT {} ON", self.table)).await?;
        }
        for sql in self.statements(rows) {
            if sql.starts_with("DECLARE\n") {
                self.blocks += 1;
            }
            let done = match counted_by_batch {
                true => fetch(self.conn, &sql).await.map(|rs| rs.rows.first().and_then(|r| r[0].display().parse().ok()).unwrap_or(0)),
                false => exec(self.conn, &sql).await,
            };
            match done {
                Ok(a) => n += a,
                Err(e) => {
                    outcome = Err(e);
                    break;
                }
            }
        }
        if identity {
            let off = exec(self.conn, &format!("SET IDENTITY_INSERT {} OFF", self.table)).await;
            if outcome.is_ok() {
                off?;
            }
        }
        // A block reports no affected rows; a plain insert takes all or nothing.
        if self.dialect == Dialect::Oracle && outcome.is_ok() {
            if self.opts.mode == ImportMode::Insert {
                n = rows.len() as u64;
            } else {
                n += self.blocks as u64;
            }
        }
        if savepoint {
            let end = if outcome.is_ok() { "RELEASE SAVEPOINT sv_import" } else { "ROLLBACK TO SAVEPOINT sv_import" };
            exec(self.conn, end).await?;
        }
        outcome.map(|()| n)
    }

    fn written(&mut self, rows: &[Record], keep: &[usize]) {
        if !keep.is_empty() {
            self.report.keys.extend(rows.iter().map(|r| keep.iter().map(|&i| r.values.get(i).cloned().unwrap_or(Cell::Null)).collect()));
        }
    }

    fn error(&mut self, line: u64, message: String) {
        self.report.rows_failed += 1;
        if self.report.errors.len() < self.opts.max_errors {
            self.report.errors.push(ImportError { line, message });
        }
    }

    /// Write a batch, finding the failing rows. `false` = stop the import.
    async fn flush(&mut self, batch: &mut Vec<Record>, keep: &[usize]) -> bool {
        if batch.is_empty() {
            return true;
        }
        let rows = std::mem::take(batch);
        let stop = self.opts.transaction || self.opts.stop_on_error;
        match self.send(&rows).await {
            Ok(n) => {
                self.report.rows_affected += n;
                self.written(&rows, keep);
                true
            }
            Err(e) if rows.len() == 1 => {
                self.error(rows[0].line, e.to_string());
                !stop
            }
            Err(first) => {
                // Row by row to name the line. Several statements of the
                // batch may have succeeded already only without a savepoint,
                // and then the whole statement was rejected.
                let before = self.report.rows_failed;
                for r in &rows {
                    let one = std::slice::from_ref(r);
                    match self.send(one).await {
                        Ok(n) => {
                            self.report.rows_affected += n;
                            self.written(one, keep);
                        }
                        Err(e) => {
                            self.error(r.line, e.to_string());
                            if stop {
                                return false;
                            }
                        }
                    }
                }
                if self.report.rows_failed == before {
                    let line = rows[0].line;
                    self.report.errors.push(ImportError { line, message: format!("Batch starting here: {first}") });
                }
                true
            }
        }
    }
}

fn is_numeric_target(t: &str) -> bool {
    matches!(ColType::parse(t, None, None), ColType::Bool | ColType::Int | ColType::BigInt | ColType::Decimal(..) | ColType::Double)
        || t.to_ascii_lowercase().starts_with("bit")
}

/// Fill one table from `rows`. `source_columns` are the names of the rows'
/// values.
#[allow(clippy::too_many_arguments)]
pub async fn import_table(
    conn: &mut Connection,
    db: &str,
    job: &TargetTable,
    source_columns: &[String],
    mut rows: RowSource,
    opts: &ImportOptions,
    cancel: &CancelToken,
    progress: &mut (dyn FnMut(ImportProgress) + Send),
) -> Result<ImportReport> {
    conn.backslash_escapes().await?;
    let dialect = conn.dialect();
    let mut report = ImportReport { table: job.name.clone(), ..Default::default() };
    if !opts.mode.supported(dialect) {
        return Err(Error::invalid(format!("'{}' is not available on this server", opts.mode.label())));
    }
    let mut name = job.name.clone();
    let mut existing = conn.columns(db, &name).await?;
    if existing.is_empty() && dialect.new_name(&name) != name {
        name = dialect.new_name(&name);
        existing = conn.columns(db, &name).await?;
    }
    let table = dialect.qualified(db, &name);
    if !existing.is_empty() {
        match job.existing {
            Existing::Skip => {
                report.note = "Skipped: the table exists".into();
                return Ok(report);
            }
            Existing::Drop => {
                if job.create.is_empty() {
                    return Err(Error::invalid("There is no definition to recreate the table from"));
                }
                if opts.disable_fk_checks && dialect == Dialect::MySql {
                    exec(conn, "SET FOREIGN_KEY_CHECKS = 0").await?;
                }
                exec(conn, &format!("DROP TABLE {table}")).await?;
                existing = Vec::new();
            }
            Existing::Truncate | Existing::Append => {}
        }
    }
    if existing.is_empty() {
        if job.create.is_empty() {
            return Err(Error::invalid(format!("Table {db}.{} does not exist", job.name)));
        }
        conn.apply_ddl(&job.create).await?;
        report.created = true;
        existing = conn.columns(db, &name).await?;
        if existing.is_empty() {
            return Err(Error::invalid(format!("The statements did not create {db}.{}", job.name)));
        }
    }
    if job.structure_only {
        return Ok(report);
    }

    let writable: Vec<&ColumnInfo> = existing.iter().filter(|c| !c.is_generated()).collect();
    let mapping: Vec<(usize, String)> = match job.mapping.is_empty() {
        false => job.mapping.clone(),
        true => {
            let names: Vec<String> = writable.iter().map(|c| c.name.clone()).collect();
            auto_mapping(source_columns, &names, false).into_iter().enumerate().filter_map(|(i, t)| Some((i, t?))).collect()
        }
    };
    if mapping.is_empty() {
        return Err(Error::invalid("No columns are mapped for the import"));
    }
    let mut w = Writer {
        blocks: 0,
        dialect,
        table,
        columns: Vec::new(),
        source: Vec::new(),
        numeric: Vec::new(),
        binary: Vec::new(),
        empty_null: Vec::new(),
        no_offset: Vec::new(),
        key: conn.primary_key(db, &name).await?,
        identity: false,
        identity_column: None,
        overriding: false,
        max_bytes: crate::compare::sync::max_statement_bytes(conn).await,
        report,
        opts,
        conn,
    };
    for (source, target) in &mapping {
        let c = writable
            .iter()
            .find(|c| &c.name == target)
            .or_else(|| writable.iter().find(|c| c.name.eq_ignore_ascii_case(target)))
            .ok_or_else(|| Error::invalid(format!("Target column '{target}' does not exist or is generated")))?;
        if *source >= source_columns.len() {
            return Err(Error::invalid(format!("Source column #{} does not exist", source + 1)));
        }
        if w.columns.contains(&c.name) {
            return Err(Error::invalid(format!("Target column '{target}' is mapped more than once")));
        }
        let numeric = is_numeric_target(&c.column_type);
        w.columns.push(c.name.clone());
        w.source.push(*source);
        w.numeric.push(numeric);
        let kind = c.column_type.to_ascii_uppercase();
        w.binary.push(dialect == Dialect::Oracle && (kind.starts_with("BLOB") || kind.contains("RAW")));
        let typed = !matches!(ColType::parse(&c.column_type, None, None), ColType::Text(_) | ColType::LongText | ColType::Binary);
        w.empty_null.push(w.report.created && typed);
        w.no_offset.push(NoOffset::of(dialect, &c.column_type));
        let extra = c.extra.to_ascii_lowercase();
        if dialect == Dialect::SqlServer && extra.contains("auto_increment") {
            w.identity = true;
            w.identity_column = Some(c.name.clone());
        }
        w.overriding |= extra.contains("identity always");
    }

    let has_key = !w.key.is_empty() && w.key.iter().all(|k| w.columns.contains(k));
    if dialect == Dialect::SqlServer && opts.mode == ImportMode::Upsert && !has_key {
        return Err(Error::invalid("Insert or update needs a table with a primary key, and all its columns in the import"));
    }
    if opts.disable_fk_checks {
        match dialect {
            Dialect::MySql => exec(w.conn, "SET FOREIGN_KEY_CHECKS = 0").await.map(|_| ())?,
            Dialect::Sqlite => exec(w.conn, "PRAGMA foreign_keys = OFF").await.map(|_| ())?,
            _ => {}
        }
    }
    let (begin, commit, rollback) = crate::compare::sync::transaction_sql(dialect);
    if job.existing == Existing::Truncate && !w.report.created {
        // Inside the transaction, so that a failed import keeps the old rows.
        if opts.transaction {
            exec(w.conn, begin).await?;
        }
        let sql = match (dialect, opts.transaction) {
            // MySQL's TRUNCATE commits at once.
            (Dialect::Sqlite, _) | (Dialect::MySql | Dialect::Oracle, true) => format!("DELETE FROM {}", w.table),
            _ => format!("TRUNCATE TABLE {}", w.table),
        };
        exec(w.conn, &sql).await?;
    } else if opts.transaction {
        exec(w.conn, begin).await?;
    }

    let size = opts.batch_size.clamp(1, 1000);
    let mut batch = Vec::with_capacity(size);
    let mut stopped = false;
    let report_progress =
        |r: &ImportReport| ImportProgress { rows_read: r.rows_read, rows_affected: r.rows_affected, rows_failed: r.rows_failed };
    loop {
        if cancel.is_cancelled() {
            w.report.cancelled = true;
            break;
        }
        let record = match rows.next().await {
            Some(Ok(r)) => r,
            None => break,
            Some(Err(e)) => {
                let line = w.report.errors.last().map_or(0, |e| e.line);
                w.error(line, format!("Cannot read the source after row {}: {e}", w.report.rows_read));
                stopped = true;
                break;
            }
        };
        w.report.rows_read += 1;
        let needed = w.source.iter().max().map_or(0, |m| m + 1);
        if record.values.len() < needed {
            w.error(record.line, format!("Row has {} field(s), expected at least {needed}", record.values.len()));
            if opts.stop_on_error || opts.transaction {
                stopped = true;
                break;
            }
            continue;
        }
        batch.push(record);
        if batch.len() >= size {
            if !w.flush(&mut batch, &job.keep).await {
                stopped = true;
                break;
            }
            progress(report_progress(&w.report));
        }
    }
    if !stopped && !w.report.cancelled {
        stopped = !w.flush(&mut batch, &job.keep).await;
    }
    w.report.aborted = stopped;
    if opts.transaction {
        if w.report.aborted || w.report.cancelled || w.report.rows_failed > 0 {
            let _ = exec(w.conn, rollback).await;
            w.report.rolled_back = true;
            w.report.rows_affected = 0;
            w.report.keys.clear();
        } else {
            exec(w.conn, commit).await?;
        }
    }
    progress(report_progress(&w.report));
    Ok(w.report)
}

// ------------------------------------------------------------ source rows

/// What to do with the source rows after they were imported.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SourceAction {
    #[default]
    Keep,
    Delete,
    /// `UPDATE ... SET <this>`.
    Update(String),
}

/// Statements applying `action` to the rows with these key values.
/// `table` is already quoted.
pub fn source_action_sql(
    action: &SourceAction,
    table: &str,
    quote: impl Fn(&str) -> String,
    lit: impl Fn(&Cell) -> String,
    key: &[String],
    rows: &[Vec<Cell>],
) -> Vec<String> {
    let head = match action {
        SourceAction::Keep => return Vec::new(),
        SourceAction::Delete => format!("DELETE FROM {table}"),
        SourceAction::Update(set) => format!("UPDATE {table} SET {}", set.trim().trim_end_matches(';')),
    };
    if key.is_empty() {
        return Vec::new();
    }
    let one = |r: &Vec<Cell>| {
        let parts: Vec<String> = key.iter().zip(r).map(|(k, v)| format!("{} = {}", quote(k), lit(v))).collect();
        format!("({})", parts.join(" AND "))
    };
    rows.chunks(200).map(|c| format!("{head} WHERE {}", c.iter().map(one).collect::<Vec<_>>().join(" OR "))).collect()
}

/// Run the source action on a connected server, in one transaction.
pub async fn run_source_action(
    session: &Session,
    db: &str,
    table: &str,
    action: &SourceAction,
    key: &[String],
    rows: &[Vec<Cell>],
) -> Result<u64> {
    if session.profile().read_only {
        return Err(Error::invalid("The source connection is read-only"));
    }
    let mut conn = session.dedicated(0).await?;
    conn.backslash_escapes().await?;
    let d = conn.dialect();
    let sql = source_action_sql(action, &d.qualified(db, table), |k| d.quote_ident(k), |c| literal(d, c, false), key, rows);
    let (begin, commit, rollback) = crate::compare::sync::transaction_sql(d);
    exec(&mut conn, begin).await?;
    let mut n = 0;
    for s in sql {
        match exec(&mut conn, &s).await {
            Ok(a) => n += a,
            Err(e) => {
                let _ = exec(&mut conn, rollback).await;
                return Err(e);
            }
        }
    }
    exec(&mut conn, commit).await?;
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn detect(values: &[&str]) -> ColType {
        let mut d = Detector::default();
        values.iter().for_each(|v| d.add(&Cell::Text((*v).into())));
        d.finish()
    }

    #[test]
    fn detects_types() {
        assert_eq!(detect(&["1", "-20", ""]), ColType::Int);
        assert_eq!(detect(&["1", "3000000000"]), ColType::BigInt);
        assert_eq!(detect(&["1.5", "-20.25", "3"]), ColType::Decimal(4, 2));
        assert_eq!(detect(&["1e5", "2"]), ColType::Double);
        assert_eq!(detect(&["007"]), ColType::Text(10));
        assert_eq!(detect(&["2024-02-29"]), ColType::Date);
        assert_eq!(detect(&["2024-02-29", "2024-03-01 10:11:12.5"]), ColType::DateTime);
        assert_eq!(detect(&["23:59:00"]), ColType::Time);
        assert_eq!(detect(&["2024-02-30"]), ColType::Text(10));
        assert_eq!(detect(&["ü€ long string é"]), ColType::Text(20));
        assert_eq!(detect(&[""]), ColType::Text(255));
    }

    #[test]
    fn offsets_become_utc() {
        for (from, to) in [
            ("2026-12-21 16:39:44.191417+00", Some("2026-12-21 16:39:44.191417")),
            ("2026-01-01 03:00:00+05:30", Some("2025-12-31 21:30:00")),
            ("2026-01-01T03:00:00-0230", Some("2026-01-01 05:30:00")),
            ("2026-01-01T03:00:00Z", Some("2026-01-01 03:00:00")),
            ("2026-01-01 03:00:00.5 +01:00", Some("2026-01-01 02:00:00.500")),
            ("2026-01-01 03:00:00", None),
            ("2026-01-01", None),
            ("caf\u{e9} \u{e9}\u{e9}\u{e9}\u{e9} +01", None),
        ] {
            assert_eq!(to_utc(from).as_deref(), to, "{from}");
        }
        assert_eq!(NoOffset::of(Dialect::MySql, "datetime(6)"), NoOffset::Utc);
        assert_eq!(NoOffset::of(Dialect::MySql, "timestamp"), NoOffset::MySqlTimestamp);
        assert_eq!(NoOffset::of(Dialect::Postgres, "timestamp with time zone"), NoOffset::Keep);
        assert_eq!(NoOffset::of(Dialect::SqlServer, "datetimeoffset(7)"), NoOffset::Keep);
    }

    #[test]
    fn parses_types_of_all_engines() {
        assert_eq!(ColType::parse("int unsigned", None, None), ColType::BigInt);
        assert_eq!(ColType::parse("tinyint(1)", None, None), ColType::Bool);
        assert_eq!(ColType::parse("character varying(40)", None, None), ColType::Text(40));
        assert_eq!(ColType::parse("NUMERIC", Some(10), Some(2)), ColType::Decimal(10, 2));
        assert_eq!(ColType::parse("timestamp without time zone", None, None), ColType::DateTime);
        assert_eq!(ColType::parse("nvarchar(max)", None, None), ColType::LongText);
        assert_eq!(ColType::parse("geometry", None, None), ColType::LongText);
    }

    #[test]
    fn designs_new_tables() {
        let mut t = NewTable::detect(&["id".into(), "id".into(), "".into()], &[], Dialect::MySql);
        assert_eq!(t.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["id", "id_2", "column_3"]);
        t.columns[0] = NewColumn {
            name: "id".into(),
            data_type: "int".into(),
            unsigned: true,
            primary: true,
            auto_increment: true,
            ..Default::default()
        };
        t.columns[1].default = "'o''k'".into();
        let d = t.design("t", Dialect::MySql);
        let sql = crate::db::ddl::create_table_sql("db", &d).unwrap();
        assert!(sql.contains("`id` int unsigned NOT NULL AUTO_INCREMENT"), "{sql}");
        assert!(sql.contains("DEFAULT 'o\\'k'") || sql.contains("DEFAULT 'o''k'"), "{sql}");
        assert!(sql.contains("PRIMARY KEY (`id`)") && sql.ends_with("ENGINE=InnoDB"), "{sql}");
    }

    #[test]
    fn source_actions() {
        let q = |s: &str| format!("`{s}`");
        let l = |c: &Cell| c.to_sql_literal(true);
        let rows = vec![vec![Cell::Int(1)], vec![Cell::Int(2)]];
        assert_eq!(
            source_action_sql(&SourceAction::Delete, "`t`", q, l, &["id".into()], &rows),
            ["DELETE FROM `t` WHERE (`id` = 1) OR (`id` = 2)"]
        );
        assert!(source_action_sql(&SourceAction::Delete, "`t`", q, l, &[], &rows).is_empty());
        let up = source_action_sql(&SourceAction::Update("done = 1".into()), "`t`", q, l, &["id".into()], &rows[..1]);
        assert_eq!(up, ["UPDATE `t` SET done = 1 WHERE (`id` = 1)"]);
    }
}
