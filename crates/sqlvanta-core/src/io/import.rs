//! Import of CSV and JSON files into an existing table.
//!
//! * CSV is streamed row by row (memory use is one batch).
//! * JSON must be an array of objects (or of arrays), or JSON Lines; the
//!   whole file is parsed into memory.
//!
//! Rows are inserted with parameterised multi-row statements, so values are
//! never spliced into SQL text. Statements are kept under MySQL's limit of
//! 65,535 placeholders.

use std::io::Read;

use mysql_async::prelude::*;
use mysql_async::{Conn, Params, Value};
use serde::{Deserialize, Serialize};

use crate::db::meta;
use crate::db::CancelToken;
use crate::sql::{qualified, quote_ident};
use crate::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ImportFormat {
    Csv,
    Json,
}

impl ImportFormat {
    pub fn from_path(path: &str) -> Option<ImportFormat> {
        match path.rsplit('.').next()?.to_ascii_lowercase().as_str() {
            "csv" | "tsv" | "txt" => Some(ImportFormat::Csv),
            "json" | "jsonl" | "ndjson" => Some(ImportFormat::Json),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ImportMode {
    /// `INSERT` (a duplicate key is an error).
    Insert,
    /// `INSERT IGNORE` (duplicates and bad values are skipped with a warning).
    InsertIgnore,
    /// `REPLACE` (deletes the old row, then inserts).
    Replace,
    /// `INSERT ... ON DUPLICATE KEY UPDATE` all imported columns.
    Upsert,
}

impl ImportMode {
    pub const ALL: [ImportMode; 4] = [
        ImportMode::Insert,
        ImportMode::InsertIgnore,
        ImportMode::Replace,
        ImportMode::Upsert,
    ];
    pub fn label(self) -> &'static str {
        match self {
            ImportMode::Insert => "Insert",
            ImportMode::InsertIgnore => "Insert, ignore duplicates",
            ImportMode::Replace => "Replace existing rows",
            ImportMode::Upsert => "Insert or update (upsert)",
        }
    }
}

/// A column of the source file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SourceRef {
    /// CSV header name or JSON key.
    Name(String),
    /// Zero-based position.
    Index(usize),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnMap {
    pub source: SourceRef,
    pub target: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportOptions {
    pub format: ImportFormat,
    pub csv_delimiter: char,
    pub csv_quote: char,
    /// CSV: the first row holds the column names.
    pub has_header: bool,
    /// Fields equal to this text become NULL (`None` = never).
    pub null_token: Option<String>,
    /// Treat empty fields as NULL too.
    pub empty_as_null: bool,
    /// Data rows to skip after the header.
    pub skip_rows: usize,
    /// Rows per `INSERT` statement.
    pub batch_size: usize,
    pub mode: ImportMode,
    /// Run the whole import in one transaction; any error rolls everything
    /// back.
    pub transaction: bool,
    /// Stop at the first failing row / batch. Ignored (always true) with
    /// `transaction`.
    pub stop_on_error: bool,
    /// Disable foreign key checks while importing.
    pub disable_fk_checks: bool,
    /// Column mapping. `None` = automatic (by name, else by position).
    pub mapping: Option<Vec<ColumnMap>>,
    /// Maximum number of individual errors kept in the report.
    pub max_errors: usize,
}

impl Default for ImportOptions {
    fn default() -> Self {
        Self {
            format: ImportFormat::Csv,
            csv_delimiter: ',',
            csv_quote: '"',
            has_header: true,
            null_token: Some("NULL".into()),
            empty_as_null: false,
            skip_rows: 0,
            batch_size: 500,
            mode: ImportMode::Insert,
            transaction: false,
            stop_on_error: true,
            disable_fk_checks: false,
            mapping: None,
            max_errors: 100,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportPreview {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Option<String>>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportError {
    /// 1-based data row (after the header and skipped rows).
    pub row: u64,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportProgress {
    pub rows_read: u64,
    pub rows_affected: u64,
    pub rows_failed: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportReport {
    /// Data rows read from the file (after skipping).
    pub rows_read: u64,
    /// Rows reported as affected by the server.
    pub rows_affected: u64,
    /// Rows that could not be imported.
    pub rows_failed: u64,
    /// The first errors (see `ImportOptions::max_errors`).
    pub errors: Vec<ImportError>,
    /// Source columns that were not imported.
    pub ignored_columns: Vec<String>,
    /// `(source, target)` pairs actually used.
    pub mapping: Vec<(String, String)>,
    /// The import was undone (transaction mode with an error or cancel).
    pub rolled_back: bool,
    pub aborted: bool,
    pub cancelled: bool,
}

impl ImportReport {
    pub fn ok(&self) -> bool {
        self.rows_failed == 0 && !self.aborted && !self.cancelled
    }
}

// ------------------------------------------------------------ reading

type Record = Vec<Option<String>>;

struct Records {
    columns: Vec<String>,
    next: Box<dyn FnMut() -> Result<Option<Record>> + Send>,
}

fn ascii_byte(c: char, what: &str) -> Result<u8> {
    if c.is_ascii() && c != '\n' && c != '\r' {
        Ok(c as u8)
    } else {
        Err(Error::invalid(format!("The CSV {what} must be a single ASCII character")))
    }
}

fn open_csv(reader: impl Read + Send + 'static, opts: &ImportOptions) -> Result<Records> {
    let mut rdr = csv::ReaderBuilder::new()
        .has_headers(false)
        .flexible(true)
        .delimiter(ascii_byte(opts.csv_delimiter, "delimiter")?)
        .quote(ascii_byte(opts.csv_quote, "quote character")?)
        .from_reader(reader);
    let null_token = opts.null_token.clone();
    let empty_null = opts.empty_as_null;
    let to_record = move |r: &csv::ByteRecord, first: bool| -> Record {
        r.iter()
            .enumerate()
            .map(|(i, f)| {
                let mut s = String::from_utf8_lossy(f).into_owned();
                if first && i == 0 {
                    if let Some(stripped) = s.strip_prefix('\u{feff}') {
                        s = stripped.to_string();
                    }
                }
                if null_token.as_deref() == Some(s.as_str()) || (empty_null && s.is_empty()) {
                    None
                } else {
                    Some(s)
                }
            })
            .collect()
    };
    let mut buf = csv::ByteRecord::new();
    let mut pending: Option<Record> = None;
    let mut columns = Vec::new();
    let mut first_done = false;
    if rdr.read_byte_record(&mut buf)? {
        let rec = {
            // The header is never subject to NULL conversion.
            let raw: Vec<String> = buf.iter().map(|f| String::from_utf8_lossy(f).into_owned()).collect();
            let mut raw = raw;
            if let Some(f) = raw.first_mut() {
                if let Some(s) = f.strip_prefix('\u{feff}') {
                    *f = s.to_string();
                }
            }
            raw
        };
        first_done = true;
        if opts.has_header {
            columns = rec;
        } else {
            columns = (1..=rec.len()).map(|i| format!("Column {i}")).collect();
            pending = Some(to_record(&buf, true));
        }
    }
    let _ = first_done;
    let mut skip = opts.skip_rows;
    let ncols_hint = columns.len();
    let next = move || -> Result<Option<Record>> {
        loop {
            let rec = if let Some(p) = pending.take() {
                p
            } else if rdr.read_byte_record(&mut buf)? {
                to_record(&buf, false)
            } else {
                return Ok(None);
            };
            if skip > 0 {
                skip -= 1;
                continue;
            }
            let _ = ncols_hint;
            return Ok(Some(rec));
        }
    };
    Ok(Records {
        columns,
        next: Box::new(next),
    })
}

fn json_scalar(v: &serde_json::Value) -> Option<String> {
    use serde_json::Value as J;
    match v {
        J::Null => None,
        J::Bool(b) => Some(if *b { "1" } else { "0" }.to_string()),
        J::Number(n) => Some(n.to_string()),
        J::String(s) => Some(s.clone()),
        other => Some(other.to_string()),
    }
}

fn open_json(reader: impl Read + Send + 'static, opts: &ImportOptions) -> Result<Records> {
    let mut items: Vec<serde_json::Value> = Vec::new();
    for v in serde_json::Deserializer::from_reader(reader).into_iter::<serde_json::Value>() {
        match v? {
            serde_json::Value::Array(a) => items.extend(a),
            other => items.push(other),
        }
    }
    let mut columns: Vec<String> = Vec::new();
    let mut width = 0;
    for it in &items {
        match it {
            serde_json::Value::Object(m) => {
                for k in m.keys() {
                    if !columns.contains(k) {
                        columns.push(k.clone());
                    }
                }
            }
            serde_json::Value::Array(a) => width = width.max(a.len()),
            _ => return Err(Error::invalid("JSON rows must be objects or arrays")),
        }
    }
    if columns.is_empty() {
        columns = (1..=width).map(|i| format!("Column {i}")).collect();
    }
    let cols = columns.clone();
    let mut it = items.into_iter().skip(opts.skip_rows);
    let next = move || -> Result<Option<Record>> {
        Ok(it.next().map(|v| match v {
            serde_json::Value::Object(m) => cols.iter().map(|c| m.get(c).and_then(json_scalar)).collect(),
            serde_json::Value::Array(a) => {
                let mut r: Record = a.iter().map(json_scalar).collect();
                r.resize(cols.len(), None);
                r
            }
            _ => Vec::new(),
        }))
    };
    Ok(Records {
        columns,
        next: Box::new(next),
    })
}

fn open_records(reader: impl Read + Send + 'static, opts: &ImportOptions) -> Result<Records> {
    match opts.format {
        ImportFormat::Csv => open_csv(reader, opts),
        ImportFormat::Json => open_json(reader, opts),
    }
}

/// Read the column names and the first `max_rows` rows, to let the user map
/// columns before importing.
pub fn preview(reader: impl Read + Send + 'static, opts: &ImportOptions, max_rows: usize) -> Result<ImportPreview> {
    let mut rec = open_records(reader, opts)?;
    let mut rows = Vec::new();
    while rows.len() < max_rows {
        match (rec.next)()? {
            Some(r) => rows.push(r),
            None => break,
        }
    }
    Ok(ImportPreview {
        columns: rec.columns,
        rows,
    })
}

// ------------------------------------------------------------- import

struct Plan {
    /// Index of the source column per imported column.
    source_idx: Vec<usize>,
    targets: Vec<String>,
    ignored: Vec<String>,
    mapping: Vec<(String, String)>,
}

fn build_plan(
    source_cols: &[String],
    table_cols: &[meta::ColumnInfo],
    opts: &ImportOptions,
) -> Result<Plan> {
    let writable: Vec<&meta::ColumnInfo> = table_cols.iter().filter(|c| !c.is_generated()).collect();
    let find_target = |name: &str| -> Result<String> {
        writable
            .iter()
            .find(|c| c.name == name)
            .or_else(|| writable.iter().find(|c| c.name.eq_ignore_ascii_case(name)))
            .map(|c| c.name.clone())
            .ok_or_else(|| Error::invalid(format!("Target column '{name}' does not exist or is generated")))
    };
    let mut source_idx = Vec::new();
    let mut targets = Vec::new();
    if let Some(map) = &opts.mapping {
        for m in map {
            let idx = match &m.source {
                SourceRef::Index(i) => {
                    if *i >= source_cols.len() {
                        return Err(Error::invalid(format!(
                            "Source column #{} does not exist (the file has {})",
                            i + 1,
                            source_cols.len()
                        )));
                    }
                    *i
                }
                SourceRef::Name(n) => source_cols
                    .iter()
                    .position(|c| c == n)
                    .or_else(|| source_cols.iter().position(|c| c.eq_ignore_ascii_case(n)))
                    .ok_or_else(|| Error::invalid(format!("Source column '{n}' not found in the file")))?,
            };
            source_idx.push(idx);
            targets.push(find_target(&m.target)?);
        }
    } else if opts.format == ImportFormat::Csv && !opts.has_header {
        for (i, c) in writable.iter().enumerate().take(source_cols.len()) {
            source_idx.push(i);
            targets.push(c.name.clone());
        }
    } else {
        for (i, s) in source_cols.iter().enumerate() {
            if let Some(c) = writable
                .iter()
                .find(|c| c.name == *s)
                .or_else(|| writable.iter().find(|c| c.name.eq_ignore_ascii_case(s)))
            {
                if !targets.contains(&c.name) {
                    source_idx.push(i);
                    targets.push(c.name.clone());
                }
            }
        }
        if targets.is_empty() {
            return Err(Error::invalid(
                "None of the file's columns match a column of the table; map the columns manually",
            ));
        }
    }
    if targets.is_empty() {
        return Err(Error::invalid("No columns are mapped for the import"));
    }
    let mut seen = std::collections::HashSet::new();
    for t in &targets {
        if !seen.insert(t.to_lowercase()) {
            return Err(Error::invalid(format!("Target column '{t}' is mapped more than once")));
        }
    }
    let ignored = source_cols
        .iter()
        .enumerate()
        .filter(|(i, _)| !source_idx.contains(i))
        .map(|(_, c)| c.clone())
        .collect();
    let mapping = source_idx
        .iter()
        .zip(&targets)
        .map(|(i, t)| (source_cols[*i].clone(), t.clone()))
        .collect();
    Ok(Plan {
        source_idx,
        targets,
        ignored,
        mapping,
    })
}

fn statement(db: &str, table: &str, cols: &[String], rows: usize, mode: ImportMode) -> String {
    let verb = match mode {
        ImportMode::Insert | ImportMode::Upsert => "INSERT INTO",
        ImportMode::InsertIgnore => "INSERT IGNORE INTO",
        ImportMode::Replace => "REPLACE INTO",
    };
    let row = format!("({})", vec!["?"; cols.len()].join(","));
    let mut sql = format!(
        "{verb} {} ({}) VALUES {}",
        qualified(db, table),
        cols.iter().map(|c| quote_ident(c)).collect::<Vec<_>>().join(","),
        vec![row.as_str(); rows].join(",")
    );
    if mode == ImportMode::Upsert {
        let upd = cols
            .iter()
            .map(|c| format!("{0} = VALUES({0})", quote_ident(c)))
            .collect::<Vec<_>>()
            .join(", ");
        sql.push_str(&format!(" ON DUPLICATE KEY UPDATE {upd}"));
    }
    sql
}

struct Ctx<'a> {
    conn: &'a mut Conn,
    db: &'a str,
    table: &'a str,
    targets: &'a [String],
    opts: &'a ImportOptions,
    report: ImportReport,
}

impl Ctx<'_> {
    fn error(&mut self, row: u64, message: String) {
        self.report.rows_failed += 1;
        if self.report.errors.len() < self.opts.max_errors {
            self.report.errors.push(ImportError { row, message });
        }
    }

    async fn exec(&mut self, rows: &[(u64, Vec<Value>)]) -> Result<u64> {
        let sql = statement(self.db, self.table, self.targets, rows.len(), self.opts.mode);
        let params: Vec<Value> = rows.iter().flat_map(|(_, v)| v.iter().cloned()).collect();
        self.conn.exec_drop(sql, Params::Positional(params)).await?;
        Ok(self.conn.affected_rows())
    }

    /// Insert a batch. Returns `false` when the import must stop.
    async fn flush(&mut self, batch: &mut Vec<(u64, Vec<Value>)>) -> Result<bool> {
        if batch.is_empty() {
            return Ok(true);
        }
        let rows = std::mem::take(batch);
        match self.exec(&rows).await {
            Ok(n) => {
                self.report.rows_affected += n;
                Ok(true)
            }
            Err(e) => {
                if e.is_connection_lost() {
                    return Err(e);
                }
                if self.opts.transaction || self.opts.stop_on_error {
                    // The batch statement is atomic: all of its rows failed.
                    let first = rows.first().map(|r| r.0).unwrap_or(0);
                    let msg = if rows.len() > 1 {
                        format!("{e} (batch of {} rows starting at row {first})", rows.len())
                    } else {
                        e.to_string()
                    };
                    self.report.rows_failed += rows.len().saturating_sub(1) as u64;
                    self.error(first, msg);
                    return Ok(false);
                }
                // Isolate the failing rows.
                if rows.len() == 1 {
                    self.error(rows[0].0, e.to_string());
                } else {
                    for r in rows {
                        match self.exec(std::slice::from_ref(&r)).await {
                            Ok(n) => self.report.rows_affected += n,
                            Err(e2) => {
                                if e2.is_connection_lost() {
                                    return Err(e2);
                                }
                                self.error(r.0, e2.to_string());
                            }
                        }
                    }
                }
                Ok(true)
            }
        }
    }
}

/// Import rows from `reader` into `db`.`table`.
pub async fn import(
    conn: &mut Conn,
    db: &str,
    table: &str,
    reader: impl Read + Send + 'static,
    opts: &ImportOptions,
    progress: &mut (dyn FnMut(ImportProgress) + Send),
    cancel: &CancelToken,
) -> Result<ImportReport> {
    let table_cols = meta::columns(conn, db, table).await?;
    if table_cols.is_empty() {
        return Err(Error::invalid(format!("Table {db}.{table} does not exist")));
    }
    let mut records = open_records(reader, opts)?;
    let plan = build_plan(&records.columns, &table_cols, opts)?;
    let ncols = plan.targets.len();
    let per_stmt = opts.batch_size.clamp(1, (65_535 / ncols).max(1));

    let mut ctx = Ctx {
        conn,
        db,
        table,
        targets: &plan.targets,
        opts,
        report: ImportReport {
            ignored_columns: plan.ignored.clone(),
            mapping: plan.mapping.clone(),
            ..Default::default()
        },
    };
    if opts.disable_fk_checks {
        ctx.conn.query_drop("SET FOREIGN_KEY_CHECKS = 0").await?;
    }
    if opts.transaction {
        ctx.conn.query_drop("START TRANSACTION").await?;
    }

    let mut batch: Vec<(u64, Vec<Value>)> = Vec::with_capacity(per_stmt);
    let mut stop = false;
    let mut outcome: Result<()> = Ok(());
    loop {
        if cancel.is_cancelled() {
            ctx.report.cancelled = true;
            break;
        }
        let rec = match (records.next)() {
            Ok(Some(r)) => r,
            Ok(None) => break,
            Err(e) => {
                ctx.report.aborted = true;
                ctx.error(ctx.report.rows_read + 1, format!("Cannot read the file: {e}"));
                stop = true;
                break;
            }
        };
        ctx.report.rows_read += 1;
        let rownum = ctx.report.rows_read;
        let needed = plan.source_idx.iter().copied().max().map(|m| m + 1).unwrap_or(0);
        if rec.len() < needed {
            ctx.error(rownum, format!("Row has {} field(s), expected at least {needed}", rec.len()));
            if opts.stop_on_error || opts.transaction {
                stop = true;
                break;
            }
            continue;
        }
        let values: Vec<Value> = plan
            .source_idx
            .iter()
            .map(|&i| match &rec[i] {
                Some(s) => Value::Bytes(s.clone().into_bytes()),
                None => Value::NULL,
            })
            .collect();
        batch.push((rownum, values));
        if batch.len() >= per_stmt {
            match ctx.flush(&mut batch).await {
                Ok(true) => {}
                Ok(false) => {
                    stop = true;
                    break;
                }
                Err(e) => {
                    outcome = Err(e);
                    break;
                }
            }
            progress(ImportProgress {
                rows_read: ctx.report.rows_read,
                rows_affected: ctx.report.rows_affected,
                rows_failed: ctx.report.rows_failed,
            });
        }
    }
    if outcome.is_ok() && !stop && !ctx.report.cancelled {
        match ctx.flush(&mut batch).await {
            Ok(true) => {}
            Ok(false) => stop = true,
            Err(e) => outcome = Err(e),
        }
    }
    outcome?;
    if stop {
        ctx.report.aborted = true;
    }
    if opts.transaction {
        if ctx.report.aborted || ctx.report.cancelled || ctx.report.rows_failed > 0 {
            let _ = ctx.conn.query_drop("ROLLBACK").await;
            ctx.report.rolled_back = true;
            ctx.report.rows_affected = 0;
        } else {
            ctx.conn.query_drop("COMMIT").await?;
        }
    }
    if opts.disable_fk_checks {
        let _ = ctx.conn.query_drop("SET FOREIGN_KEY_CHECKS = 1").await;
    }
    progress(ImportProgress {
        rows_read: ctx.report.rows_read,
        rows_affected: ctx.report.rows_affected,
        rows_failed: ctx.report.rows_failed,
    });
    Ok(ctx.report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn csv_opts() -> ImportOptions {
        ImportOptions::default()
    }

    #[test]
    fn csv_preview_with_header_and_null() {
        let data = "\u{feff}id,name\n1,Alice\n2,NULL\n3,\"x,\ny\"\n";
        let p = preview(Cursor::new(data.as_bytes().to_vec()), &csv_opts(), 10).unwrap();
        assert_eq!(p.columns, ["id", "name"]);
        assert_eq!(p.rows.len(), 3);
        assert_eq!(p.rows[1], [Some("2".into()), None]);
        assert_eq!(p.rows[2][1].as_deref(), Some("x,\ny"));
    }

    #[test]
    fn csv_skip_rows_and_no_header() {
        let mut o = csv_opts();
        o.has_header = false;
        o.skip_rows = 1;
        o.csv_delimiter = ';';
        let p = preview(Cursor::new(b"a;b\n1;2\n3;4\n".to_vec()), &o, 10).unwrap();
        assert_eq!(p.columns, ["Column 1", "Column 2"]);
        assert_eq!(p.rows.len(), 2);
        assert_eq!(p.rows[0][0].as_deref(), Some("1"));
        o.has_header = true;
        o.skip_rows = 1;
        let p = preview(Cursor::new(b"a;b\n1;2\n3;4\n".to_vec()), &o, 10).unwrap();
        assert_eq!(p.columns, ["a", "b"]);
        assert_eq!(p.rows.len(), 1);
    }

    #[test]
    fn json_objects_and_lines() {
        let mut o = csv_opts();
        o.format = ImportFormat::Json;
        let data = br#"[{"id":1,"n":"a"},{"id":2,"extra":true,"n":null}]"#;
        let p = preview(Cursor::new(data.to_vec()), &o, 10).unwrap();
        assert_eq!(p.columns, ["id", "n", "extra"]);
        assert_eq!(p.rows[1], [Some("2".into()), None, Some("1".into())]);
        let lines = b"{\"a\":1}\n{\"a\":2.5}\n";
        let p = preview(Cursor::new(lines.to_vec()), &o, 10).unwrap();
        assert_eq!(p.rows.len(), 2);
        assert_eq!(p.rows[1][0].as_deref(), Some("2.5"));
        assert!(preview(Cursor::new(b"[1,2]".to_vec()), &o, 10).is_err());
    }

    fn col(name: &str) -> meta::ColumnInfo {
        meta::ColumnInfo {
            name: name.into(),
            ..Default::default()
        }
    }

    #[test]
    fn plan_by_name_and_position() {
        let table = vec![col("id"), col("Name"), col("age")];
        let o = csv_opts();
        let p = build_plan(&["name".into(), "zzz".into(), "id".into()], &table, &o).unwrap();
        assert_eq!(p.targets, ["Name", "id"]);
        assert_eq!(p.source_idx, [0, 2]);
        assert_eq!(p.ignored, ["zzz"]);
        assert!(build_plan(&["q".into()], &table, &o).is_err());

        let mut o2 = csv_opts();
        o2.has_header = false;
        let p = build_plan(&["Column 1".into(), "Column 2".into()], &table, &o2).unwrap();
        assert_eq!(p.targets, ["id", "Name"]);

        let mut o3 = csv_opts();
        o3.mapping = Some(vec![
            ColumnMap { source: SourceRef::Index(1), target: "AGE".into() },
            ColumnMap { source: SourceRef::Name("a".into()), target: "id".into() },
        ]);
        let p = build_plan(&["a".into(), "b".into()], &table, &o3).unwrap();
        assert_eq!(p.targets, ["age", "id"]);
        assert_eq!(p.source_idx, [1, 0]);
        o3.mapping = Some(vec![ColumnMap { source: SourceRef::Index(5), target: "id".into() }]);
        assert!(build_plan(&["a".into()], &table, &o3).is_err());
    }

    #[test]
    fn statements() {
        let cols = vec!["a".to_string(), "b".to_string()];
        assert_eq!(
            statement("d", "t", &cols, 2, ImportMode::InsertIgnore),
            "INSERT IGNORE INTO `d`.`t` (`a`,`b`) VALUES (?,?),(?,?)"
        );
        assert!(statement("d", "t", &cols, 1, ImportMode::Upsert)
            .ends_with("ON DUPLICATE KEY UPDATE `a` = VALUES(`a`), `b` = VALUES(`b`)"));
        assert!(statement("d", "t", &cols, 1, ImportMode::Replace).starts_with("REPLACE INTO"));
    }

    #[test]
    fn format_detection() {
        assert_eq!(ImportFormat::from_path("a.CSV"), Some(ImportFormat::Csv));
        assert_eq!(ImportFormat::from_path("a.jsonl"), Some(ImportFormat::Json));
        assert_eq!(ImportFormat::from_path("a.xlsx"), None);
    }
}
