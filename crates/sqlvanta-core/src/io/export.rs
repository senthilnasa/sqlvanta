//! Export of result sets, tables and queries to files.
//!
//! Formats: CSV (delimited or fixed width), JSON (array of objects), JSON
//! Lines, SQL `INSERT`s, Markdown, HTML, XML, Excel XML and XLSX, in a choice
//! of character sets. Everything except XLSX streams row by row;
//! XLSX is assembled in memory and written at the end (Excel's limit of
//! 1,048,575 data rows is enforced).
//!
//! Binary values (BLOB, BINARY, BIT) are written as `0xHEX` in text formats,
//! as base64 in JSON and as `X'..'` literals in SQL.

use std::borrow::Cow;
use std::io::Write;

use mysql_async::prelude::*;
use mysql_async::Conn;
use serde::{Deserialize, Serialize};

use crate::db::data::BrowseRequest;
use crate::db::value::{Cell, ColumnMeta};
use crate::db::{CancelToken, ResultSet};
use crate::engine::{Connection, Dialect};
use crate::sql::qualified;
use crate::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ExportFormat {
    Csv,
    Json,
    JsonLines,
    Sql,
    Markdown,
    Html,
    Xml,
    ExcelXml,
    Xlsx,
}

impl ExportFormat {
    pub const ALL: [ExportFormat; 9] = [
        ExportFormat::Csv,
        ExportFormat::Json,
        ExportFormat::JsonLines,
        ExportFormat::Sql,
        ExportFormat::Markdown,
        ExportFormat::Html,
        ExportFormat::Xml,
        ExportFormat::ExcelXml,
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
            ExportFormat::Xml => "XML",
            ExportFormat::ExcelXml => "Excel XML",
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
            ExportFormat::Xml | ExportFormat::ExcelXml => "xml",
            ExportFormat::Xlsx => "xlsx",
        }
    }

    /// Guess the format from a file name.
    pub fn from_path(path: &str) -> Option<ExportFormat> {
        let ext = path.rsplit('.').next()?.to_ascii_lowercase();
        Self::ALL.into_iter().find(|f| f.extension() == ext || (ext == "ndjson" && *f == ExportFormat::JsonLines))
    }
}

