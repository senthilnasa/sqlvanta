//! Export and import of collections (JSON, JSON Lines, CSV) and backups.
//!
//! A backup is a zip file:
//!
//! * `manifest.json`: `{"format": "sqlvanta-mongodb-backup", "version": 1,
//!   "database", "created", "collections": [{"name", "type", "options",
//!   "indexes", "documents", "file"}]}`; `options` and `indexes` are Extended
//!   JSON as returned by `listCollections` and `listIndexes`.
//! * one `data/<n>.jsonl` per collection: one Extended JSON document per line,
//!   with every BSON type kept (see [`super::json`]).

use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

use futures_util::TryStreamExt;
use mongodb::bson::{doc, Bson, Document};

use super::data::CollectionInfo;
use super::{err, json, MongoSession};
use crate::db::CancelToken;
use crate::{Error, Result};

const FORMAT: &str = "sqlvanta-mongodb-backup";
/// Documents sent in one insert.
const BATCH: usize = 500;
/// The most `manifest.json` of a backup may take, unpacked.
const MAX_MANIFEST: u64 = 64 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FileFormat {
    /// One array of documents.
    Json,
    /// One document per line.
    #[default]
    JsonLines,
    Csv,
}

impl FileFormat {
    pub const ALL: [FileFormat; 3] = [FileFormat::JsonLines, FileFormat::Json, FileFormat::Csv];

    pub fn label(self) -> &'static str {
        match self {
            FileFormat::Json => "JSON (array)",
            FileFormat::JsonLines => "JSON Lines",
            FileFormat::Csv => "CSV",
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            FileFormat::Json => "json",
            FileFormat::JsonLines => "jsonl",
            FileFormat::Csv => "csv",
        }
    }

    pub fn of(path: &Path) -> Self {
        match path.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase).as_deref() {
            Some("json") => FileFormat::Json,
            Some("csv" | "tsv") => FileFormat::Csv,
            _ => FileFormat::JsonLines,
        }
    }
}

/// What to do with a document whose `_id` (or unique key) is already there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OnDuplicate {
    #[default]
    Stop,
    Skip,
    Replace,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ImportReport {
    pub inserted: u64,
    pub replaced: u64,
    pub skipped: u64,
}

/// CSV text of one value.
fn csv_value(v: &Bson) -> String {
    match v {
        Bson::String(s) => s.clone(),
        Bson::Null => String::new(),
        Bson::ObjectId(o) => o.to_hex(),
        Bson::DateTime(d) => json::date_text(*d).unwrap_or_else(|| json::compact(v)),
        Bson::Decimal128(d) => d.to_string(),
        Bson::Int32(n) => n.to_string(),
        Bson::Int64(n) => n.to_string(),
        other => json::compact(other),
    }
}

/// The value of a CSV field, with its type guessed; `None` for an empty one.
fn typed(text: &str) -> Option<Bson> {
    if text.is_empty() {
        return None;
    }
    let number =
        text.parse::<i64>().ok().filter(|_| !text.starts_with('+') && (text == "0" || !text.trim_start_matches('-').starts_with('0')));
    if let Some(n) = number {
        return Some(i32::try_from(n).map_or(Bson::Int64(n), Bson::Int32));
    }
    let real = text.contains(['.', 'e', 'E']) && !text.starts_with(['0', '+']) || text.starts_with("0.");
    if let Some(f) = text.parse::<f64>().ok().filter(|f| real && f.is_finite()) {
        return Some(Bson::Double(f));
    }
    if matches!(text, "true" | "false") {
        return Some(Bson::Boolean(text == "true"));
    }
    if text.len() >= 20 && text.as_bytes()[10] == b'T' {
        if let Some(d) = json::parse_date(text) {
            return Some(Bson::DateTime(d));
        }
    }
    if text.starts_with(['{', '[']) {
        if let Ok(v) = json::parse(text) {
            return Some(v);
        }
    }
    Some(Bson::String(text.to_string()))
}

/// Set `a.b.c` in a document.
fn set_path(d: &mut Document, path: &str, value: Bson) {
    match path.split_once('.') {
        None => {
            d.insert(path, value);
        }
        Some((head, rest)) => {
            if !matches!(d.get(head), Some(Bson::Document(_))) {
                d.insert(head, Document::new());
            }
            if let Ok(inner) = d.get_document_mut(head) {
                set_path(inner, rest, value);
            }
        }
    }
}

