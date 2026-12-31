//! Readers for the files that can be imported: delimited text (CSV), JSON,
//! XML and spreadsheets (.xls, .xlsx, .xlsm, .xlsb, .ods).

use std::collections::{BTreeMap, VecDeque};
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use calamine::{Data, Reader as _};
use encoding_rs::{Encoding, UTF_16BE, UTF_16LE, UTF_8, WINDOWS_1252};
use quick_xml::events::{BytesStart, Event};
use serde::{Deserialize, Serialize};

use crate::db::Cell;
use crate::{Error, Result};

/// One source row. `line` is where it starts in the source (1-based), or its
/// row number for sources without lines.
#[derive(Debug, Clone, PartialEq)]
pub struct Record {
    pub line: u64,
    pub values: Vec<Cell>,
}

/// Rows of one source table.
pub struct Records {
    pub columns: Vec<String>,
    pub rows: Box<dyn Iterator<Item = Result<Record>> + Send>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ImportFormat {
    #[default]
    Csv,
    Json,
    Xml,
    Excel,
}

impl ImportFormat {
    pub fn from_path(path: &str) -> Option<ImportFormat> {
        match path.rsplit('.').next()?.to_ascii_lowercase().as_str() {
            "csv" | "tsv" | "txt" => Some(ImportFormat::Csv),
            "json" | "jsonl" | "ndjson" => Some(ImportFormat::Json),
            "xml" => Some(ImportFormat::Xml),
            "xls" | "xlsx" | "xlsm" | "xlsb" | "ods" => Some(ImportFormat::Excel),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum LineEnd {
    /// `\r\n`, `\n` or `\r`.
    #[default]
    Auto,
    Custom(String),
}

/// How a file is read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FileOptions {
    pub format: ImportFormat,
    /// Field terminator; may be several characters.
    pub delimiter: String,
    /// Character around fields; `None` = fields are never enclosed.
    pub enclosure: Option<char>,
    /// Escape character (`\n`, `\t`, `\N` = NULL ...). Doubling the enclosure
    /// always works too.
    pub escape: Option<char>,
    pub line_end: LineEnd,
    /// Unenclosed fields equal to this text become NULL.
    pub null_token: Option<String>,
    pub empty_as_null: bool,
    /// CSV and spreadsheets: the first row holds the column names.
    pub has_header: bool,
    /// Data rows to skip after the header.
    pub skip_rows: usize,
    /// Character set label, or empty to detect it.
    pub charset: String,
    /// XML: the tag that holds one row.
    pub row_tag: String,
    /// Spreadsheet sheet; empty = the first one.
    pub sheet: String,
}

impl Default for FileOptions {
    fn default() -> Self {
        Self {
            format: ImportFormat::Csv,
            delimiter: ",".into(),
            enclosure: Some('"'),
            escape: None,
            line_end: LineEnd::Auto,
            null_token: Some("NULL".into()),
            empty_as_null: false,
            has_header: true,
            skip_rows: 0,
            charset: String::new(),
            row_tag: "row".into(),
            sheet: String::new(),
        }
    }
}

/// Character sets offered in the import dialog.
pub const CHARSETS: [&str; 12] = [
    "utf-8",
    "utf-16le",
    "utf-16be",
    "windows-1252",
    "iso-8859-15",
    "windows-1250",
    "windows-1251",
    "koi8-r",
    "gbk",
    "big5",
    "shift_jis",
    "euc-kr",
];

/// Guess the character set from the start of a file.
pub fn detect_charset(head: &[u8]) -> &'static Encoding {
    if let Some((e, _)) = Encoding::for_bom(head) {
        return e;
    }
    match std::str::from_utf8(head) {
        Ok(_) => UTF_8,
        // A character cut off at the end of the sample is still UTF-8.
        Err(e) if e.error_len().is_none() => UTF_8,
        Err(_) => WINDOWS_1252,
    }
}

/// The character set a file will be read with.
pub fn charset_of(path: &Path, label: &str) -> Result<&'static Encoding> {
    if !label.is_empty() {
        return match label {
            "utf-16le" => Ok(UTF_16LE),
            "utf-16be" => Ok(UTF_16BE),
            l => Encoding::for_label(l.as_bytes()).ok_or_else(|| Error::invalid(format!("Unknown character set '{l}'"))),
        };
    }
    let mut head = Vec::new();
    File::open(path)?.take(64 * 1024).read_to_end(&mut head)?;
    Ok(detect_charset(&head))
}

/// The whole file as text.
fn read_text(path: &Path, label: &str) -> Result<String> {
    let enc = charset_of(path, label)?;
    let bytes = std::fs::read(path)?;
    let (text, _, _) = enc.decode(&bytes);
    Ok(text.into_owned())
}

// ---------------------------------------------------------------- delimited

/// Characters of a file, decoded on the fly, with lookahead.
struct Chars<R: Read> {
    input: R,
    decoder: encoding_rs::Decoder,
    buf: VecDeque<char>,
    done: bool,
    line: u64,
}

impl<R: Read> Chars<R> {
    fn fill(&mut self, n: usize) -> Result<()> {
        let mut raw = [0u8; 8192];
        while self.buf.len() < n && !self.done {
            let got = self.input.read(&mut raw)?;
            let mut text = String::with_capacity(self.decoder.max_utf8_buffer_length(got).unwrap_or(32 * 1024));
            let _ = self.decoder.decode_to_string(&raw[..got], &mut text, got == 0);
            self.done = got == 0;
            self.buf.extend(text.chars());
        }
        Ok(())
    }