/// Character sets offered for text exports.
pub const CHARSETS: [&str; 12] = [
    "utf-8",
    "utf-8-bom",
    "utf-16le",
    "windows-1252",
    "windows-1250",
    "windows-1251",
    "iso-8859-2",
    "shift_jis",
    "euc-kr",
    "gbk",
    "big5",
    "koi8-r",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ExportOptions {
    pub format: ExportFormat,
    /// CSV field delimiter (single ASCII character).
    pub csv_delimiter: char,
    /// CSV quote character (single ASCII character, `\0` = none).
    pub csv_quote: char,
    /// CSV escape character; `None` doubles quotes inside quoted fields.
    pub csv_escape: Option<char>,
    /// Line terminator of CSV and fixed width output.
    pub line_end: String,
    /// CSV: pad the fields to a fixed width instead of delimiting them.
    pub fixed_width: bool,
    /// CSV: write a UTF-8 byte order mark (helps Excel detect UTF-8).
    pub csv_bom: bool,
    /// CSV: give text that a spreadsheet would run as a formula a leading
    /// apostrophe (see [`as_text_in_spreadsheets`]).
    pub csv_no_formulas: bool,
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
    /// One of [`CHARSETS`] (text formats only).
    pub charset: String,
    /// SQL: quoting and literals of this server.
    pub dialect: Dialect,
    /// SQL: statement written before the data (`CREATE TABLE ...`).
    pub sql_create: String,
    /// Columns to write; empty = all.
    pub columns: Vec<String>,
}

impl Default for ExportOptions {
    fn default() -> Self {
        Self {
            format: ExportFormat::Csv,
            csv_delimiter: ',',
            csv_quote: '"',
            csv_bom: false,
            csv_no_formulas: false,
            csv_escape: None,
            line_end: "\n".into(),
            fixed_width: false,
            header: true,
            null_text: "NULL".into(),
            sql_table: "export".into(),
            sql_schema: None,
            sql_rows_per_insert: 100,
            title: "Export".into(),
            charset: "utf-8".into(),
            dialect: Dialect::MySql,
            sql_create: String::new(),
            columns: Vec::new(),
        }
    }
}

impl ExportOptions {
    pub fn new(format: ExportFormat) -> Self {
        Self { format, ..Default::default() }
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

/// Spreadsheets take a CSV field that starts like this for a formula, which can
/// run commands or send data away. An apostrophe in front makes it plain text;
/// it is part of the file, so importing the file again keeps it.
pub fn as_text_in_spreadsheets(text: &str) -> Cow<'_, str> {
    match text.starts_with(['=', '+', '-', '@', '\t', '\r']) {
        true => Cow::Owned(format!("'{text}")),
        false => Cow::Borrowed(text),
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
    let s = s.replace('\\', "\\\\").replace('&', "&amp;").replace('<', "&lt;");
    s.replace('|', "\\|").replace("\r\n", "<br>").replace(['\n', '\r'], "<br>")
}

fn xml_escape(s: &str) -> String {
    // XML 1.0 forbids most control characters.
    let clean: String = s.chars().map(|c| if c < ' ' && !"\t\n\r".contains(c) { '?' } else { c }).collect();
    html_escape(&clean)
}

/// Writes UTF-8 input in the chosen character set.
struct Encoded<'a> {
    out: &'a mut (dyn Write + Send),
    encoding: Option<&'static encoding_rs::Encoding>,
    utf16: bool,
    bom: &'static [u8],
    /// Bytes of a character split between two writes.
    pending: Vec<u8>,
}

impl<'a> Encoded<'a> {
    fn new(charset: &str, out: &'a mut (dyn Write + Send)) -> Result<Self> {
        let (mut encoding, mut utf16, mut bom): (_, _, &'static [u8]) = (None, false, &[]);
        match charset {
            "" | "utf-8" => {}
            "utf-8-bom" => bom = &[0xEF, 0xBB, 0xBF],
            "utf-16le" => (utf16, bom) = (true, &[0xFF, 0xFE]),
            other => {
                let e = encoding_rs::Encoding::for_label(other.as_bytes())
                    .ok_or_else(|| Error::invalid(format!("Unknown character set '{other}'")))?;
                encoding = Some(e);
            }
        }
        Ok(Self { out, encoding, utf16, bom, pending: Vec::new() })
    }
}

impl Write for Encoded<'_> {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        if !self.bom.is_empty() {
            self.out.write_all(self.bom)?;
            self.bom = &[];
        }
        if !self.utf16 && self.encoding.is_none() {
            self.out.write_all(b)?;
            return Ok(b.len());
        }
        self.pending.extend_from_slice(b);
        let n = match std::str::from_utf8(&self.pending) {
            Ok(s) => s.len(),
            Err(e) => e.valid_up_to(),
        };
        let rest = self.pending.split_off(n);
        let text = String::from_utf8_lossy(&std::mem::replace(&mut self.pending, rest)).into_owned();
        if self.utf16 {
            let bytes: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
            self.out.write_all(&bytes)?;
        } else if let Some(encoding) = self.encoding {
            let mut encoder = encoding.new_encoder();
            let mut from = text.as_str();
            let mut buf = [0u8; 4096];
            loop {
                let (result, read, written) = encoder.encode_from_utf8_without_replacement(from, &mut buf, false);
                self.out.write_all(&buf[..written])?;
                from = &from[read..];
                match result {
                    encoding_rs::EncoderResult::InputEmpty => break,
                    encoding_rs::EncoderResult::OutputFull => {}
                    // A character the set does not have.
                    encoding_rs::EncoderResult::Unmappable(_) => self.out.write_all(b"?")?,
                }
            }
        }
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.out.flush()
    }
}