/// The documents of a file, one at a time.
pub fn read_documents(path: &Path, format: FileFormat, detect_types: bool) -> Result<Box<dyn Iterator<Item = Result<Document>> + Send>> {
    match format {
        FileFormat::Csv => {
            let delimiter = if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("tsv")) { b'\t' } else { b',' };
            let mut reader = csv::ReaderBuilder::new().delimiter(delimiter).from_path(path)?;
            let names: Vec<String> = reader.headers()?.iter().map(str::to_string).collect();
            let rows = reader.into_records().map(move |r| {
                let mut d = Document::new();
                for (name, text) in names.iter().zip(r?.iter()) {
                    let value = if detect_types { typed(text) } else { Some(Bson::String(text.into())) };
                    if let Some(v) = value {
                        set_path(&mut d, name, v);
                    }
                }
                Ok(d)
            });
            Ok(Box::new(rows))
        }
        FileFormat::JsonLines => {
            let lines = BufReader::new(File::open(path)?).lines().enumerate();
            Ok(Box::new(lines.filter_map(|(i, line)| match line {
                Ok(l) if l.trim().is_empty() => None,
                Ok(l) => {
                    Some(json::parse_document(l.trim_start_matches('\u{feff}')).map_err(|e| Error::invalid(format!("Line {}: {e}", i + 1))))
                }
                Err(e) => Some(Err(e.into())),
            })))
        }
        FileFormat::Json => {
            let mut text = String::new();
            File::open(path)?.read_to_string(&mut text)?;
            let values = match json::parse(text.trim_start_matches('\u{feff}'))? {
                Bson::Array(a) => a,
                one => vec![one],
            };
            Ok(Box::new(values.into_iter().map(|v| match v {
                Bson::Document(d) => Ok(d),
                _ => Err(Error::invalid("The array holds something that is not a document")),
            })))
        }
    }
}

/// Write to `path`, through a temporary file so that a failure leaves no half.
struct Output {
    part: PathBuf,
    path: PathBuf,
}

impl Output {
    fn new(path: &Path) -> (Self, PathBuf) {
        let mut part = path.as_os_str().to_owned();
        part.push(".part");
        let part = PathBuf::from(part);
        (Self { part: part.clone(), path: path.to_path_buf() }, part)
    }

    fn keep(self) -> Result<()> {
        std::fs::rename(&self.part, &self.path)?;
        Ok(())
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.part);
    }
}

fn check(cancel: &CancelToken) -> Result<()> {
    if cancel.is_cancelled() {
        return Err(Error::Cancelled);
    }
    Ok(())
}

impl MongoSession {
    /// Write the matching documents to a file; returns how many.
    #[allow(clippy::too_many_arguments)]
    pub async fn export(
        &self,
        db: &str,
        coll: &str,
        filter: Document,
        format: FileFormat,
        path: &Path,
        cancel: &CancelToken,
        mut progress: impl FnMut(u64) + Send,
    ) -> Result<u64> {
        let collection = self.client.database(db).collection::<Document>(coll);
        let (output, part) = Output::new(path);
        let mut out = BufWriter::new(File::create(&part)?);
        // CSV needs every column before the first row.
        let mut names: Vec<String> = Vec::new();
        if format == FileFormat::Csv {
            let mut cursor = collection.find(filter.clone()).await.map_err(err)?;
            let mut known = std::collections::HashSet::new();
            while let Some(d) = cursor.try_next().await.map_err(err)? {
                check(cancel)?;
                for k in d.keys() {
                    if known.insert(k.clone()) {
                        names.push(k.clone());
                    }
                }
            }
            names.sort_by_key(|n| n != "_id");
        }
        let mut cursor = collection.find(filter).await.map_err(err)?;
        let mut count = 0;
        let mut csv = csv::Writer::from_writer(Vec::new());
        match format {
            FileFormat::Json => out.write_all(b"[\n")?,
            FileFormat::Csv if !names.is_empty() => csv.write_record(&names)?,
            _ => {}
        }
        while let Some(d) = cursor.try_next().await.map_err(err)? {
            check(cancel)?;
            match format {
                FileFormat::Json => {
                    if count > 0 {
                        out.write_all(b",\n")?;
                    }
                    out.write_all(json::compact_document(&d).as_bytes())?;
                }
                FileFormat::JsonLines => {
                    out.write_all(json::compact_document(&d).as_bytes())?;
                    out.write_all(b"\n")?;
                }
                FileFormat::Csv => csv.write_record(names.iter().map(|n| d.get(n).map(csv_value).unwrap_or_default()))?,
            }
            if format == FileFormat::Csv {
                csv.flush()?;
                out.write_all(csv.get_ref())?;
                csv = csv::Writer::from_writer(Vec::new());
            }
            count += 1;
            if count % 1000 == 0 {
                progress(count);
            }
        }
        if format == FileFormat::Json {
            out.write_all(if count > 0 { b"\n]\n" } else { b"]\n" })?;
        }
        if format == FileFormat::Csv && count == 0 && !names.is_empty() {
            csv.flush()?;
            out.write_all(csv.get_ref())?;
        }
        out.flush()?;
        drop(out);
        output.keep()?;
        progress(count);
        Ok(count)
    }

