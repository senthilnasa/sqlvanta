//! Export of result sets, tables and queries to files.
//!
//! Formats: CSV, JSON (array of objects), JSON Lines, SQL `INSERT`s,
//! Markdown, HTML and XLSX. Everything except XLSX streams row by row;
//! XLSX is assembled in memory and written at the end (Excel's limit of
//! 1,048,575 data rows is enforced).
//!
//! Binary values (BLOB, BINARY, BIT) are written as `0xHEX` in text formats,
//! as base64 in JSON and as `X'..'` literals in SQL.

use std::io::Write;

use mysql_async::prelude::*;
use mysql_async::Conn;
use serde::{Deserialize, Serialize};

use crate::db::value::{Cell, ColumnMeta};
use crate::db::{CancelToken, ResultSet};
use crate::sql::{qualified, quote_ident};
use crate::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ExportFormat {
    Csv,
    Json,
    JsonLines,
    Sql,
    Markdown,
    Html,
    Xlsx,
}

impl ExportFormat {
    pub const ALL: [ExportFormat; 7] = [
        ExportFormat::Csv,
        ExportFormat::Json,
        ExportFormat::JsonLines,
        ExportFormat::Sql,
        ExportFormat::Markdown,
        ExportFormat::Html,
        ExportFormat::Xlsx,
    ];

    pub fn label(self) -> &'static str {
        match self {
            ExportFormat::Csv => "CSV",
            ExportFormat::Json => "JSON",
            ExportFormat::JsonLines => "JSON Lines",
            ExportFormat::Sql => "SQL INSERT statements",
            ExportFormat::Markdown => "Markdown table",
            ExportFormat::Html => "HTML table",
            ExportFormat::Xlsx => "Excel (XLSX)",
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            ExportFormat::Csv => "csv",
            ExportFormat::Json => "json",
            ExportFormat::JsonLines => "jsonl",
            ExportFormat::Sql => "sql",
            ExportFormat::Markdown => "md",
            ExportFormat::Html => "html",
            ExportFormat::Xlsx => "xlsx",
        }
    }

    /// Guess the format from a file name.
    pub fn from_path(path: &str) -> Option<ExportFormat> {
        let ext = path.rsplit('.').next()?.to_ascii_lowercase();
        Self::ALL.into_iter().find(|f| f.extension() == ext || (ext == "ndjson" && *f == ExportFormat::JsonLines))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportOptions {
    pub format: ExportFormat,
    /// CSV field delimiter (single ASCII character).
    pub csv_delimiter: char,
    /// CSV quote character (single ASCII character).
    pub csv_quote: char,
    /// CSV: write a UTF-8 byte order mark (helps Excel detect UTF-8).
    pub csv_bom: bool,
    /// CSV / Markdown / HTML / XLSX: write the column names.
    pub header: bool,
    /// Text written for NULL in CSV, Markdown and HTML.
    pub null_text: String,
    /// SQL: table name used in the `INSERT` statements.
    pub sql_table: String,
    /// SQL: schema qualifier (optional).
    pub sql_schema: Option<String>,
    /// SQL: rows per `INSERT`.
    pub sql_rows_per_insert: usize,
    /// HTML title / XLSX sheet name.
    pub title: String,
}

impl Default for ExportOptions {
    fn default() -> Self {
        Self {
            format: ExportFormat::Csv,
            csv_delimiter: ',',
            csv_quote: '"',
            csv_bom: false,
            header: true,
            null_text: "NULL".into(),
            sql_table: "export".into(),
            sql_schema: None,
            sql_rows_per_insert: 100,
            title: "Export".into(),
        }
    }
}

impl ExportOptions {
    pub fn new(format: ExportFormat) -> Self {
        Self {
            format,
            ..Default::default()
        }
    }
}

const XLSX_MAX_ROWS: u64 = 1_048_575;

/// Text of a cell for the text based formats.
fn cell_text(c: &Cell, null_text: &str) -> String {
    match c {
        Cell::Null => null_text.to_string(),
        Cell::Bytes(b) => {
            let mut s = String::with_capacity(b.len() * 2 + 2);
            s.push_str("0x");
            for x in b {
                s.push_str(&format!("{x:02X}"));
            }
            s
        }
        other => other.as_text().unwrap_or_default(),
    }
}

fn html_escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            c => o.push(c),
        }
    }
    o
}

fn md_escape(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('|', "\\|")
        .replace("\r\n", "<br>")
        .replace(['\n', '\r'], "<br>")
}

