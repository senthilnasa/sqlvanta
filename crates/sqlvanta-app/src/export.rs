//! Export of results and tables: quick copies to the clipboard and the
//! "Export as…" dialog that writes files.

use crate::i18n::tr;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use egui::RichText;
use sqlvanta_core::db::data::BrowseRequest;
use sqlvanta_core::db::meta::ObjectKind;
use sqlvanta_core::db::{CancelToken, ExecOptions, ResultSet};
use sqlvanta_core::engine::{Dialect, Session};
use sqlvanta_core::io::export::{as_text_in_spreadsheets, export_browse, export_result, ExportFormat, ExportOptions, CHARSETS};

use crate::runtime::{self, Task};
use crate::theme;
use crate::widgets::prefs;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Csv,
    Tsv,
    Json,
    Sql,
    Markdown,
}

impl Format {
    pub const ALL: [Format; 5] = [Format::Csv, Format::Tsv, Format::Json, Format::Sql, Format::Markdown];
    pub fn label(self) -> &'static str {
        match self {
            Format::Csv => "CSV",
            Format::Tsv => tr("TSV (for Excel)"),
            Format::Json => "JSON",
            Format::Sql => "SQL INSERT",
            Format::Markdown => "Markdown",
        }
    }
}

/// `no_formulas`: for pasting into a spreadsheet, see
/// [`as_text_in_spreadsheets`].
fn delimited(rs: &ResultSet, delim: u8, no_formulas: bool) -> String {
    let mut w = csv::WriterBuilder::new().delimiter(delim).from_writer(Vec::new());
    let text = |t: String, numeric: bool| match no_formulas && !numeric {
        true => as_text_in_spreadsheets(&t).into_owned(),
        false => t,
    };
    let _ = w.write_record(rs.columns.iter().map(|c| text(c.name.clone(), false)));
    for row in &rs.rows {
        let _ = w.write_record(row.iter().zip(&rs.columns).map(|(c, m)| text(c.as_text().unwrap_or_default(), m.numeric)));
    }
    String::from_utf8(w.into_inner().unwrap_or_default()).unwrap_or_default()
}

/// `INSERT` statements in the server's own quoting.
fn sql_inserts(rs: &ResultSet, table: &str, dialect: Dialect, per_insert: usize) -> String {
    let cols: Vec<String> = rs.columns.iter().map(|c| dialect.quote_ident(&c.name)).collect();
    let mut out = String::new();
    for chunk in rs.rows.chunks(per_insert.max(1)) {
        out.push_str(&format!("INSERT INTO {} ({}) VALUES\n", dialect.quote_ident(table), cols.join(", ")));
        let vals: Vec<String> = chunk
            .iter()
            .map(|row| {
                let v: Vec<String> =
                    row.iter().zip(&rs.columns).map(|(c, m)| crate::tabs::datagen::literal(dialect, c, m.numeric)).collect();
                format!("  ({})", v.join(", "))
            })
            .collect();
        out.push_str(&vals.join(",\n"));
        out.push_str(";\n");
    }
    out
}

/// Render a result set in a format. `table` names the target of INSERTs.
pub fn render(rs: &ResultSet, f: Format, table: &str, dialect: Dialect) -> String {
    match f {
        Format::Csv => delimited(rs, b',', false),
        // What a paste into Excel reads.
        Format::Tsv => delimited(rs, b'\t', true),
        Format::Json => {
            let rows: Vec<serde_json::Value> = rs
                .rows
                .iter()
                .map(|row| {
                    let mut m = serde_json::Map::new();
                    for (c, v) in rs.columns.iter().zip(row) {
                        m.insert(c.name.clone(), v.to_json(c.numeric));
                    }
                    serde_json::Value::Object(m)
                })
                .collect();
            serde_json::to_string_pretty(&rows).unwrap_or_default()
        }
        Format::Sql => sql_inserts(rs, table, dialect, 200),
        Format::Markdown => {
            let esc = |s: String| s.replace('&', "&amp;").replace('<', "&lt;").replace('|', "\\|").replace('\n', " ");
            let mut out = format!("| {} |\n", rs.columns.iter().map(|c| esc(c.name.clone())).collect::<Vec<_>>().join(" | "));
            out.push_str(&format!("|{}\n", " --- |".repeat(rs.columns.len())));
            for row in &rs.rows {
                out.push_str(&format!(
                    "| {} |\n",
                    row.iter().map(|c| esc(c.as_text().unwrap_or_else(|| "NULL".into()))).collect::<Vec<_>>().join(" | ")
                ));
            }
            out
        }
    }
}