enum State {
    Plain,
    Xlsx(Box<rust_xlsxwriter::Workbook>),
}

/// Row-at-a-time writer used by every export entry point.
struct Exporter<'a> {
    opts: &'a ExportOptions,
    out: Encoded<'a>,
    cols: Vec<ColumnMeta>,
    /// Source positions of the written columns.
    keep: Vec<usize>,
    /// Fixed width: column widths, and the rows held back to measure them.
    widths: Vec<usize>,
    held: Vec<Vec<Cell>>,
    state: State,
    rows: u64,
    pending_in_stmt: usize,
    first_json: bool,
    started: bool,
    insert_head: String,
}

fn ascii(c: char, what: &str) -> Result<char> {
    if c.is_ascii() && c != '\n' && c != '\r' {
        Ok(c)
    } else {
        Err(Error::invalid(format!("The CSV {what} must be a single ASCII character")))
    }
}

const ORACLE_SQL_HEADER: &str = "SET DEFINE OFF\n\
    ALTER SESSION SET NLS_DATE_FORMAT = 'YYYY-MM-DD HH24:MI:SS';\n\
    ALTER SESSION SET NLS_TIMESTAMP_FORMAT = 'YYYY-MM-DD HH24:MI:SSXFF';\n\
    ALTER SESSION SET NLS_TIMESTAMP_TZ_FORMAT = 'YYYY-MM-DD HH24:MI:SSXFF TZR';\n\
    ALTER SESSION SET NLS_NUMERIC_CHARACTERS = '.,';\n\n";

/// How many rows are measured before fixed width output starts.
const MEASURE_ROWS: usize = 1000;

impl<'a> Exporter<'a> {
    fn new(opts: &'a ExportOptions, out: &'a mut (dyn Write + Send), all: Vec<ColumnMeta>) -> Result<Self> {
        if opts.format == ExportFormat::Csv && !opts.fixed_width {
            ascii(opts.csv_delimiter, "delimiter")?;
            ascii(opts.csv_quote, "quote character")?;
        }
        let keep: Vec<usize> =
            (0..all.len()).filter(|&i| opts.columns.is_empty() || opts.columns.iter().any(|c| *c == all[i].name)).collect();
        let cols: Vec<ColumnMeta> = keep.iter().map(|&i| all[i].clone()).collect();
        let state = match opts.format {
            ExportFormat::Xlsx => State::Xlsx(Box::new(rust_xlsxwriter::Workbook::new())),
            _ => State::Plain,
        };
        let charset = if opts.format == ExportFormat::Xlsx { "" } else { &opts.charset };
        let out = Encoded::new(charset, out)?;
        let d = opts.dialect;
        let table = match &opts.sql_schema {
            Some(s) if !s.is_empty() => d.qualified(s, &opts.sql_table),
            _ => d.quote_ident(&opts.sql_table),
        };
        let insert_head =
            format!("INSERT INTO {table} ({}) VALUES\n", cols.iter().map(|c| d.quote_ident(&c.name)).collect::<Vec<_>>().join(", "));
        Ok(Self {
            opts,
            out,
            cols,
            keep,
            widths: Vec::new(),
            held: Vec::new(),
            state,
            rows: 0,
            pending_in_stmt: 0,
            first_json: true,
            started: false,
            insert_head,
        })
    }