    /// Insert `batch`, handling documents that are already there.
    async fn insert_batch(&self, db: &str, coll: &str, batch: &[Document], on: OnDuplicate, report: &mut ImportReport) -> Result<()> {
        use mongodb::error::ErrorKind;
        let collection = self.client.database(db).collection::<Document>(coll);
        let ordered = on == OnDuplicate::Stop;
        let result = collection.insert_many(batch).ordered(ordered).await;
        let Err(e) = result else {
            report.inserted += batch.len() as u64;
            return Ok(());
        };
        let ErrorKind::InsertMany(ref failed) = *e.kind else { return Err(err(e)) };
        let errors = failed.write_errors.clone().unwrap_or_default();
        if errors.is_empty() || failed.write_concern_error.is_some() {
            return Err(err(e));
        }
        if let Some(bad) = errors.iter().find(|w| w.code != 11000 || on == OnDuplicate::Stop) {
            report.inserted += if ordered { bad.index as u64 } else { (batch.len() - errors.len()) as u64 };
            return Err(Error::invalid(format!("After {} documents: {} (code {})", report.inserted, bad.message, bad.code)));
        }
        report.inserted += (batch.len() - errors.len()) as u64;
        for w in errors {
            let document = &batch[w.index];
            match (on, document.get("_id")) {
                (OnDuplicate::Replace, Some(id)) => {
                    let done = collection.replace_one(doc! { "_id": { "$eq": id.clone() } }, document).await.map_err(err)?;
                    if done.matched_count == 1 {
                        report.replaced += 1;
                    } else {
                        // Another unique index refused it.
                        report.skipped += 1;
                    }
                }
                _ => report.skipped += 1,
            }
        }
        Ok(())
    }