/// Where the exported rows come from.
#[derive(Clone)]
pub enum ExportSource {
    /// Rows already on screen.
    Rows,
    /// Every row of a table, with the filters and order of the view.
    Table { session: Arc<Session>, req: BrowseRequest },
    /// Every row of a query, run again without the row limit.
    Query { session: Arc<Session>, database: Option<String>, sql: String },
}

/// The "Export as…" dialog.
pub struct ExportJob {
    source: ExportSource,
    shown: Option<Arc<ResultSet>>,
    all: bool,
    opts: ExportOptions,
    /// SQL: write `CREATE TABLE` first.
    create: bool,
    open_after: bool,
    columns: Vec<(String, bool)>,
    task: Task<Result<(u64, PathBuf), String>>,
    /// Rows written so far, and the Stop button.
    written: Arc<AtomicU64>,
    cancel: CancelToken,
    error: Option<String>,
}

impl ExportJob {
    pub fn new(source: ExportSource, shown: Option<Arc<ResultSet>>, name: &str, dialect: Dialect) -> Self {
        let columns = shown.as_ref().map(|r| r.columns.iter().map(|c| (c.name.clone(), true)).collect()).unwrap_or_default();
        let (remembered, open_after) = prefs::get(|p| (p.export.clone(), p.open_exported));
        let opts = ExportOptions {
            sql_table: name.into(),
            sql_schema: None,
            title: name.into(),
            dialect,
            columns: Vec::new(),
            sql_create: String::new(),
            ..remembered.unwrap_or_default()
        };
        Self {
            all: !matches!(source, ExportSource::Rows),
            source,
            shown,
            opts,
            create: false,
            open_after,
            columns,
            task: Task::idle(),
            written: Default::default(),
            cancel: CancelToken::new(),
            error: None,
        }
    }

    fn start(&mut self, ctx: &egui::Context, path: PathBuf) {
        let source = if self.all { self.source.clone() } else { ExportSource::Rows };
        let shown = self.shown.clone();
        let mut opts = self.opts.clone();
        let keep: Vec<bool> = self.columns.iter().map(|c| c.1).collect();
        let create = self.create && opts.format == ExportFormat::Sql;
        let (written, cancel) = (self.written.clone(), CancelToken::new());
        written.store(0, Ordering::Relaxed);
        self.cancel = cancel.clone();
        self.error = None;
        prefs::update(|p| {
            p.export = Some(self.opts.clone());
            p.open_exported = self.open_after;
        });
        let repaint = ctx.clone();
        self.task = runtime::spawn(ctx, async move {
            let rs = match source {
                ExportSource::Rows => shown.ok_or(tr("Nothing to export"))?,
                ExportSource::Table { session, req } => {
                    // Written while it is read, so any size fits in memory.
                    let mut c = session.conn().await.map_err(|e| e.to_string())?;
                    if keep.iter().any(|k| !k) {
                        let names = shown.iter().flat_map(|s| s.columns.iter().map(|c| c.name.clone()));
                        opts.columns = names.zip(&keep).filter(|(_, k)| **k).map(|(n, _)| n).collect();
                    }
                    if create {
                        let ddl = c.show_create(ObjectKind::Table, &req.db, &req.table).await.map_err(|e| e.to_string())?;
                        opts.sql_create = format!("{};\n", ddl.trim_end().trim_end_matches(';'));
                    }
                    let mut out = create_file(&path)?;
                    let mut progress = |n| {
                        written.store(n, Ordering::Relaxed);
                        repaint.request_repaint();
                    };
                    let n = export_browse(&mut c, &req, &opts, &mut out, &mut progress, &cancel).await;
                    let n = n.and_then(|n| Ok(out.flush().map(|_| n)?));
                    return match n {
                        Ok(n) => Ok((n, path)),
                        Err(e) => {
                            drop(out);
                            // Half a file is worse than none.
                            let _ = std::fs::remove_file(&path);
                            Err(e.to_string())
                        }
                    };
                }
                ExportSource::Query { session, database, sql } => {
                    let mut c = session.conn().await.map_err(|e| e.to_string())?;
                    if let Some(d) = &database {
                        c.use_database(d).await.map_err(|e| e.to_string())?;
                    }
                    // Re-running must never repeat a change to the data.
                    let o = ExecOptions { row_limit: 0, stop_on_error: true, read_only: true };
                    let out = c.execute_script(&sql, &o, &cancel, |_, _| {}).await;
                    let out = out.into_iter().next().ok_or(tr("The query returned nothing"))?;
                    if let Some(e) = out.error {
                        return Err(e);
                    }
                    Arc::new(out.result_sets.into_iter().next().ok_or(tr("The query returned no rows to export"))?)
                }
            };
            tokio::task::spawn_blocking(move || {
                let rs = pick_columns(&rs, &keep);
                if create {
                    opts.sql_create = create_table(&rs, &opts.sql_table, opts.dialect);
                }
                let mut out = create_file(&path)?;
                let n = export_result(&rs, &opts, &mut out).map_err(|e| e.to_string())?;
                out.flush().map_err(|e| e.to_string())?;
                Ok((n, path))
            })
            .await
            .map_err(|e| e.to_string())?
        });
    }