    /// One delimited record, without the line end.
    fn record(&self, fields: &[(String, bool)]) -> String {
        let o = self.opts;
        let (delim, quote) = (o.csv_delimiter, o.csv_quote);
        let escape = o.csv_escape.filter(|e| *e != '\0');
        let parts: Vec<String> = fields
            .iter()
            .map(|(v, is_null)| {
                // NULL is written bare, so it differs from the text "NULL".
                if *is_null {
                    return v.clone();
                }
                let special = |c: char| c == delim || c == '\n' || c == '\r' || (c == quote && quote != '\0') || o.line_end.contains(c);
                if quote != '\0' {
                    if !v.contains(special) {
                        return v.clone();
                    }
                    let inner = match escape {
                        Some(e) if e != quote => v.replace(e, &format!("{e}{e}")).replace(quote, &format!("{e}{quote}")),
                        _ => v.replace(quote, &format!("{quote}{quote}")),
                    };
                    return format!("{quote}{inner}{quote}");
                }
                let Some(e) = escape else { return v.clone() };
                let mut out = String::with_capacity(v.len());
                for c in v.chars() {
                    if c == e || special(c) {
                        out.push(e);
                    }
                    out.push(c);
                }
                out
            })
            .collect();
        parts.join(&delim.to_string())
    }

    /// One fixed width line; numbers are right aligned.
    fn fixed(&self, fields: &[String], header: bool) -> String {
        let line: Vec<String> = fields
            .iter()
            .enumerate()
            .map(|(i, v)| {
                let v = v.replace(['\n', '\r', '\t'], " ");
                let w = self.widths.get(i).copied().unwrap_or(0);
                if !header && self.cols[i].numeric {
                    format!("{v:>w$}")
                } else {
                    format!("{v:<w$}")
                }
            })
            .collect();
        line.join(" ")
    }

    fn line(&mut self, mut text: String) -> Result<()> {
        text.push_str(&self.opts.line_end);
        self.out.write_all(text.as_bytes())?;
        Ok(())
    }

    /// Measure the held rows, then write the header and the rows.
    fn release(&mut self) -> Result<()> {
        let held = std::mem::take(&mut self.held);
        let null = &self.opts.null_text;
        self.widths = (0..self.cols.len())
            .map(|i| {
                let head = if self.opts.header { self.cols[i].name.chars().count() } else { 0 };
                held.iter().map(|r| cell_text(&r[i], null).chars().count()).chain([head]).max().unwrap_or(0).max(1)
            })
            .collect();
        if self.opts.header {
            let head = self.fixed(&self.column_names(), true);
            self.line(head)?;
        }
        for r in held {
            let v: Vec<String> = r.iter().map(|c| cell_text(c, &self.opts.null_text)).collect();
            let text = self.fixed(&v, false);
            self.line(text)?;
        }
        Ok(())
    }

    fn column_names(&self) -> Vec<String> {
        let guard = self.opts.format == ExportFormat::Csv && self.opts.csv_no_formulas;
        let name = |n: &str| if guard { as_text_in_spreadsheets(n).into_owned() } else { n.to_string() };
        self.cols.iter().map(|c| name(&c.name)).collect()
    }