    fn peek(&mut self) -> Result<Option<char>> {
        self.fill(1)?;
        Ok(self.buf.front().copied())
    }

    fn next(&mut self) -> Result<Option<char>> {
        self.fill(1)?;
        let c = self.buf.pop_front();
        if c == Some('\n') || (c == Some('\r') && self.peek()? != Some('\n')) {
            self.line += 1;
        }
        Ok(c)
    }

    /// Consume `s` if it comes next.
    fn eat(&mut self, s: &[char]) -> Result<bool> {
        if s.is_empty() {
            return Ok(false);
        }
        self.fill(s.len())?;
        if self.buf.len() < s.len() || !s.iter().zip(&self.buf).all(|(a, b)| a == b) {
            return Ok(false);
        }
        for _ in s {
            self.next()?;
        }
        Ok(true)
    }
}

struct Delimited<R: Read> {
    chars: Chars<R>,
    delimiter: Vec<char>,
    enclosure: Option<char>,
    escape: Option<char>,
    /// Empty = any of `\r\n`, `\n`, `\r`.
    line_end: Vec<char>,
    null_token: Option<String>,
    empty_as_null: bool,
}

/// Where a field ended.
enum End {
    Field,
    Line,
}

impl<R: Read> Delimited<R> {
    fn end(&mut self) -> Result<Option<End>> {
        if self.chars.eat(&self.delimiter)? {
            return Ok(Some(End::Field));
        }
        let line = if self.line_end.is_empty() {
            self.chars.eat(&['\r', '\n'])? || self.chars.eat(&['\n'])? || self.chars.eat(&['\r'])?
        } else {
            self.chars.eat(&self.line_end)?
        };
        Ok((line || self.chars.peek()?.is_none()).then_some(End::Line))
    }

    fn escaped(&mut self, c: char) -> char {
        match c {
            'n' => '\n',
            't' => '\t',
            'r' => '\r',
            '0' => '\0',
            'b' => '\u{8}',
            'Z' => '\u{1a}',
            o => o,
        }
    }

    fn field(&mut self) -> Result<(Cell, End)> {
        let mut text = String::new();
        let escape = self.escape.filter(|e| Some(*e) != self.enclosure);
        let mut enclosed = false;
        if self.enclosure.is_some() && self.chars.peek()? == self.enclosure {
            self.chars.next()?;
            enclosed = true;
            let start = self.chars.line;
            loop {
                let Some(c) = self.chars.next()? else {
                    return Err(Error::invalid(format!("Line {start}: the enclosed field is never closed")));
                };
                if Some(c) == escape {
                    if let Some(n) = self.chars.next()? {
                        text.push(self.escaped(n));
                    }
                } else if Some(c) == self.enclosure {
                    if self.chars.peek()? == self.enclosure {
                        self.chars.next()?;
                        text.push(c);
                    } else {
                        break;
                    }
                } else {
                    text.push(c);
                }
            }
        }
        // The rest of the field (the whole field when not enclosed).
        let mut null_escape = false;
        let end = loop {
            if let Some(end) = self.end()? {
                break end;
            }
            let Some(c) = self.chars.next()? else { break End::Line };
            if Some(c) == escape {
                match self.chars.next()? {
                    Some('N') if text.is_empty() && !enclosed => null_escape = true,
                    Some(n) => text.push(self.escaped(n)),
                    None => text.push(c),
                }
            } else {
                text.push(c);
            }
        };
        let null = !enclosed && ((null_escape && text.is_empty()) || self.null_token.as_deref() == Some(text.as_str()));
        let cell = if null || (self.empty_as_null && text.is_empty()) { Cell::Null } else { Cell::Text(text) };
        Ok((cell, end))
    }

    /// The next non-empty line.
    fn record(&mut self) -> Result<Option<Record>> {
        loop {
            if self.chars.peek()?.is_none() {
                return Ok(None);
            }
            let line = self.chars.line;
            if let Some(End::Line) = self.end_of_empty_line()? {
                continue;
            }
            let mut values = Vec::new();
            loop {
                let (cell, end) = self.field()?;
                values.push(cell);
                if matches!(end, End::Line) {
                    break;
                }
            }
            return Ok(Some(Record { line, values }));
        }
    }