    /// Draw the dialog; false = close it.
    pub fn ui(&mut self, ctx: &egui::Context, toasts: &mut crate::toast::Toasts) -> bool {
        match self.task.take() {
            Some(Ok((n, p))) => {
                toasts.success(tr!("Exported {n} rows to {path}", n = n, path = p.display()));
                if self.open_after {
                    if let Err(e) = open_file(&p) {
                        toasts.error(tr!("Could not open the file: {e}", e = e));
                    }
                }
                return false;
            }
            Some(Err(e)) => self.error = Some(e),
            None => {}
        }
        let mut open = true;
        let mut start = false;
        egui::Modal::new(egui::Id::unique("export-dialog")).show(ctx, |ui| {
            ui.set_width(540.0);
            ui.heading(tr("Export as"));
            ui.add_space(6.0);
            self.format_ui(ui);
            ui.separator();
            if !matches!(self.source, ExportSource::Rows) {
                ui.radio_value(&mut self.all, true, tr("All rows (fetched again from the server)"));
                let n = self.shown.as_ref().map(|r| r.rows.len()).unwrap_or(0);
                ui.add_enabled_ui(n > 0, |ui| ui.radio_value(&mut self.all, false, tr!("Only the {n} rows shown", n = n)));
                ui.separator();
            }
            self.options_ui(ui);
            egui::CollapsingHeader::new(tr("Columns")).id_salt("export-columns").show(ui, |ui| {
                ui.horizontal(|ui| {
                    for (l, v) in [(tr("Select all"), true), (tr("Select none"), false)] {
                        if ui.small_button(l).clicked() {
                            self.columns.iter_mut().for_each(|c| c.1 = v);
                        }
                    }
                });
                egui::ScrollArea::vertical().max_height(160.0).show(ui, |ui| {
                    for (n, on) in &mut self.columns {
                        ui.checkbox(on, n.as_str());
                    }
                });
            });
            ui.checkbox(&mut self.open_after, tr("Open the file when done"));
            if let Some(e) = &self.error {
                ui.colored_label(theme::danger(), e);
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                let running = self.task.is_running();
                let ok = !running && (self.columns.is_empty() || self.columns.iter().any(|c| c.1));
                start = ui.add_enabled(ok, egui::Button::new(tr("Export…"))).clicked();
                if running {
                    if ui.button(tr("Stop")).clicked() {
                        self.cancel.cancel();
                    }
                    ui.spinner();
                    ui.label(tr!("Exporting… {rows} rows", rows = self.written.load(Ordering::Relaxed)));
                } else if ui.button(tr("Cancel")).clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                    open = false;
                }
            });
        });
        if start {
            let tsv = self.opts.format == ExportFormat::Csv && self.opts.csv_delimiter == '\t' && !self.opts.fixed_width;
            let ext = match self.opts.format {
                _ if tsv => "tsv",
                ExportFormat::Csv if self.opts.fixed_width => "txt",
                f => f.extension(),
            };
            let name = format!("{}.{ext}", self.opts.title);
            if let Some(p) = rfd::FileDialog::new().add_filter(ext, &[ext]).set_file_name(name).save_file() {
                self.start(ctx, p);
            }
        }
        open
    }

    fn format_ui(&mut self, ui: &mut egui::Ui) {
        let o = &mut self.opts;
        let csv = o.format == ExportFormat::Csv;
        let tsv = csv && !o.fixed_width && o.csv_delimiter == '\t';
        let fixed = csv && o.fixed_width;
        ui.horizontal_wrapped(|ui| {
            for (label, on, delimiter, width) in [
                ("CSV", csv && !tsv && !fixed, ',', false),
                (tr("TSV (tab separated)"), tsv, '\t', false),
                (tr("Fixed width"), fixed, ',', true),
            ] {
                if ui.radio(on, label).clicked() {
                    (o.format, o.csv_delimiter, o.fixed_width) = (ExportFormat::Csv, delimiter, width);
                }
            }
            for f in ExportFormat::ALL.into_iter().skip(1) {
                if ui.radio(o.format == f, crate::i18n::tr_or(f.label())).clicked() {
                    o.format = f;
                }
            }
        });
    }

    fn options_ui(&mut self, ui: &mut egui::Ui) {
        let o = &mut self.opts;
        match o.format {
            ExportFormat::Csv => delimited_ui(ui, o),
            ExportFormat::Sql => {
                egui::Grid::new("export-sql").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
                    ui.label(tr("Table name"));
                    ui.text_edit_singleline(&mut o.sql_table);
                    ui.end_row();
                    ui.label(tr("Rows per INSERT"));
                    ui.add(egui::DragValue::new(&mut o.sql_rows_per_insert).range(1..=10_000));
                    ui.end_row();
                });
                ui.checkbox(&mut self.create, tr("Add CREATE TABLE"));
            }
            ExportFormat::Json | ExportFormat::JsonLines => {}
            _ => {
                ui.checkbox(&mut o.header, tr("Write the column names"));
            }
        }
        if o.format != ExportFormat::Xlsx {
            ui.horizontal(|ui| {
                ui.label(tr("Character set"));
                egui::ComboBox::from_id_salt("export-charset").selected_text(&o.charset).show_ui(ui, |ui| {
                    for c in CHARSETS {
                        ui.selectable_value(&mut o.charset, c.to_string(), c);
                    }
                });
            });
        }
    }
}