    fn begin(&mut self) -> Result<()> {
        self.started = true;
        let names = self.column_names();
        match self.opts.format {
            // The formats the date and time values are written in.
            ExportFormat::Sql if self.opts.dialect == Dialect::Oracle => {
                self.out.write_all(ORACLE_SQL_HEADER.as_bytes())?;
            }
            ExportFormat::Csv => {
                if self.opts.csv_bom && self.opts.charset != "utf-8-bom" {
                    self.out.write_all("\u{feff}".as_bytes())?;
                }
                if self.opts.header && !self.opts.fixed_width {
                    let head: Vec<(String, bool)> = names.iter().map(|n| (n.clone(), false)).collect();
                    let head = self.record(&head);
                    self.line(head)?;
                }
            }
            ExportFormat::Json => self.out.write_all(b"[")?,
            ExportFormat::JsonLines => {}
            ExportFormat::Sql => {
                writeln!(self.out, "-- SQLvanta export of {}", crate::sql::comment_text(&self.opts.sql_table))?;
                write!(self.out, "{}", self.opts.dialect.script_setup())?;
                if !self.opts.sql_create.is_empty() {
                    writeln!(self.out, "{};\n", self.opts.sql_create.trim_end().trim_end_matches(';'))?;
                }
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
                    "<!DOCTYPE html>\n<html>\n<head>\n<meta charset=\"{charset}\">\n<title>{t}</title>\n<style>\
                     table{{border-collapse:collapse;font-family:sans-serif;font-size:13px}}\
                     th,td{{border:1px solid #bbb;padding:4px 8px;text-align:left;vertical-align:top}}\
                     th{{background:#eee}}td.null{{color:#999;font-style:italic}}\
                     </style>\n</head>\n<body>\n<table>",
                    charset = xml_charset(&self.opts.charset),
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
            ExportFormat::Xml => {
                let charset = xml_charset(&self.opts.charset);
                writeln!(self.out, "<?xml version=\"1.0\" encoding=\"{charset}\"?>")?;
                writeln!(self.out, "<resultset name=\"{}\">", xml_escape(&self.opts.title))?;
            }
            ExportFormat::ExcelXml => {
                let charset = xml_charset(&self.opts.charset);
                let sheet: String = self.opts.title.chars().filter(|c| !"[]:*?/\\".contains(*c)).take(31).collect();
                writeln!(
                    self.out,
                    "<?xml version=\"1.0\" encoding=\"{charset}\"?>\n<?mso-application progid=\"Excel.Sheet\"?>\n\
                     <Workbook xmlns=\"urn:schemas-microsoft-com:office:spreadsheet\" \
                     xmlns:ss=\"urn:schemas-microsoft-com:office:spreadsheet\">\n<Worksheet ss:Name=\"{}\">\n<Table>",
                    xml_escape(if sheet.is_empty() { "Sheet1" } else { &sheet })
                )?;
                if self.opts.header {
                    write!(self.out, "<Row>")?;
                    for n in &names {
                        write!(self.out, "<Cell><Data ss:Type=\"String\">{}</Data></Cell>", xml_escape(n))?;
                    }
                    writeln!(self.out, "</Row>")?;
                }
            }
            ExportFormat::Xlsx => {
                if let State::Xlsx(wb) = &mut self.state {
                    let ws = wb.add_worksheet();
                    let name: String = self.opts.title.chars().filter(|c| !"[]:*?/\\".contains(*c)).take(31).collect();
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
        let mut picked: Vec<Cell> = self.keep.iter().map(|&i| cells[i].clone()).collect();
        if self.opts.format == ExportFormat::Csv && self.opts.csv_no_formulas {
            // Numbers stay as they are, a negative one included.
            for (cell, column) in picked.iter_mut().zip(&self.cols) {
                if let (Cell::Text(t), false) = (cell, column.numeric) {
                    if let Cow::Owned(safe) = as_text_in_spreadsheets(t) {
                        *t = safe;
                    }
                }
            }
        }
        let cells = picked.as_slice();
        match self.opts.format {
            ExportFormat::Csv if self.opts.fixed_width => {
                if self.widths.is_empty() {
                    self.held.push(cells.to_vec());
                    if self.held.len() >= MEASURE_ROWS {
                        self.release()?;
                    }
                } else {
                    let v: Vec<String> = cells.iter().map(|c| cell_text(c, &null_text)).collect();
                    let text = self.fixed(&v, false);
                    self.line(text)?;
                }
            }
            ExportFormat::Csv => {
                let rec: Vec<(String, bool)> = cells.iter().map(|c| (cell_text(c, &null_text), c.is_null())).collect();
                let text = self.record(&rec);
                self.line(text)?;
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
                // SQL Server takes at most 1000 rows per INSERT.
                if self.opts.dialect == Dialect::Oracle {
                    let mut lobs = crate::engine::oracle::script::Lobs::default();
                    let lits: Vec<String> = cells.iter().zip(&self.cols).map(|(c, m)| lobs.literal(c, m.numeric)).collect();
                    let sql = lobs.wrap(format!("{}({})", self.insert_head, lits.join(", ")));
                    writeln!(self.out, "{}", crate::engine::oracle::script::terminated(&sql))?;
                    return Ok(());
                }
                let limit = match self.opts.dialect {
                    Dialect::SqlServer => 1000,
                    _ => usize::MAX,
                };
                let per = self.opts.sql_rows_per_insert.clamp(1, limit);
                if self.pending_in_stmt == 0 {
                    let head = self.insert_head.clone();
                    self.out.write_all(head.as_bytes())?;
                } else {
                    self.out.write_all(b",\n")?;
                }
                let lits: Vec<String> = cells.iter().zip(&self.cols).map(|(c, m)| self.opts.dialect.literal(c, m.numeric)).collect();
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
            ExportFormat::Xml => {
                writeln!(self.out, "  <row>")?;
                for (c, m) in cells.iter().zip(&self.cols) {
                    let name = xml_escape(&m.name);
                    if c.is_null() {
                        writeln!(self.out, "    <field name=\"{name}\" null=\"true\"/>")?;
                    } else {
                        writeln!(self.out, "    <field name=\"{name}\">{}</field>", xml_escape(&cell_text(c, "")))?;
                    }
                }
                writeln!(self.out, "  </row>")?;
            }
            ExportFormat::ExcelXml => {
                write!(self.out, "<Row>")?;
                for (c, m) in cells.iter().zip(&self.cols) {
                    let text = cell_text(c, "");
                    // Excel keeps 15 digits; longer numbers stay text.
                    let number = m.numeric && text.len() <= 15 && crate::db::value::looks_numeric(&text);
                    if c.is_null() {
                        write!(self.out, "<Cell/>")?;
                    } else {
                        let kind = if number { "Number" } else { "String" };
                        write!(self.out, "<Cell><Data ss:Type=\"{kind}\">{}</Data></Cell>", xml_escape(&text))?;
                    }
                }
                writeln!(self.out, "</Row>")?;
            }
            ExportFormat::Xlsx => {
                if self.rows >= XLSX_MAX_ROWS {
                    return Err(Error::invalid("Too many rows for an Excel sheet (limit 1,048,575); use CSV instead"));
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
            ExportFormat::Csv if self.opts.fixed_width && self.widths.is_empty() => self.release()?,
            ExportFormat::Xml => writeln!(self.out, "</resultset>")?,
            ExportFormat::ExcelXml => writeln!(self.out, "</Table>\n</Worksheet>\n</Workbook>")?,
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
            _ => {}
        }
        self.out.flush()?;
        Ok(self.rows)
    }
}

/// The name of a character set in XML and HTML headers.
fn xml_charset(charset: &str) -> &str {
    match charset {
        "" | "utf-8-bom" => "utf-8",
        "utf-16le" => "UTF-16",
        other => other,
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
                opts.sql_schema = opts.sql_schema.or(Some(schema).filter(|s| !s.is_empty()));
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
    let metas: Vec<ColumnMeta> = res.columns().map(|c| c.iter().map(ColumnMeta::from_column).collect()).unwrap_or_default();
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
        let cells: Vec<Cell> = row.unwrap().into_iter().zip(&binary).map(|(v, b)| Cell::from_value(v, *b)).collect();
        ex.row(&cells)?;
        if ex.rows % 1000 == 0 {
            progress(ex.rows);
        }
    }
    let rows = ex.finish()?;
    progress(rows);
    Ok(rows)
}

/// Rows fetched per request by [`export_browse`] on servers without a
/// streaming cursor.
const CHUNK: u64 = 5000;

/// Export every row of a table view (its filters and order) without holding
/// the table in memory: MySQL streams one result, other engines are read in
/// chunks ordered by the key.
pub async fn export_browse(
    conn: &mut Connection,
    req: &BrowseRequest,
    opts: &ExportOptions,
    out: &mut (dyn Write + Send),
    progress: &mut (dyn FnMut(u64) + Send),
    cancel: &CancelToken,
) -> Result<u64> {
    let mut req = req.clone();
    req.offset = 0;
    req.limit = 0;
    if let Connection::MySql(c) = conn {
        let (sql, params) = req.select_sql();
        if params.is_empty() {
            return export_query(c, &sql, opts, out, progress, cancel).await;
        }
        let params = mysql_async::Params::Positional(params);
        let mut res = c.exec_iter(sql, params).await?;
        let metas: Vec<ColumnMeta> = res.columns().map(|c| c.iter().map(ColumnMeta::from_column).collect()).unwrap_or_default();
        let binary: Vec<bool> = metas.iter().map(|m| m.binary).collect();
        let mut ex = Exporter::new(opts, out, metas)?;
        ex.begin()?;
        while let Some(row) = res.next().await? {
            if cancel.is_cancelled() {
                return Err(Error::Cancelled);
            }
            let cells: Vec<Cell> = row.unwrap().into_iter().zip(&binary).map(|(v, b)| Cell::from_value(v, *b)).collect();
            ex.row(&cells)?;
            if ex.rows % 1000 == 0 {
                progress(ex.rows);
            }
        }
        return ex.finish();
    }
    // Stable chunks need a unique order; without a key read everything once.
    let keys = conn.primary_key(&req.db, &req.table).await?;
    if !keys.is_empty() {
        req.limit = CHUNK;
        for k in keys {
            if !req.order_by.iter().any(|o| o.0 == k) {
                req.order_by.push((k, false));
            }
        }
    }
    let mut page = conn.browse(&req).await?;
    // The ROWID that keys an Oracle table without a key is not its data.
    let hidden = match conn {
        Connection::Oracle(_) if page.key_columns == [crate::engine::oracle::ROWID] => {
            page.result.column_index(crate::engine::oracle::ROWID)
        }
        _ => None,
    };
    let mut columns = page.result.columns.clone();
    if let Some(i) = hidden {
        columns.remove(i);
    }
    let mut ex = Exporter::new(opts, out, columns)?;
    ex.begin()?;
    loop {
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let n = page.result.rows.len() as u64;
        for r in &mut page.result.rows {
            if let Some(i) = hidden {
                r.remove(i);
            }
            ex.row(r)?;
        }
        progress(ex.rows);
        if req.limit == 0 || n < req.limit {
            break;
        }
        req.offset += n;
        page = conn.browse(&req).await?;
    }
    ex.finish()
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
    export_query(conn, &format!("SELECT * FROM {}", qualified(db, table)), &opts, out, progress, cancel).await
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
        assert_eq!(run(ExportFormat::Csv), "id,name,data\n1,\"a,\"\"b\"\"\nc\",NULL\n2,it's <ok> | é,0xDEAD\n");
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
        let rs = ResultSet { columns: vec![col("a", false)], ..Default::default() };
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
        assert!(md.contains("it's &lt;ok> \\| é"));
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
    fn delimiter_options_and_fixed_width() {
        let text = |o: &ExportOptions| {
            let mut buf = Vec::new();
            export_result(&sample(), o, &mut buf).unwrap();
            String::from_utf8(buf).unwrap()
        };
        let mut o = ExportOptions { csv_quote: '\0', csv_escape: Some('\\'), line_end: "\r\n".into(), ..Default::default() };
        o.columns = vec!["name".into()];
        assert_eq!(text(&o), "name\r\na\\,\"b\"\\\nc\r\nit's <ok> | é\r\n");
        o.csv_quote = '"';
        assert!(text(&o).starts_with("name\r\n\"a,\\\"b\\\"\nc\""));
        let o = ExportOptions { fixed_width: true, columns: vec!["id".into(), "data".into()], ..Default::default() };
        assert_eq!(text(&o), "id data  \n 1 NULL  \n 2 0xDEAD\n");
    }

    #[test]
    fn xml_formats_and_charsets() {
        let xml = run(ExportFormat::Xml);
        assert!(xml.contains("<field name=\"data\" null=\"true\"/>") && xml.contains("it's &lt;ok&gt; | é"), "{xml}");
        assert!(xml.trim_end().ends_with("</resultset>"));
        let excel = run(ExportFormat::ExcelXml);
        assert!(excel.contains("<Data ss:Type=\"Number\">1</Data>") && excel.trim_end().ends_with("</Workbook>"));
        let bytes = |charset: &str| {
            let o = ExportOptions { charset: charset.into(), columns: vec!["name".into()], ..Default::default() };
            let mut buf = Vec::new();
            export_result(&sample(), &o, &mut buf).unwrap();
            buf
        };
        assert!(bytes("windows-1252").contains(&0xE9));
        assert!(bytes("shift_jis").ends_with(b"| ?\n"));
        assert_eq!(&bytes("utf-16le")[..4], [0xFF, 0xFE, b'n', 0]);
        assert_eq!(&bytes("utf-8-bom")[..3], [0xEF, 0xBB, 0xBF]);
    }

    #[test]
    fn sql_in_other_dialects() {
        let o = ExportOptions {
            format: ExportFormat::Sql,
            dialect: Dialect::Postgres,
            sql_create: "CREATE TABLE t (id int)".into(),
            ..Default::default()
        };
        let mut buf = Vec::new();
        export_result(&sample(), &o, &mut buf).unwrap();
        let s = String::from_utf8(buf).unwrap();
        assert!(s.contains("CREATE TABLE t (id int);") && s.contains("INSERT INTO \"d\".\"t\" (\"id\""), "{s}");
        assert!(s.contains("E'\\\\xdead'"), "{s}");
    }

    #[test]
    fn formulas_stay_text() {
        let column = |name: &str, numeric| ColumnMeta { name: name.into(), numeric, ..sample().columns[0].clone() };
        let row = |t: &str| vec![Cell::Text(t.into()), Cell::Text("-5".into())];
        let rs = ResultSet {
            columns: vec![column("=1+1", false), column("n", true)],
            rows: ["=HYPERLINK(1)", "+1", "-1", "@a", "\tb", "plain = 1"].iter().map(|t| row(t)).collect(),
            ..Default::default()
        };
        let write = |options: &ExportOptions| {
            let mut buf = Vec::new();
            export_result(&rs, options, &mut buf).unwrap();
            buf
        };
        let mut options = ExportOptions::new(ExportFormat::Csv);
        assert!(String::from_utf8(write(&options)).unwrap().starts_with("=1+1,n\n=HYPERLINK(1),-5\n"));
        options.csv_no_formulas = true;
        let safe = String::from_utf8(write(&options)).unwrap();
        assert_eq!(safe, "'=1+1,n\n'=HYPERLINK(1),-5\n'+1,-5\n'-1,-5\n'@a,-5\n'\tb,-5\nplain = 1,-5\n");

        // A workbook holds the text as text: no formula, no link.
        let buf = write(&ExportOptions::new(ExportFormat::Xlsx));
        let mut book: calamine::Xlsx<_> = calamine::Reader::new(std::io::Cursor::new(buf)).unwrap();
        let formulas = calamine::Reader::worksheet_formula(&mut book, "Export").unwrap();
        assert!(formulas.used_cells().next().is_none(), "{formulas:?}");
        let cells = calamine::Reader::worksheet_range(&mut book, "Export").unwrap();
        assert_eq!(cells.get((1, 0)), Some(&calamine::Data::String("=HYPERLINK(1)".into())));
    }

    #[test]
    fn markdown_shows_html_as_text() {
        assert_eq!(md_escape("<img src=x> &lt; |\n"), "&lt;img src=x> &amp;lt; \\|<br>");
    }

    #[test]
    fn format_from_path() {
        assert_eq!(ExportFormat::from_path("a/b.CSV"), Some(ExportFormat::Csv));
        assert_eq!(ExportFormat::from_path("x.ndjson"), Some(ExportFormat::JsonLines));
        assert_eq!(ExportFormat::from_path("x.bin"), None);
    }
}