    fn end_of_empty_line(&mut self) -> Result<Option<End>> {
        let line = if self.line_end.is_empty() {
            self.chars.eat(&['\r', '\n'])? || self.chars.eat(&['\n'])? || self.chars.eat(&['\r'])?
        } else {
            self.chars.eat(&self.line_end)?
        };
        Ok(line.then_some(End::Line))
    }
}

fn delimited<R: Read + Send + 'static>(input: R, encoding: &'static Encoding, opts: &FileOptions) -> Result<Records> {
    if opts.delimiter.is_empty() {
        return Err(Error::invalid("The field delimiter is empty"));
    }
    let mut d = Delimited {
        chars: Chars { input, decoder: encoding.new_decoder_with_bom_removal(), buf: VecDeque::new(), done: false, line: 1 },
        delimiter: opts.delimiter.chars().collect(),
        enclosure: opts.enclosure,
        escape: opts.escape,
        line_end: match &opts.line_end {
            LineEnd::Auto => Vec::new(),
            LineEnd::Custom(s) => s.chars().collect(),
        },
        null_token: None,
        empty_as_null: false,
    };
    let mut columns = Vec::new();
    let mut first = None;
    // The header is never subject to NULL conversion.
    if !opts.has_header {
        (d.null_token, d.empty_as_null) = (opts.null_token.clone(), opts.empty_as_null);
    }
    if let Some(r) = d.record()? {
        if opts.has_header {
            columns = r.values.iter().map(|c| c.as_text().unwrap_or_default()).collect();
        } else {
            columns = numbered(r.values.len());
            first = Some(Ok(r));
        }
    }
    (d.null_token, d.empty_as_null) = (opts.null_token.clone(), opts.empty_as_null);
    let mut failed = false;
    let rest = std::iter::from_fn(move || {
        if failed {
            return None;
        }
        let r = d.record().transpose();
        failed = matches!(r, Some(Err(_)));
        r
    });
    Ok(Records { columns, rows: Box::new(first.into_iter().chain(rest).skip(opts.skip_rows)) })
}

fn numbered(n: usize) -> Vec<String> {
    (1..=n).map(|i| format!("Column {i}")).collect()
}

fn from_vec(columns: Vec<String>, rows: Vec<Record>, skip: usize) -> Records {
    Records { columns, rows: Box::new(rows.into_iter().skip(skip).map(Ok)) }
}

// -------------------------------------------------------------------- JSON

fn json_cell(v: &serde_json::Value) -> Cell {
    use serde_json::Value as J;
    match v {
        J::Null => Cell::Null,
        J::Bool(b) => Cell::Text(if *b { "1" } else { "0" }.into()),
        J::Number(n) => Cell::Text(n.to_string()),
        J::String(s) => Cell::Text(s.clone()),
        other => Cell::Text(other.to_string()),
    }
}

/// An array of objects or arrays, or JSON Lines.
fn json(text: &str, opts: &FileOptions) -> Result<Records> {
    let text = text.trim_start_matches('\u{feff}');
    let mut items: Vec<(u64, serde_json::Value)> = Vec::new();
    let mut stream = serde_json::Deserializer::from_str(text).into_iter::<serde_json::Value>();
    let mut seen = 0;
    let mut line = 1;
    while let Some(v) = stream.next() {
        let v = v?;
        let end = stream.byte_offset();
        let part = &text[seen..end];
        let start = line + part[..part.len() - part.trim_start().len()].matches('\n').count() as u64;
        line += part.matches('\n').count() as u64;
        seen = end;
        match v {
            serde_json::Value::Array(a) => items.extend(a.into_iter().enumerate().map(|(i, v)| (i as u64 + 1, v))),
            other => items.push((start, other)),
        }
    }
    let mut columns: Vec<String> = Vec::new();
    let mut width = 0;
    for (_, it) in &items {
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
        columns = numbered(width);
    }
    let rows = items
        .into_iter()
        .map(|(line, v)| {
            let values = match v {
                serde_json::Value::Object(m) => columns.iter().map(|c| m.get(c).map_or(Cell::Null, json_cell)).collect(),
                serde_json::Value::Array(a) => {
                    let mut r: Vec<Cell> = a.iter().map(json_cell).collect();
                    r.resize(columns.len(), Cell::Null);
                    r
                }
                _ => Vec::new(),
            };
            Record { line, values }
        })
        .collect();
    Ok(from_vec(columns, rows, opts.skip_rows))
}

// --------------------------------------------------------------------- XML

fn xml_error(e: impl std::fmt::Display) -> Error {
    Error::invalid(format!("XML: {e}"))
}