/// Delimiters and the like, for the export and copy dialogs.
pub fn delimited_ui(ui: &mut egui::Ui, o: &mut ExportOptions) {
    egui::Grid::new("delimited").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
        ui.label("");
        ui.checkbox(&mut o.fixed_width, tr("Fixed width columns"));
        ui.end_row();
        ui.add_enabled_ui(!o.fixed_width, |ui| ui.label(tr("Fields separated by")));
        ui.add_enabled_ui(!o.fixed_width, |ui| char_edit(ui, &mut o.csv_delimiter));
        ui.end_row();
        ui.label(tr("Fields enclosed by"));
        char_edit(ui, &mut o.csv_quote);
        ui.end_row();
        ui.label(tr("Fields escaped by"));
        let mut escape = o.csv_escape.unwrap_or('\0');
        ui.horizontal(|ui| {
            char_edit(ui, &mut escape);
            ui.label(RichText::new(tr("empty: quotes are doubled")).small().color(theme::muted(ui)));
        });
        o.csv_escape = Some(escape).filter(|c| *c != '\0');
        ui.end_row();
        ui.label(tr("Lines end with"));
        let ends = [("\n", "LF"), ("\r\n", tr("CR LF (Windows)")), ("\r", "CR")];
        let now = ends.iter().find(|e| e.0 == o.line_end).map(|e| e.1).unwrap_or("LF");
        egui::ComboBox::from_id_salt("line-end").selected_text(now).show_ui(ui, |ui| {
            for (value, label) in ends {
                ui.selectable_value(&mut o.line_end, value.to_string(), label);
            }
        });
        ui.end_row();
        ui.label(tr("NULL written as"));
        ui.text_edit_singleline(&mut o.null_text);
        ui.end_row();
        ui.label("");
        ui.checkbox(&mut o.header, tr("Write the column names"));
        ui.end_row();
    });
    ui.checkbox(&mut o.csv_no_formulas, tr("Keep text from turning into formulas"))
        .on_hover_text(tr("Text starting with = + - @ gets a leading apostrophe, so that a spreadsheet does not run it. \
         The apostrophe is part of the file: importing it again keeps it. Numbers are not changed."));
    if ui.button(tr("Excel friendly")).on_hover_text(tr("Tab separated, quoted, Windows line ends, no formulas")).clicked() {
        o.csv_no_formulas = true;
        (o.csv_delimiter, o.csv_quote, o.csv_escape, o.fixed_width) = ('\t', '"', None, false);
        (o.line_end, o.header, o.csv_bom) = ("\r\n".into(), true, true);
    }
}