    /// Insert documents from `source` in batches.
    async fn insert_all(
        &self,
        db: &str,
        coll: &str,
        source: impl Iterator<Item = Result<Document>>,
        on: OnDuplicate,
        cancel: &CancelToken,
        progress: &mut (impl FnMut(u64) + Send),
    ) -> Result<ImportReport> {
        let mut report = ImportReport::default();
        let mut batch = Vec::with_capacity(BATCH);
        let mut bytes = 0;
        for d in source {
            let d = d?;
            bytes += mongodb::bson::to_vec(&d).map_or(0, |v| v.len());
            batch.push(d);
            if batch.len() >= BATCH || bytes > 8 << 20 {
                check(cancel)?;
                self.insert_batch(db, coll, &batch, on, &mut report).await?;
                batch.clear();
                bytes = 0;
                progress(report.inserted + report.replaced + report.skipped);
            }
        }
        if !batch.is_empty() {
            check(cancel)?;
            self.insert_batch(db, coll, &batch, on, &mut report).await?;
        }
        progress(report.inserted + report.replaced + report.skipped);
        Ok(report)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn import(
        &self,
        db: &str,
        coll: &str,
        path: &Path,
        format: FileFormat,
        detect_types: bool,
        on: OnDuplicate,
        cancel: &CancelToken,
        mut progress: impl FnMut(u64) + Send,
    ) -> Result<ImportReport> {
        self.writable()?;
        // Read it all once, so that a broken file changes nothing.
        for d in read_documents(path, format, detect_types)? {
            d?;
        }
        let source = read_documents(path, format, detect_types)?;
        self.insert_all(db, coll, source, on, cancel, &mut progress).await
    }

    /// Back up `collections` of a database (empty = all) into a zip file.
    pub async fn backup(
        &self,
        db: &str,
        collections: &[String],
        path: &Path,
        cancel: &CancelToken,
        mut progress: impl FnMut(&str, u64) + Send,
    ) -> Result<u64> {
        let all = self.collections(db).await?;
        let chosen: Vec<&CollectionInfo> = all.iter().filter(|c| collections.is_empty() || collections.contains(&c.name)).collect();
        if chosen.is_empty() {
            return Err(Error::invalid(format!("Nothing to back up in {db}")));
        }
        let zip_err = |e: zip::result::ZipError| Error::invalid(format!("Cannot write the backup: {e}"));
        let (output, part) = Output::new(path);
        let mut zip = zip::ZipWriter::new(File::create(&part)?);
        let options = zip::write::SimpleFileOptions::default().large_file(true);
        let mut entries = Vec::new();
        let mut total = 0;
        for (n, c) in chosen.iter().enumerate() {
            let indexes = if c.is_view() { Vec::new() } else { self.indexes(db, &c.name).await? };
            let mut count = 0_u64;
            let mut file = String::new();
            if !c.is_view() {
                file = format!("data/{n}.jsonl");
                zip.start_file(file.as_str(), options).map_err(zip_err)?;
                let collection = self.client.database(db).collection::<Document>(&c.name);
                let mut cursor = collection.find(Document::new()).await.map_err(err)?;
                while let Some(d) = cursor.try_next().await.map_err(err)? {
                    check(cancel)?;
                    if !json::survives(&d) && d.values().any(|v| matches!(v, Bson::DbPointer(_))) {
                        return Err(Error::invalid(format!("{} holds a DBPointer value, which cannot be written", c.name)));
                    }
                    zip.write_all(json::compact_document(&d).as_bytes())?;
                    zip.write_all(b"\n")?;
                    count += 1;
                    if count % 1000 == 0 {
                        progress(&c.name, count);
                    }
                }
            }
            total += count;
            progress(&c.name, count);
            entries.push(doc! {
                "name": &c.name, "type": &c.kind, "options": c.options.clone(),
                "indexes": indexes.into_iter().map(Bson::Document).collect::<Vec<_>>(),
                "documents": count as i64, "file": file,
            });
        }
        let manifest = doc! {
            "format": FORMAT, "version": 1, "database": db, "created": chrono::Utc::now().to_rfc3339(),
            "collections": entries.into_iter().map(Bson::Document).collect::<Vec<_>>(),
        };
        zip.start_file("manifest.json", options).map_err(zip_err)?;
        zip.write_all(json::pretty_document(&manifest).as_bytes())?;
        zip.finish().map_err(zip_err)?;
        output.keep()?;
        Ok(total)
    }

    /// Restore the chosen collections (empty = all) into `db`. Existing ones
    /// are dropped first when `replace` is set, else they are refused.
    pub async fn restore(
        &self,
        db: &str,
        path: &Path,
        collections: &[String],
        replace: bool,
        cancel: &CancelToken,
        mut progress: impl FnMut(&str, u64) + Send,
    ) -> Result<u64> {
        self.writable()?;
        let manifest = read_manifest(path)?;
        let chosen: Vec<&Entry> = manifest.collections.iter().filter(|c| collections.is_empty() || collections.contains(&c.name)).collect();
        let existing = self.collections(db).await?;
        let taken: Vec<&str> = chosen.iter().filter(|c| existing.iter().any(|e| e.name == c.name)).map(|c| c.name.as_str()).collect();
        if !replace && !taken.is_empty() {
            return Err(Error::invalid(format!("Already there: {}. Choose to replace them or another database.", taken.join(", "))));
        }
        let mut total = 0;
        // Views last: their source must exist.
        let (views, plain): (Vec<&Entry>, Vec<&Entry>) = chosen.into_iter().partition(|c| c.kind == "view");
        let ordered: Vec<&Entry> = plain.into_iter().chain(views).collect();
        // All of it is read before anything is dropped, so that a broken backup changes nothing.
        let unpacked = unpack(path, &ordered, cancel)?;
        for (c, data) in ordered.iter().zip(&unpacked) {
            check(cancel)?;
            if existing.iter().any(|e| e.name == c.name) {
                self.drop_collection(db, &c.name).await?;
            }
            self.create_collection(db, &c.name, c.options.clone()).await?;
            // A view has no data.
            let Some(data) = data else { continue };
            // Indexes after the data, which is faster; time series keep the
            // index the server made.
            let source = read_documents(&data.part, FileFormat::JsonLines, false)?;
            // A validator would refuse documents it was added after.
            let source = self.insert_restored(db, &c.name, source, cancel, |n| progress(&c.name, n)).await?;
            total += source;
            let indexes: Vec<Bson> = c
                .indexes
                .iter()
                .filter(|i| i.get_str("name") != Ok("_id_"))
                .map(|i| {
                    let mut i = i.clone();
                    i.remove("v");
                    i.remove("ns");
                    // A text index is listed with internal keys.
                    if let Ok(weights) = i.get_document("weights").cloned() {
                        if i.get_document("key").is_ok_and(|k| k.contains_key("_fts")) {
                            let mut key = Document::new();
                            for (k, v) in i.get_document("key").cloned().unwrap_or_default() {
                                match k.as_str() {
                                    "_fts" => key.extend(weights.keys().map(|w| (w.clone(), Bson::String("text".into())))),
                                    "_ftsx" => {}
                                    _ => {
                                        key.insert(k, v);
                                    }
                                }
                            }
                            i.insert("key", key);
                        }
                    }
                    Bson::Document(i)
                })
                .collect();
            if !indexes.is_empty() {
                self.command(db, doc! { "createIndexes": &c.name, "indexes": indexes }).await?;
            }
        }
        Ok(total)
    }

    async fn insert_restored(
        &self,
        db: &str,
        coll: &str,
        source: impl Iterator<Item = Result<Document>>,
        cancel: &CancelToken,
        mut progress: impl FnMut(u64) + Send,
    ) -> Result<u64> {
        let collection = self.client.database(db).collection::<Document>(coll);
        let mut batch = Vec::with_capacity(BATCH);
        let (mut total, mut bytes) = (0, 0);
        let mut source = source.peekable();
        while let Some(d) = source.next() {
            let d = d?;
            bytes += mongodb::bson::to_vec(&d).map_or(0, |v| v.len());
            batch.push(d);
            if batch.len() >= BATCH || bytes > 8 << 20 || source.peek().is_none() {
                check(cancel)?;
                collection.insert_many(&batch).bypass_document_validation(true).await.map_err(err)?;
                total += batch.len() as u64;
                batch.clear();
                bytes = 0;
                progress(total);
            }
        }
        Ok(total)
    }
}

#[derive(Debug, Clone)]
pub struct Entry {
    pub name: String,
    pub kind: String,
    pub options: Document,
    pub indexes: Vec<Document>,
    pub documents: i64,
    pub file: String,
}

#[derive(Debug, Clone)]
pub struct Manifest {
    pub database: String,
    pub created: String,
    pub collections: Vec<Entry>,
}

/// The most bytes to unpack from a data entry: what it declares, and never a
/// size that only a zip bomb would reach.
fn unpack_limit(declared: u64, compressed: u64) -> u64 {
    declared.min(compressed.saturating_mul(200).saturating_add(100 << 20))
}

/// Copy at most `limit` bytes; more than that is an error.
fn copy_capped(from: impl Read, to: &mut impl Write, limit: u64) -> Result<()> {
    if std::io::copy(&mut from.take(limit.saturating_add(1)), to)? > limit {
        return Err(Error::invalid("Cannot read the backup: a data entry unpacks to more than it should"));
    }
    Ok(())
}

/// Unpack the data of `entries` to temporary files (none for a view), as the
/// reader cannot cross awaits, and read each through once. The files are
/// removed when the result is dropped.
fn unpack(path: &Path, entries: &[&Entry], cancel: &CancelToken) -> Result<Vec<Option<Output>>> {
    let zip_err = |e: zip::result::ZipError| Error::invalid(format!("Cannot read the backup: {e}"));
    let mut zip = zip::ZipArchive::new(File::open(path)?).map_err(zip_err)?;
    let mut out = Vec::with_capacity(entries.len());
    for c in entries {
        check(cancel)?;
        if c.kind == "view" {
            out.push(None);
            continue;
        }
        let temp = std::env::temp_dir().join(format!("sqlvanta-restore-{}.jsonl", uuid::Uuid::new_v4()));
        let guard = Output { part: temp.clone(), path: PathBuf::new() };
        let data = zip.by_name(&c.file).map_err(zip_err)?;
        let limit = unpack_limit(data.size(), data.compressed_size());
        copy_capped(data, &mut File::create(&temp)?, limit)?;
        for d in read_documents(&temp, FileFormat::JsonLines, false)? {
            check(cancel)?;
            d?;
        }
        out.push(Some(guard));
    }
    Ok(out)
}

/// What a backup holds.
pub fn read_manifest(path: &Path) -> Result<Manifest> {
    let bad = |what: String| Error::invalid(format!("Not a SQLvanta MongoDB backup: {what}"));
    let mut zip = zip::ZipArchive::new(File::open(path)?).map_err(|e| bad(e.to_string()))?;
    let mut bytes = Vec::new();
    zip.by_name("manifest.json").map_err(|e| bad(e.to_string()))?.take(MAX_MANIFEST + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_MANIFEST {
        return Err(bad("manifest.json is larger than 64 MB".into()));
    }
    let text = String::from_utf8(bytes).map_err(|e| bad(e.to_string()))?;
    let m = json::parse_document(&text)?;
    if m.get_str("format") != Ok(FORMAT) {
        return Err(bad("unknown format".into()));
    }
    if m.get_i32("version") != Ok(1) {
        return Err(bad("made by a newer version".into()));
    }
    let collections = m
        .get_array("collections")
        .map_err(|_| bad("no collections".into()))?
        .iter()
        .filter_map(Bson::as_document)
        .map(|c| Entry {
            name: c.get_str("name").unwrap_or("").into(),
            kind: c.get_str("type").unwrap_or("collection").into(),
            options: c.get_document("options").cloned().unwrap_or_default(),
            indexes: c.get_array("indexes").map(|a| a.iter().filter_map(Bson::as_document).cloned().collect()).unwrap_or_default(),
            documents: c.get_i64("documents").or_else(|_| c.get_i32("documents").map(i64::from)).unwrap_or(0),
            file: c.get_str("file").unwrap_or("").into(),
        })
        .collect();
    Ok(Manifest { database: m.get_str("database").unwrap_or("").into(), created: m.get_str("created").unwrap_or("").into(), collections })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csv_fields_get_types() {
        assert_eq!(typed("42"), Some(Bson::Int32(42)));
        assert_eq!(typed("-7000000000"), Some(Bson::Int64(-7_000_000_000)));
        assert_eq!(typed("007"), Some(Bson::String("007".into())));
        assert_eq!(typed("1.5"), Some(Bson::Double(1.5)));
        assert_eq!(typed("0.5"), Some(Bson::Double(0.5)));
        assert_eq!(typed("true"), Some(Bson::Boolean(true)));
        assert!(matches!(typed("2024-01-02T03:04:05Z"), Some(Bson::DateTime(_))));
        assert!(matches!(typed("{\"a\": 1}"), Some(Bson::Document(_))));
        assert_eq!(typed("{broken"), Some(Bson::String("{broken".into())));
        assert_eq!(typed(""), None);
        let mut d = Document::new();
        set_path(&mut d, "a.b", Bson::Int32(1));
        set_path(&mut d, "a.c", Bson::Int32(2));
        assert_eq!(d, doc! {"a": {"b": 1, "c": 2}});
    }

    fn zip_of(path: &Path, entries: &[(&str, &[u8])]) {
        let mut zip = zip::ZipWriter::new(File::create(path).unwrap());
        for (name, data) in entries {
            zip.start_file(*name, zip::write::SimpleFileOptions::default()).unwrap();
            zip.write_all(data).unwrap();
        }
        zip.finish().unwrap();
    }

    #[test]
    fn a_backup_is_read_through_before_anything_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("b.zip");
        zip_of(&path, &[("data/0.jsonl", b"{\"a\": 1}\n"), ("data/1.jsonl", b"{\"a\": 1}\n{broken\n")]);
        let entry = |file: &str| Entry {
            name: "c".into(),
            kind: "collection".into(),
            options: Document::new(),
            indexes: Vec::new(),
            documents: 1,
            file: file.into(),
        };
        let (good, broken, missing) = (entry("data/0.jsonl"), entry("data/1.jsonl"), entry("data/2.jsonl"));
        let cancel = CancelToken::default();
        assert!(unpack(&path, &[&good], &cancel).unwrap()[0].is_some());
        assert!(unpack(&path, &[&good, &broken], &cancel).is_err());
        assert!(unpack(&path, &[&good, &missing], &cancel).is_err());
    }

    #[test]
    fn unpacking_stops_at_the_limit() {
        assert_eq!(unpack_limit(10, 1000), 10);
        assert_eq!(unpack_limit(u64::MAX, 1), 200 + (100 << 20));
        let mut out = Vec::new();
        copy_capped(&b"12345"[..], &mut out, 5).unwrap();
        assert!(copy_capped(&b"123456"[..], &mut Vec::new(), 5).is_err());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("b.zip");
        zip_of(&path, &[("manifest.json", &vec![b' '; MAX_MANIFEST as usize + 1])]);
        let e = read_manifest(&path).unwrap_err().to_string();
        assert!(e.contains("larger than 64 MB"), "{e}");
    }
}