/// Shared byte buffer that the CSV writer fills and the exporter drains.
#[derive(Clone, Default)]
struct SharedBuf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl Write for SharedBuf {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

enum State {
    Csv(Box<csv::Writer<SharedBuf>>, SharedBuf),
    Plain,
    Xlsx(Box<rust_xlsxwriter::Workbook>),
}

/// Row-at-a-time writer used by every export entry point.
struct Exporter<'a> {
    opts: &'a ExportOptions,
    out: &'a mut (dyn Write + Send),
    cols: Vec<ColumnMeta>,
    state: State,
    rows: u64,
    pending_in_stmt: usize,
    first_json: bool,
    started: bool,
    insert_head: String,
}

fn ascii_byte(c: char, what: &str) -> Result<u8> {
    if c.is_ascii() && c != '\n' && c != '\r' {
        Ok(c as u8)
    } else {
        Err(Error::invalid(format!("The CSV {what} must be a single ASCII character")))
    }
}

impl<'a> Exporter<'a> {
    fn new(opts: &'a ExportOptions, out: &'a mut (dyn Write + Send), cols: Vec<ColumnMeta>) -> Result<Self> {
        let state = match opts.format {
            ExportFormat::Csv => {
                let buf = SharedBuf::default();
                State::Csv(
                    Box::new(csv::WriterBuilder::new()
                        .delimiter(ascii_byte(opts.csv_delimiter, "delimiter")?)
                        .quote(ascii_byte(opts.csv_quote, "quote character")?)
                        .terminator(csv::Terminator::Any(b'\n'))
                        .from_writer(buf.clone())),
                    buf,
                )
            }
            ExportFormat::Xlsx => State::Xlsx(Box::new(rust_xlsxwriter::Workbook::new())),
            _ => State::Plain,
        };
        let table = match &opts.sql_schema {
            Some(s) if !s.is_empty() => qualified(s, &opts.sql_table),
            _ => quote_ident(&opts.sql_table),
        };
        let insert_head = format!(
            "INSERT INTO {table} ({}) VALUES\n",
            cols.iter().map(|c| quote_ident(&c.name)).collect::<Vec<_>>().join(", ")
        );
        Ok(Self {
            opts,
            out,
            cols,
            state,
            rows: 0,
            pending_in_stmt: 0,
            first_json: true,
            started: false,
            insert_head,
        })
    }

    fn flush_csv(&mut self) -> Result<()> {
        if let State::Csv(w, shared) = &mut self.state {
            w.flush()?;
            let buf = std::mem::take(&mut *shared.0.lock().unwrap());
            self.out.write_all(&buf)?;
        }
        Ok(())
    }