/// One character; `\t` for tab, empty for none.
fn char_edit(ui: &mut egui::Ui, c: &mut char) {
    let mut s = match *c {
        '\0' => String::new(),
        '\t' => "\\t".into(),
        c => c.to_string(),
    };
    if ui.add(egui::TextEdit::singleline(&mut s).desired_width(30.0)).changed() {
        *c = parse_char(&s);
    }
}

fn parse_char(s: &str) -> char {
    match s {
        "" => '\0',
        s if s.ends_with("\\t") => '\t',
        s => s.chars().rfind(char::is_ascii).unwrap_or('\0'),
    }
}

fn create_file(path: &Path) -> Result<std::io::BufWriter<std::fs::File>, String> {
    std::fs::File::create(path).map(std::io::BufWriter::new).map_err(|e| e.to_string())
}

/// A plain table able to hold the rows of a result.
fn create_table(rs: &ResultSet, table: &str, dialect: Dialect) -> String {
    let [number, binary, text] = match dialect {
        Dialect::MySql => ["DECIMAL(65,10)", "LONGBLOB", "LONGTEXT"],
        Dialect::Postgres => ["numeric", "bytea", "text"],
        Dialect::SqlServer => ["decimal(38,10)", "varbinary(max)", "nvarchar(max)"],
        Dialect::Sqlite => ["NUMERIC", "BLOB", "TEXT"],
        Dialect::Oracle => ["NUMBER", "BLOB", "CLOB"],
    };
    let cols: Vec<String> = rs
        .columns
        .iter()
        .map(|c| {
            let kind = if c.numeric {
                number
            } else if c.binary {
                binary
            } else {
                text
            };
            format!("  {} {kind}", dialect.quote_ident(&c.name))
        })
        .collect();
    format!("CREATE TABLE {} (\n{}\n);\n", dialect.quote_ident(table), cols.join(",\n"))
}

/// Open a file with the program the system has for it.
fn open_file(path: &Path) -> std::io::Result<()> {
    let program = if cfg!(windows) {
        "explorer"
    } else if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    std::process::Command::new(program).arg(path).spawn().map(drop)
}

fn pick_columns(rs: &ResultSet, keep: &[bool]) -> ResultSet {
    if keep.len() != rs.columns.len() || keep.iter().all(|k| *k) {
        return rs.clone();
    }
    let on = |i: &usize| keep[*i];
    let idx: Vec<usize> = (0..keep.len()).filter(on).collect();
    ResultSet {
        columns: idx.iter().map(|&i| rs.columns[i].clone()).collect(),
        rows: rs.rows.iter().map(|r| idx.iter().map(|&i| r[i].clone()).collect()).collect(),
        truncated: rs.truncated,
        total_rows: rs.total_rows,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlvanta_core::db::{Cell, ColumnMeta};

    fn rs() -> ResultSet {
        let col = |n: &str, numeric| ColumnMeta {
            name: n.into(),
            org_name: n.into(),
            table: String::new(),
            org_table: String::new(),
            schema: String::new(),
            type_name: String::new(),
            numeric,
            binary: false,
            primary_key: false,
            not_null: false,
            auto_increment: false,
            unsigned: false,
        };
        ResultSet {
            columns: vec![col("id", true), col("name", false)],
            rows: vec![vec![Cell::Text("1".into()), Cell::Text("a,\"b\"".into())], vec![Cell::Text("2".into()), Cell::Null]],
            truncated: false,
            total_rows: 2,
        }
    }

    #[test]
    fn create_statement_and_characters() {
        assert_eq!(create_table(&rs(), "t", Dialect::Sqlite), "CREATE TABLE \"t\" (\n  \"id\" NUMERIC,\n  \"name\" TEXT\n);\n");
        assert_eq!(('\t', '\0', ';'), (parse_char("\\t"), parse_char(""), parse_char(",;")));
    }

    #[test]
    fn formats() {
        assert_eq!(render(&rs(), Format::Csv, "t", Dialect::MySql), "id,name\n1,\"a,\"\"b\"\"\"\n2,\n");
        let j: serde_json::Value = serde_json::from_str(&render(&rs(), Format::Json, "t", Dialect::MySql)).unwrap();
        assert_eq!(j[0]["id"], 1);
        assert_eq!(j[1]["name"], serde_json::Value::Null);
        assert_eq!(
            render(&rs(), Format::Sql, "t", Dialect::MySql),
            "INSERT INTO `t` (`id`, `name`) VALUES\n  (1, 'a,\"b\"'),\n  (2, NULL);\n"
        );
        assert!(render(&rs(), Format::Markdown, "t", Dialect::MySql).starts_with("| id | name |"));
    }
}