/// Attributes of an element as `(name, value)`.
fn attributes(e: &BytesStart) -> Result<Vec<(String, String)>> {
    e.attributes()
        .map(|a| {
            let a = a.map_err(xml_error)?;
            let name = a.key.as_ref().to_string();
            let value = a.value;
            let value = quick_xml::escape::unescape(&value).map_err(xml_error)?.into_owned();
            Ok((name, value))
        })
        .collect()
}

/// The three forms of MySQL's `LOAD XML`: `<row a="1"/>`, `<row><a>1</a></row>`
/// and `<row><field name="a">1</field></row>`.
fn xml(text: &str, opts: &FileOptions) -> Result<Records> {
    let tag = opts.row_tag.trim().trim_start_matches('<').trim_end_matches('>');
    if tag.is_empty() {
        return Err(Error::invalid("Give the tag that identifies a row"));
    }
    let mut reader = quick_xml::Reader::from_str(text);
    let mut columns: Vec<String> = Vec::new();
    let mut rows: Vec<(u64, Vec<(usize, Cell)>)> = Vec::new();
    let mut row: Option<(u64, Vec<(usize, Cell)>)> = None;
    // Open field: column, nesting depth and text so far.
    let mut field: Option<(usize, usize, String, bool)> = None;
    let mut counted = (0usize, 1u64);
    let column = |columns: &mut Vec<String>, name: String| match columns.iter().position(|c| *c == name) {
        Some(i) => i,
        None => {
            columns.push(name);
            columns.len() - 1
        }
    };
    loop {
        let event = reader.read_event().map_err(|e| {
            let at = (reader.error_position() as usize).min(text.len());
            let line = text.as_bytes()[..at].iter().filter(|b| **b == b'\n').count() + 1;
            Error::invalid(format!("XML, line {line}: {e}"))
        })?;
        match event {
            Event::Start(ref e) | Event::Empty(ref e) => {
                let empty = matches!(event, Event::Empty(_));
                let name = e.name().as_ref().to_string();
                if row.is_none() && name == tag {
                    let at = (reader.buffer_position() as usize).min(text.len());
                    counted.1 += text.as_bytes()[counted.0..at].iter().filter(|b| **b == b'\n').count() as u64;
                    counted.0 = at;
                    let values = attributes(e)?.into_iter().map(|(n, v)| (column(&mut columns, n), Cell::Text(v))).collect();
                    if empty {
                        rows.push((counted.1, values));
                    } else {
                        row = Some((counted.1, values));
                    }
                } else if let Some(r) = &mut row {
                    if let Some(f) = &mut field {
                        if !empty {
                            f.1 += 1;
                        }
                    } else {
                        let attrs = attributes(e)?;
                        let named = attrs.iter().find(|a| a.0 == "name").filter(|_| name == "field");
                        let i = column(&mut columns, named.map_or(name, |a| a.1.clone()));
                        let nil = attrs.iter().any(|a| a.0.ends_with("nil") && a.1 == "true");
                        if empty {
                            r.1.push((i, if nil { Cell::Null } else { Cell::Text(String::new()) }));
                        } else {
                            field = Some((i, 0, String::new(), nil));
                        }
                    }
                }
            }
            Event::Text(t) => {
                if let Some(f) = &mut field {
                    f.2.push_str(&t);
                }
            }
            Event::CData(t) => {
                if let Some(f) = &mut field {
                    f.2.push_str(&t);
                }
            }
            Event::GeneralRef(r) => {
                if let Some(f) = &mut field {
                    let name: &str = &r;
                    let entity = format!("&{name};");
                    f.2.push_str(&quick_xml::escape::unescape(&entity).map_err(xml_error)?);
                }
            }
            Event::End(e) => {
                if let Some(f) = &mut field {
                    if f.1 == 0 {
                        let (i, _, value, nil) = field.take().unwrap_or_default();
                        if let Some(r) = &mut row {
                            r.1.push((i, if nil { Cell::Null } else { Cell::Text(value) }));
                        }
                    } else {
                        f.1 -= 1;
                    }
                } else if e.name().as_ref() == tag {
                    rows.extend(row.take());
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    if rows.is_empty() {
        return Err(Error::invalid(format!("The file has no <{tag}> elements")));
    }
    // Every row gets every column: a small file with many names can ask for billions of cells.
    if rows.len() as u64 * columns.len() as u64 > MAX_SHEET_CELLS {
        return Err(Error::invalid(format!(
            "The XML file is too large to import: more than {} million cells (rows times columns). Split the file, or save it as CSV.",
            MAX_SHEET_CELLS / 1_000_000
        )));
    }
    let rows = rows
        .into_iter()
        .map(|(line, set)| {
            let mut values = vec![Cell::Null; columns.len()];
            for (i, v) in set {
                values[i] = v;
            }
            Record { line, values }
        })
        .collect();
    Ok(from_vec(columns, rows, opts.skip_rows))
}

// ------------------------------------------------------------- spreadsheet

fn excel_cell(d: &Data) -> Cell {
    match d {
        Data::Empty | Data::Error(_) => Cell::Null,
        Data::String(s) => Cell::Text(s.clone()),
        Data::Float(f) if f.fract() == 0.0 && f.abs() < 1e15 => Cell::Text(format!("{f:.0}")),
        Data::Float(f) => Cell::Text(f.to_string()),
        Data::Int(i) => Cell::Text(i.to_string()),
        Data::Bool(b) => Cell::Text(if *b { "1" } else { "0" }.into()),
        Data::DateTime(t) if t.is_duration() => {
            let secs = (t.as_f64() * 86_400.0).round() as i64;
            Cell::Text(format!("{:02}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60))
        }
        Data::DateTime(t) => {
            let (y, mo, d, h, mi, s, ms) = t.to_ymd_hms_milli();
            let date = format!("{y:04}-{mo:02}-{d:02}");
            let time = match ms {
                0 => format!("{h:02}:{mi:02}:{s:02}"),
                ms => format!("{h:02}:{mi:02}:{s:02}.{ms:03}"),
            };
            Cell::Text(match () {
                // A time of day without a date is stored before the first day.
                _ if t.as_f64() < 1.0 => time,
                _ if h == 0 && mi == 0 && s == 0 && ms == 0 => date,
                _ => format!("{date} {time}"),
            })
        }
        Data::DateTimeIso(s) => Cell::Text(s.replace('T', " ")),
        Data::DurationIso(s) => Cell::Text(s.clone()),
    }
}

/// The most cells a spreadsheet may take in memory: a million rows of forty
/// columns. A small file can claim billions, which would end the program.
const MAX_SHEET_CELLS: u64 = 40_000_000;

fn too_large() -> Error {
    Error::invalid(format!(
        "The spreadsheet is too large to import: more than {} million cells (rows times columns). \
         Delete stray values far from the data, split the file, or save it as CSV.",
        MAX_SHEET_CELLS / 1_000_000
    ))
}

/// An `.ods` file is unpacked into full rows and columns as it is opened, so
/// its repeat counts are added up first. Other files pass.
fn check_ods_size(path: &Path) -> Result<()> {
    let Ok(mut zip) = zip::ZipArchive::new(BufReader::new(File::open(path)?)) else { return Ok(()) };
    let Ok(content) = zip.by_name("content.xml") else { return Ok(()) };
    let mut xml = quick_xml::Reader::from_reader(BufReader::new(content));
    let mut buf = Vec::new();
    // Cells of the sheets done, and of the rows of this sheet.
    let (mut total, mut rows) = (0u64, 0u64);
    // This sheet: the row at hand, the rows that hold values and the widest.
    let (mut row, mut first, mut last, mut width) = (0u64, None, 0u64, 0u64);
    let (mut column, mut used, mut row_repeats) = (0u64, 0u64, 1u64);
    loop {
        buf.clear();
        // A file that cannot be read is left to the spreadsheet reader to report.
        let Ok(event) = xml.read_event_into(&mut buf) else { return Ok(()) };
        let repeats = |e: &BytesStart, name: &str| -> u64 {
            let value = e.try_get_attribute(name).ok().flatten();
            value.and_then(|a| a.value.parse().ok()).unwrap_or(1).min(1 << 21)
        };
        let has = |e: &BytesStart, name: &str| e.try_get_attribute(name).ok().flatten().is_some();
        match &event {
            Event::Start(e) | Event::Empty(e) => match e.name().as_ref() {
                "table:table-row" => (column, used, row_repeats) = (0, 0, repeats(e, "table:number-rows-repeated")),
                "table:table-cell" | "table:covered-table-cell" => {
                    column = (column + repeats(e, "table:number-columns-repeated")).min(16_384);
                    if matches!(event, Event::Start(_)) || has(e, "office:value-type") || has(e, "table:formula") {
                        used = column;
                    }
                }
                _ => {}
            },
            Event::End(e) if e.name().as_ref() == "table:table-row" => {
                if used > 0 {
                    first.get_or_insert(row);
                    last = row.saturating_add(row_repeats);
                    width = width.max(used);
                    rows = rows.saturating_add(used);
                }
                row = row.saturating_add(row_repeats);
            }
            Event::End(e) if e.name().as_ref() == "table:table" => {
                let dense = first.map_or(0, |f| (last - f).min(1 << 20) * width);
                total = total.saturating_add(dense.max(rows));
                (rows, row, first, last, width) = (0, 0, None, 0, 0);
            }
            Event::Eof => return Ok(()),
            _ => {}
        }
        if total.max(rows) > MAX_SHEET_CELLS {
            return Err(too_large());
        }
    }
}

fn workbook(path: &Path) -> Result<calamine::Sheets<BufReader<File>>> {
    check_ods_size(path)?;
    calamine::open_workbook_auto(path).map_err(|e| Error::invalid(format!("Cannot open {}: {e}", path.display())))
}

/// The sheet names of a spreadsheet.
pub fn sheet_names(path: &Path) -> Result<Vec<String>> {
    Ok(workbook(path)?.sheet_names())
}

/// The cells of one sheet that hold something, by row and column.
#[derive(Default)]
struct Sparse {
    rows: BTreeMap<u32, Vec<(u32, Cell)>>,
    cells: u64,
    /// First and last column used.
    columns: Option<(u32, u32)>,
}

impl Sparse {
    fn add(&mut self, row: u32, column: u32, data: &Data) -> Result<()> {
        if matches!(data, Data::Empty) {
            return Ok(());
        }
        let (first, last) = self.columns.unwrap_or((column, column));
        self.columns = Some((first.min(column), last.max(column)));
        self.rows.entry(row).or_default().push((column, excel_cell(data)));
        self.cells += 1;
        // Rows without cells are dropped, so only the others are filled out.
        let width = self.width() as u64;
        match self.cells.max(self.rows.len() as u64 * width) > MAX_SHEET_CELLS {
            true => Err(too_large()),
            false => Ok(()),
        }
    }

    fn width(&self) -> usize {
        self.columns.map_or(0, |(first, last)| (last - first) as usize + 1)
    }

    /// The used rows as records, each as wide as the sheet.
    fn into_records(self) -> impl Iterator<Item = Record> {
        let (width, left) = (self.width(), self.columns.map_or(0, |c| c.0));
        self.rows.into_iter().map(move |(row, cells)| {
            let mut values = vec![Cell::Null; width];
            for (column, cell) in cells {
                values[(column - left) as usize] = cell;
            }
            Record { line: row as u64 + 1, values }
        })
    }
}

/// Read a sheet cell by cell. The library's own sheet table has a place for
/// every cell between the first and the last used one.
fn sheet_cells(book: &mut calamine::Sheets<BufReader<File>>, sheet: &str) -> Result<Sparse> {
    let bad = |e: &dyn std::fmt::Display| Error::invalid(format!("Sheet {sheet}: {e}"));
    let mut out = Sparse::default();
    match book {
        calamine::Sheets::Xlsx(x) => {
            let mut cells = x.worksheet_cells_reader(sheet).map_err(|e| bad(&e))?;
            while let Some(c) = cells.next_cell().map_err(|e| bad(&e))? {
                let (row, column) = c.get_position();
                out.add(row, column, &Data::from(c.get_value().clone()))?;
            }
        }
        calamine::Sheets::Xlsb(x) => {
            let mut cells = x.worksheet_cells_reader(sheet).map_err(|e| bad(&e))?;
            while let Some(c) = cells.next_cell().map_err(|e| bad(&e))? {
                let (row, column) = c.get_position();
                out.add(row, column, &Data::from(c.get_value().clone()))?;
            }
        }
        // `.xls` and `.ods` are read whole on opening; their size is bounded
        // by the format and by `check_ods_size`.
        book => {
            let range = book.worksheet_range(sheet).map_err(|e| bad(&e))?;
            let (top, left) = range.start().unwrap_or_default();
            for (row, column, data) in range.used_cells() {
                out.add(top + row as u32, left + column as u32, data)?;
            }
        }
    }
    Ok(out)
}

fn excel(path: &Path, opts: &FileOptions) -> Result<Records> {
    let mut book = workbook(path)?;
    let sheet = match opts.sheet.is_empty() {
        true => book.sheet_names().first().cloned().ok_or_else(|| Error::invalid("The workbook has no sheets"))?,
        false => opts.sheet.clone(),
    };
    let cells = sheet_cells(&mut book, &sheet)?;
    let width = cells.width();
    let mut rows = cells.into_records();
    let mut columns = Vec::new();
    let mut data = Vec::new();
    if opts.has_header {
        if let Some(h) = rows.next() {
            columns = h
                .values
                .iter()
                .enumerate()
                .map(|(i, c)| c.as_text().filter(|t| !t.is_empty()).unwrap_or_else(|| format!("Column {}", i + 1)))
                .collect();
        }
    } else {
        columns = numbered(width);
    }
    data.extend(rows.filter(|r| r.values.iter().any(|c| !c.is_null())));
    Ok(from_vec(columns, data, opts.skip_rows))
}

/// Open a file for importing.
pub fn open(path: &Path, opts: &FileOptions) -> Result<Records> {
    let context = |e: Error| match e {
        Error::Io(io) => Error::invalid(format!("Cannot read {}: {io}", path.display())),
        e => e,
    };
    match opts.format {
        ImportFormat::Csv => {
            let encoding = charset_of(path, &opts.charset).map_err(context)?;
            let mut file = File::open(path).map_err(Error::from).map_err(context)?;
            file.seek(SeekFrom::Start(0))?;
            delimited(file, encoding, opts)
        }
        ImportFormat::Json => json(&read_text(path, &opts.charset).map_err(context)?, opts),
        ImportFormat::Xml => xml(&read_text(path, &opts.charset).map_err(context)?, opts),
        ImportFormat::Excel => excel(path, opts),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(data: &[u8], opts: &FileOptions) -> (Vec<String>, Vec<Record>) {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("f");
        std::fs::write(&p, data).unwrap();
        let r = open(&p, opts).unwrap();
        (r.columns, r.rows.map(|r| r.unwrap()).collect())
    }

    fn text(s: &str) -> Cell {
        Cell::Text(s.into())
    }

    #[test]
    fn csv_quotes_nulls_and_line_numbers() {
        let (cols, rows) = read("\u{feff}id,name\r\n1,\"x,\r\ny \"\"q\"\"\"\r\n\r\n2,NULL\n3,\"NULL\"\n4,".as_bytes(), &Default::default());
        assert_eq!(cols, ["id", "name"]);
        assert_eq!(rows.iter().map(|r| r.line).collect::<Vec<_>>(), [2, 5, 6, 7]);
        assert_eq!(rows[0].values[1], text("x,\r\ny \"q\""));
        assert_eq!(rows[1].values[1], Cell::Null);
        assert_eq!(rows[2].values[1], text("NULL"));
        assert_eq!(rows[3].values, [text("4"), text("")]);
    }

    #[test]
    fn csv_escape_custom_ends_and_no_header() {
        let o = FileOptions {
            delimiter: "||".into(),
            enclosure: Some('\''),
            escape: Some('\\'),
            line_end: LineEnd::Custom(";;".into()),
            has_header: false,
            skip_rows: 1,
            empty_as_null: true,
            ..Default::default()
        };
        let (cols, rows) = read(b"skip||me;;'a\\'b\\n'||\\N;;||x\\ty;;", &o);
        assert_eq!(cols, ["Column 1", "Column 2"]);
        assert_eq!(rows[0].values, [text("a'b\n"), Cell::Null]);
        assert_eq!(rows[1].values, [Cell::Null, text("x\ty")]);
    }

    #[test]
    fn character_sets() {
        let latin = read(b"n\ncaf\xe9\n", &Default::default());
        assert_eq!(latin.1[0].values[0], text("café"));
        let utf16: Vec<u8> = [0xFF, 0xFE].into_iter().chain("n\n日本\n".encode_utf16().flat_map(u16::to_le_bytes)).collect();
        assert_eq!(read(&utf16, &Default::default()).1[0].values[0], text("日本"));
        let forced = FileOptions { charset: "windows-1251".into(), ..Default::default() };
        assert_eq!(read(b"n\n\xc4\n", &forced).1[0].values[0], text("Д"));
    }

    #[test]
    fn json_objects_arrays_and_lines() {
        let o = FileOptions { format: ImportFormat::Json, ..Default::default() };
        let (cols, rows) = read(br#"[{"id":1,"n":"a"},{"id":2,"extra":true,"n":null}]"#, &o);
        assert_eq!(cols, ["id", "n", "extra"]);
        assert_eq!(rows[1].values, [text("2"), Cell::Null, text("1")]);
        let (_, rows) = read(b"{\"a\":1}\n\n{\"a\":2.5}\n", &o);
        assert_eq!((rows[1].line, rows[1].values[0].clone()), (3, text("2.5")));
    }

    #[test]
    fn xml_three_forms() {
        let o = FileOptions { format: ImportFormat::Xml, row_tag: "<person>".into(), ..Default::default() };
        let data = "<?xml version=\"1.0\"?>\n<list>\n<person id=\"1\" name=\"A &amp; B\"/>\n\
                    <person><id>2</id><name xsi:nil=\"true\"/></person>\n\
                    <person><field name=\"id\">3</field><field name=\"name\">x &lt; <![CDATA[<y>]]></field></person>\n</list>";
        let (cols, rows) = read(data.as_bytes(), &o);
        assert_eq!(cols, ["id", "name"]);
        assert_eq!(rows[0].values, [text("1"), text("A & B")]);
        assert_eq!(rows[1].values, [text("2"), Cell::Null]);
        assert_eq!(rows[2].values, [text("3"), text("x < <y>")]);
        assert_eq!(rows.iter().map(|r| r.line).collect::<Vec<_>>(), [3, 4, 5]);
    }

    #[test]
    fn spreadsheet() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("book.xlsx");
        let mut book = rust_xlsxwriter::Workbook::new();
        let date = rust_xlsxwriter::Format::new().set_num_format("yyyy-mm-dd");
        let sheet = book.add_worksheet();
        sheet.write_row(0, 0, ["id", "name", "born"]).unwrap();
        sheet.write_number(1, 0, 7.0).unwrap();
        sheet.write_string(1, 1, "é").unwrap();
        sheet.write_datetime_with_format(1, 2, rust_xlsxwriter::ExcelDateTime::from_ymd(2024, 2, 29).unwrap(), &date).unwrap();
        book.save(&p).unwrap();
        assert_eq!(sheet_names(&p).unwrap(), ["Sheet1"]);
        let r = open(&p, &FileOptions { format: ImportFormat::Excel, ..Default::default() }).unwrap();
        assert_eq!(r.columns, ["id", "name", "born"]);
        let rows: Vec<Record> = r.rows.map(|r| r.unwrap()).collect();
        assert_eq!(rows, [Record { line: 2, values: vec![text("7"), text("é"), text("2024-02-29")] }]);
    }

    fn excel_of(path: &Path) -> Result<Records> {
        open(path, &FileOptions { format: ImportFormat::Excel, ..Default::default() })
    }

    #[test]
    fn far_apart_cells_do_not_fill_memory() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("wide.xlsx");
        let mut book = rust_xlsxwriter::Workbook::new();
        let sheet = book.add_worksheet();
        sheet.write_string(0, 0, "a").unwrap();
        sheet.write_string(1_048_575, 16_383, "z").unwrap();
        book.save(&p).unwrap();
        // Two used rows: 32 thousand cells, not 17 billion.
        let r = excel_of(&p).unwrap();
        assert_eq!(r.columns.len(), 16_384);
        let rows: Vec<Record> = r.rows.map(|r| r.unwrap()).collect();
        assert_eq!((rows.len(), rows[0].line, rows[0].values[16_383].clone()), (1, 1_048_576, Cell::Text("z".into())));

        // Values at both ends of very many rows are refused.
        let mut book = rust_xlsxwriter::Workbook::new();
        let sheet = book.add_worksheet();
        for row in 0..3000 {
            sheet.write_number(row, 0, 1.0).unwrap();
            sheet.write_number(row, 16_383, 1.0).unwrap();
        }
        book.save(&p).unwrap();
        let e = excel_of(&p).map(drop).unwrap_err().to_string();
        assert!(e.contains("too large to import"), "{e}");
    }

    fn ods(path: &Path, rows: &str) {
        use std::io::Write as _;
        let mut zip = zip::ZipWriter::new(File::create(path).unwrap());
        let options = zip::write::SimpleFileOptions::default();
        zip.start_file("mimetype", options).unwrap();
        zip.write_all(b"application/vnd.oasis.opendocument.spreadsheet").unwrap();
        zip.start_file("META-INF/manifest.xml", options).unwrap();
        zip.write_all(b"<manifest:manifest xmlns:manifest=\"urn:oasis:names:tc:opendocument:xmlns:manifest:1.0\"/>").unwrap();
        zip.start_file("content.xml", options).unwrap();
        let content = format!(
            "<office:document-content xmlns:office=\"o\" xmlns:table=\"t\" xmlns:text=\"x\"><office:body><office:spreadsheet>\
             <table:table table:name=\"S\">{rows}</table:table></office:spreadsheet></office:body></office:document-content>"
        );
        zip.write_all(content.as_bytes()).unwrap();
        zip.finish().unwrap();
    }

    #[test]
    fn ods_repeat_counts_are_checked_before_opening() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("t.ods");
        let cell = |v: &str| format!("<table:table-cell office:value-type=\"string\"><text:p>{v}</text:p></table:table-cell>");
        let empty = "<table:table-cell table:number-columns-repeated=\"16000\"/>";
        // The padding office programs write at the end of rows and sheets.
        let padding = format!("<table:table-row table:number-rows-repeated=\"1048000\">{empty}</table:table-row>");
        ods(
            &p,
            &format!("<table:table-row>{}{empty}</table:table-row><table:table-row>{}</table:table-row>{padding}", cell("h"), cell("v")),
        );
        let r = excel_of(&p).unwrap();
        assert_eq!((r.columns, r.rows.count()), (vec!["h".to_string()], 1));
        // A few hundred bytes that claim sixteen billion cells.
        let bomb = format!("<table:table-row table:number-rows-repeated=\"1048000\">{}{empty}{}</table:table-row>", cell("a"), cell("z"));
        ods(&p, &bomb);
        let e = excel_of(&p).map(drop).unwrap_err().to_string();
        assert!(e.contains("too large to import"), "{e}");
    }

    #[test]
    fn xml_with_too_many_cells_is_refused() {
        // 7000 rows, each with a column of its own.
        let xml: String = (0..7000).map(|i| format!("<row a{i}=\"1\"/>")).collect();
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("f.xml");
        std::fs::write(&p, format!("<data>{xml}</data>")).unwrap();
        let opts = FileOptions { format: ImportFormat::Xml, row_tag: "row".into(), ..Default::default() };
        let e = open(&p, &opts).map(|_| ()).unwrap_err().to_string();
        assert!(e.contains("too large"), "{e}");
    }
}