    fn begin(&mut self) -> Result<()> {
        self.started = true;
        let names: Vec<String> = self.cols.iter().map(|c| c.name.clone()).collect();
        match self.opts.format {
            ExportFormat::Csv => {
                if self.opts.csv_bom {
                    self.out.write_all(&[0xEF, 0xBB, 0xBF])?;
                }
                if self.opts.header {
                    if let State::Csv(w, _) = &mut self.state {
                        w.write_record(&names)?;
                    }
                    self.flush_csv()?;
                }
            }
            ExportFormat::Json => self.out.write_all(b"[")?,
            ExportFormat::JsonLines => {}
            ExportFormat::Sql => {
                writeln!(self.out, "-- SQLvanta export of {}", self.opts.sql_table)?;
            }
            ExportFormat::Markdown => {
                if self.opts.header {
                    let head: Vec<String> = names.iter().map(|n| md_escape(n)).collect();
                    writeln!(self.out, "| {} |", head.join(" | "))?;
                    writeln!(self.out, "|{}|", vec![" --- "; names.len()].join("|"))?;
                }
            }
            ExportFormat::Html => {
                writeln!(
                    self.out,
                    "<!DOCTYPE html>\n<html>\n<head>\n<meta charset=\"utf-8\">\n<title>{t}</title>\n<style>\
                     table{{border-collapse:collapse;font-family:sans-serif;font-size:13px}}\
                     th,td{{border:1px solid #bbb;padding:4px 8px;text-align:left;vertical-align:top}}\
                     th{{background:#eee}}td.null{{color:#999;font-style:italic}}\
                     </style>\n</head>\n<body>\n<table>",
                    t = html_escape(&self.opts.title)
                )?;
                if self.opts.header {
                    write!(self.out, "<thead><tr>")?;
                    for n in &names {
                        write!(self.out, "<th>{}</th>", html_escape(n))?;
                    }
                    writeln!(self.out, "</tr></thead>")?;
                }
                writeln!(self.out, "<tbody>")?;
            }
            ExportFormat::Xlsx => {
                if let State::Xlsx(wb) = &mut self.state {
                    let ws = wb.add_worksheet();
                    let name: String = self
                        .opts
                        .title
                        .chars()
                        .filter(|c| !"[]:*?/\\".contains(*c))
                        .take(31)
                        .collect();
                    if !name.is_empty() {
                        ws.set_name(&name).map_err(xlsx_err)?;
                    }
                    if self.opts.header {
                        let bold = rust_xlsxwriter::Format::new().set_bold();
                        for (i, n) in names.iter().enumerate() {
                            ws.write_string_with_format(0, i as u16, n.as_str(), &bold).map_err(xlsx_err)?;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn row(&mut self, cells: &[Cell]) -> Result<()> {
        if !self.started {
            self.begin()?;
        }
        let null_text = self.opts.null_text.clone();
        match self.opts.format {
            ExportFormat::Csv => {
                let rec: Vec<String> = cells.iter().map(|c| cell_text(c, &null_text)).collect();
                if let State::Csv(w, _) = &mut self.state {
                    w.write_record(&rec)?;
                }
                self.flush_csv()?;
            }
            ExportFormat::Json | ExportFormat::JsonLines => {
                let mut s = String::new();
                s.push('{');
                for (i, (c, m)) in cells.iter().zip(&self.cols).enumerate() {
                    if i > 0 {
                        s.push_str(", ");
                    }
                    s.push_str(&serde_json::to_string(&m.name)?);
                    s.push_str(": ");
                    s.push_str(&serde_json::to_string(&c.to_json(m.numeric))?);
                }
                s.push('}');
                if self.opts.format == ExportFormat::Json {
                    if self.first_json {
                        self.out.write_all(b"\n  ")?;
                        self.first_json = false;
                    } else {
                        self.out.write_all(b",\n  ")?;
                    }
                    self.out.write_all(s.as_bytes())?;
                } else {
                    self.out.write_all(s.as_bytes())?;
                    self.out.write_all(b"\n")?;
                }
            }
            ExportFormat::Sql => {
                let per = self.opts.sql_rows_per_insert.max(1);
                if self.pending_in_stmt == 0 {
                    self.out.write_all(self.insert_head.as_bytes())?;
                } else {
                    self.out.write_all(b",\n")?;
                }
                let lits: Vec<String> = cells
                    .iter()
                    .zip(&self.cols)
                    .map(|(c, m)| c.to_sql_literal(m.numeric))
                    .collect();
                write!(self.out, "({})", lits.join(", "))?;
                self.pending_in_stmt += 1;
                if self.pending_in_stmt >= per {
                    self.out.write_all(b";\n")?;
                    self.pending_in_stmt = 0;
                }
            }
            ExportFormat::Markdown => {
                let v: Vec<String> = cells.iter().map(|c| md_escape(&cell_text(c, &null_text))).collect();
                writeln!(self.out, "| {} |", v.join(" | "))?;
            }
            ExportFormat::Html => {
                write!(self.out, "<tr>")?;
                for c in cells {
                    if c.is_null() {
                        write!(self.out, "<td class=\"null\">{}</td>", html_escape(&null_text))?;
                    } else {
                        write!(self.out, "<td>{}</td>", html_escape(&cell_text(c, &null_text)))?;
                    }
                }
                writeln!(self.out, "</tr>")?;
            }
            ExportFormat::Xlsx => {
                if self.rows >= XLSX_MAX_ROWS {
                    return Err(Error::invalid(
                        "Too many rows for an Excel sheet (limit 1,048,575); use CSV instead",
                    ));
                }
                if let State::Xlsx(wb) = &mut self.state {
                    let ws = wb.worksheet_from_index(0).map_err(xlsx_err)?;
                    let r = self.rows as u32 + u32::from(self.opts.header);
                    for (i, (c, m)) in cells.iter().zip(&self.cols).enumerate() {
                        let col = i as u16;
                        match c {
                            Cell::Null => {}
                            Cell::Int(v) => {
                                ws.write_number(r, col, *v as f64).map_err(xlsx_err)?;
                            }
                            Cell::UInt(v) => {
                                ws.write_number(r, col, *v as f64).map_err(xlsx_err)?;
                            }
                            Cell::Double(v) => {
                                ws.write_number(r, col, *v).map_err(xlsx_err)?;
                            }
                            Cell::Text(s) if m.numeric && s.len() <= 15 && s.parse::<f64>().is_ok() => {
                                ws.write_number(r, col, s.parse::<f64>().unwrap()).map_err(xlsx_err)?;
                            }
                            other => {
                                // Excel cells hold at most 32,767 characters.
                                let t: String = cell_text(other, "").chars().take(32_767).collect();
                                ws.write_string(r, col, &t).map_err(xlsx_err)?;
                            }
                        }
                    }
                }
            }
        }
        self.rows += 1;
        Ok(())
    }

    fn finish(mut self) -> Result<u64> {
        if !self.started {
            self.begin()?;
        }
        match self.opts.format {
            ExportFormat::Json => {
                if self.first_json {
                    self.out.write_all(b"]\n")?;
                } else {
                    self.out.write_all(b"\n]\n")?;
                }
            }
            ExportFormat::Sql => {
                if self.pending_in_stmt > 0 {
                    self.out.write_all(b";\n")?;
                }
            }
            ExportFormat::Html => {
                writeln!(self.out, "</tbody>\n</table>\n</body>\n</html>")?;
            }
            ExportFormat::Xlsx => {
                if let State::Xlsx(wb) = &mut self.state {
                    let bytes = wb.save_to_buffer().map_err(xlsx_err)?;
                    self.out.write_all(&bytes)?;
                }
            }
            ExportFormat::Csv => self.flush_csv()?,
            _ => {}
        }
        self.out.flush()?;
        Ok(self.rows)
    }
}

fn xlsx_err(e: rust_xlsxwriter::XlsxError) -> Error {
    Error::invalid(format!("Excel export failed: {e}"))
}

/// Export an in-memory result set. Returns the number of rows written.
pub fn export_result(rs: &ResultSet, opts: &ExportOptions, out: &mut (dyn Write + Send)) -> Result<u64> {
    let mut opts = opts.clone();
    if opts.format == ExportFormat::Sql {
        if let Some((schema, table)) = rs.single_source_table() {
            if opts.sql_table == "export" {
                opts.sql_table = table;
                opts.sql_schema = opts.sql_schema.or(Some(schema));
            }
        }
    }
    let mut ex = Exporter::new(&opts, out, rs.columns.clone())?;
    for r in &rs.rows {
        ex.row(r)?;
    }
    ex.finish()
}

/// Run `sql` on `conn` and stream the rows into `out`.
///
/// `progress` receives the number of rows written every 1000 rows.
pub async fn export_query(
    conn: &mut Conn,
    sql: &str,
    opts: &ExportOptions,
    out: &mut (dyn Write + Send),
    progress: &mut (dyn FnMut(u64) + Send),
    cancel: &CancelToken,
) -> Result<u64> {
    let mut res = conn.query_iter(sql).await?;
    let metas: Vec<ColumnMeta> = res
        .columns()
        .map(|c| c.iter().map(ColumnMeta::from_column).collect())
        .unwrap_or_default();
    if metas.is_empty() {
        return Err(Error::invalid("The statement does not return rows"));
    }
    let mut opts = opts.clone();
    if opts.format == ExportFormat::Sql && opts.sql_table == "export" {
        if let Some(m) = metas.first() {
            if !m.org_table.is_empty() && metas.iter().all(|c| c.org_table == m.org_table) {
                opts.sql_table = m.org_table.clone();
                opts.sql_schema = opts.sql_schema.or_else(|| Some(m.schema.clone()));
            }
        }
    }
    let binary: Vec<bool> = metas.iter().map(|m| m.binary).collect();
    let mut ex = Exporter::new(&opts, out, metas)?;
    ex.begin()?;
    while let Some(row) = res.next().await? {
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let cells: Vec<Cell> = row
            .unwrap()
            .into_iter()
            .zip(&binary)
            .map(|(v, b)| Cell::from_value(v, *b))
            .collect();
        ex.row(&cells)?;
        if ex.rows % 1000 == 0 {
            progress(ex.rows);
        }
    }
    let rows = ex.finish()?;
    progress(rows);
    Ok(rows)
}

/// Stream a whole table into `out`.
pub async fn export_table(
    conn: &mut Conn,
    db: &str,
    table: &str,
    opts: &ExportOptions,
    out: &mut (dyn Write + Send),
    progress: &mut (dyn FnMut(u64) + Send),
    cancel: &CancelToken,
) -> Result<u64> {
    let mut opts = opts.clone();
    if opts.format == ExportFormat::Sql && opts.sql_table == "export" {
        opts.sql_table = table.to_string();
    }
    if opts.title == "Export" {
        opts.title = table.to_string();
    }
    export_query(
        conn,
        &format!("SELECT * FROM {}", qualified(db, table)),
        &opts,
        out,
        progress,
        cancel,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn col(name: &str, numeric: bool) -> ColumnMeta {
        ColumnMeta {
            name: name.into(),
            org_name: name.into(),
            table: "t".into(),
            org_table: "t".into(),
            schema: "d".into(),
            type_name: "x".into(),
            numeric,
            binary: false,
            primary_key: false,
            not_null: false,
            auto_increment: false,
            unsigned: false,
        }
    }

    fn sample() -> ResultSet {
        ResultSet {
            columns: vec![col("id", true), col("name", false), col("data", false)],
            rows: vec![
                vec![Cell::Text("1".into()), Cell::Text("a,\"b\"\nc".into()), Cell::Null],
                vec![Cell::Text("2".into()), Cell::Text("it's <ok> | é".into()), Cell::Bytes(vec![0xde, 0xad])],
            ],
            truncated: false,
            total_rows: 2,
        }
    }

    fn run(format: ExportFormat) -> String {
        let mut buf: Vec<u8> = Vec::new();
        let n = export_result(&sample(), &ExportOptions::new(format), &mut buf).unwrap();
        assert_eq!(n, 2);
        String::from_utf8(buf).unwrap()
    }

    #[test]
    fn csv() {
        assert_eq!(
            run(ExportFormat::Csv),
            "id,name,data\n1,\"a,\"\"b\"\"\nc\",NULL\n2,it's <ok> | é,0xDEAD\n"
        );
        let mut o = ExportOptions::new(ExportFormat::Csv);
        o.csv_delimiter = ';';
        o.header = false;
        o.null_text = String::new();
        let mut buf = Vec::new();
        export_result(&sample(), &o, &mut buf).unwrap();
        assert!(String::from_utf8(buf).unwrap().starts_with("1;\"a,\"\"b\"\"\nc\";\n"));
        o.csv_delimiter = 'é';
        assert!(export_result(&sample(), &o, &mut Vec::new()).is_err());
    }

    #[test]
    fn json_types_numbers() {
        let v: serde_json::Value = serde_json::from_str(&run(ExportFormat::Json)).unwrap();
        assert_eq!(v[0]["id"], 1);
        assert_eq!(v[0]["data"], serde_json::Value::Null);
        assert_eq!(v[1]["name"], "it's <ok> | é");
        assert_eq!(v[1]["data"], "3q0=");
        let lines = run(ExportFormat::JsonLines);
        assert_eq!(lines.lines().count(), 2);
        assert!(serde_json::from_str::<serde_json::Value>(lines.lines().next().unwrap()).is_ok());
    }

    #[test]
    fn empty_json_is_valid() {
        let rs = ResultSet {
            columns: vec![col("a", false)],
            ..Default::default()
        };
        let mut buf = Vec::new();
        export_result(&rs, &ExportOptions::new(ExportFormat::Json), &mut buf).unwrap();
        assert_eq!(serde_json::from_slice::<serde_json::Value>(&buf).unwrap(), serde_json::json!([]));
    }

    #[test]
    fn sql_inserts() {
        let mut o = ExportOptions::new(ExportFormat::Sql);
        o.sql_rows_per_insert = 1;
        let mut buf = Vec::new();
        export_result(&sample(), &o, &mut buf).unwrap();
        let s = String::from_utf8(buf).unwrap();
        assert!(s.contains("INSERT INTO `d`.`t` (`id`, `name`, `data`) VALUES\n(1, 'a,\"b\"\\nc', NULL);"), "{s}");
        assert!(s.contains("(2, 'it''s <ok> | é', X'DEAD');"), "{s}");
        let s2 = run(ExportFormat::Sql);
        assert_eq!(s2.matches("INSERT INTO").count(), 1);
    }

    #[test]
    fn markdown_and_html_escape() {
        let md = run(ExportFormat::Markdown);
        assert!(md.contains("| id | name | data |"));
        assert!(md.contains("it's <ok> \\| é"));
        assert!(md.contains("a,\"b\"<br>c"));
        let html = run(ExportFormat::Html);
        assert!(html.contains("it's &lt;ok&gt; | é"));
        assert!(html.contains("<td class=\"null\">NULL</td>"));
        assert!(html.trim_end().ends_with("</html>"));
    }

    #[test]
    fn xlsx_is_a_zip() {
        let mut buf = Vec::new();
        let n = export_result(&sample(), &ExportOptions::new(ExportFormat::Xlsx), &mut buf).unwrap();
        assert_eq!(n, 2);
        assert_eq!(&buf[..2], b"PK");
    }

    #[test]
    fn format_from_path() {
        assert_eq!(ExportFormat::from_path("a/b.CSV"), Some(ExportFormat::Csv));
        assert_eq!(ExportFormat::from_path("x.ndjson"), Some(ExportFormat::JsonLines));
        assert_eq!(ExportFormat::from_path("x.bin"), None);
    }
}
