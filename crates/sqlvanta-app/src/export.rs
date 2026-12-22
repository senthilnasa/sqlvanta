//! Export of results and tables: quick copies to the clipboard and the
//! "Export as…" dialog that writes files.

use std::path::PathBuf;
use std::sync::Arc;

use sqlvanta_core::db::data::BrowseRequest;
use sqlvanta_core::db::{ExecOptions, ResultSet};
use sqlvanta_core::engine::{Dialect, Session};
use sqlvanta_core::io::export::{export_result, ExportFormat, ExportOptions};

use crate::runtime::{self, Task};
use crate::theme;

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
            Format::Tsv => "TSV",
            Format::Json => "JSON",
            Format::Sql => "SQL INSERT",
            Format::Markdown => "Markdown",
        }
    }
}

fn delimited(rs: &ResultSet, delim: u8) -> String {
    let mut w = csv::WriterBuilder::new().delimiter(delim).from_writer(Vec::new());
    let _ = w.write_record(rs.columns.iter().map(|c| c.name.as_str()));
    for row in &rs.rows {
        let _ = w.write_record(row.iter().map(|c| c.as_text().unwrap_or_default()));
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
        Format::Csv => delimited(rs, b','),
        Format::Tsv => delimited(rs, b'\t'),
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
            let esc = |s: String| s.replace('|', "\\|").replace('\n', " ");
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
    dialect: Dialect,
    all: bool,
    tsv: bool,
    opts: ExportOptions,
    columns: Vec<(String, bool)>,
    task: Task<Result<(u64, PathBuf), String>>,
    error: Option<String>,
}

impl ExportJob {
    pub fn new(source: ExportSource, shown: Option<Arc<ResultSet>>, name: &str, dialect: Dialect) -> Self {
        let columns = shown.as_ref().map(|r| r.columns.iter().map(|c| (c.name.clone(), true)).collect()).unwrap_or_default();
        let opts = ExportOptions { sql_table: name.into(), title: name.into(), ..Default::default() };
        Self {
            all: !matches!(source, ExportSource::Rows),
            source,
            shown,
            dialect,
            tsv: false,
            opts,
            columns,
            task: Task::idle(),
            error: None,
        }
    }

    fn start(&mut self, ctx: &egui::Context, path: PathBuf) {
        let source = if self.all { self.source.clone() } else { ExportSource::Rows };
        let (shown, dialect) = (self.shown.clone(), self.dialect);
        let mut opts = self.opts.clone();
        if self.tsv {
            opts.csv_delimiter = '\t';
        }
        let keep: Vec<bool> = self.columns.iter().map(|c| c.1).collect();
        self.error = None;
        self.task = runtime::spawn(ctx, async move {
            let rs = match source {
                ExportSource::Rows => shown.ok_or("Nothing to export")?,
                ExportSource::Table { session, req } => {
                    let mut c = session.conn().await.map_err(|e| e.to_string())?;
                    Arc::new(c.browse(&req).await.map_err(|e| e.to_string())?.result)
                }
                ExportSource::Query { session, database, sql } => {
                    let mut c = session.conn().await.map_err(|e| e.to_string())?;
                    if let Some(d) = &database {
                        c.use_database(d).await.map_err(|e| e.to_string())?;
                    }
                    // Re-running must never repeat a change to the data.
                    let o = ExecOptions { row_limit: 0, stop_on_error: true, read_only: true };
                    let out = c.execute_script(&sql, &o, &Default::default(), |_, _| {}).await;
                    let out = out.into_iter().next().ok_or("The query returned nothing")?;
                    if let Some(e) = out.error {
                        return Err(e);
                    }
                    Arc::new(out.result_sets.into_iter().next().ok_or("The query returned no rows to export")?)
                }
            };
            tokio::task::spawn_blocking(move || {
                let rs = pick_columns(&rs, &keep);
                let n = write_file(&rs, &opts, dialect, &path)?;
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
                toasts.success(format!("Exported {n} rows to {}", p.display()));
                return false;
            }
            Some(Err(e)) => self.error = Some(e),
            None => {}
        }
        let mut open = true;
        let mut start = false;
        egui::Modal::new(egui::Id::unique("export-dialog")).show(ctx, |ui| {
            ui.set_width(520.0);
            ui.heading("Export as");
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                if ui.radio(self.tsv, "TSV (tab separated)").clicked() {
                    self.tsv = true;
                    self.opts.format = ExportFormat::Csv;
                }
                for f in ExportFormat::ALL {
                    if ui.radio(self.opts.format == f && !self.tsv, f.label()).clicked() {
                        self.opts.format = f;
                        self.tsv = false;
                    }
                }
            });
            ui.separator();
            if !matches!(self.source, ExportSource::Rows) {
                ui.radio_value(&mut self.all, true, "All rows (fetched again from the server)");
                let n = self.shown.as_ref().map(|r| r.rows.len()).unwrap_or(0);
                ui.add_enabled_ui(n > 0, |ui| ui.radio_value(&mut self.all, false, format!("Only the {n} rows shown")));
                ui.separator();
            }
            egui::Grid::new("export-opts").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
                let o = &mut self.opts;
                match o.format {
                    ExportFormat::Csv => {
                        if !self.tsv {
                            ui.label("Fields separated by");
                            char_edit(ui, &mut o.csv_delimiter);
                            ui.end_row();
                        }
                        ui.label("Fields enclosed by");
                        char_edit(ui, &mut o.csv_quote);
                        ui.end_row();
                        ui.label("NULL written as");
                        ui.text_edit_singleline(&mut o.null_text);
                        ui.end_row();
                        ui.label("");
                        ui.checkbox(&mut o.csv_bom, "Add a UTF-8 mark (for Excel)");
                        ui.end_row();
                    }
                    ExportFormat::Sql => {
                        ui.label("Table name");
                        ui.text_edit_singleline(&mut o.sql_table);
                        ui.end_row();
                        ui.label("Rows per INSERT");
                        ui.add(egui::DragValue::new(&mut o.sql_rows_per_insert).range(1..=10_000));
                        ui.end_row();
                    }
                    _ => {}
                }
                if !matches!(o.format, ExportFormat::Sql | ExportFormat::Json | ExportFormat::JsonLines) {
                    ui.label("");
                    ui.checkbox(&mut o.header, "Write the column names");
                    ui.end_row();
                }
            });
            ui.collapsing("Columns", |ui| {
                ui.horizontal(|ui| {
                    for (l, v) in [("Select all", true), ("Select none", false)] {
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
            if let Some(e) = &self.error {
                ui.colored_label(theme::DANGER, e);
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                let ok = !self.task.is_running() && (self.columns.is_empty() || self.columns.iter().any(|c| c.1));
                start = ui.add_enabled(ok, egui::Button::new("Export…")).clicked();
                if ui.button("Cancel").clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                    open = false;
                }
                if self.task.is_running() {
                    ui.spinner();
                    ui.label("Exporting…");
                }
            });
        });
        if start {
            let ext = if self.tsv { "tsv" } else { self.opts.format.extension() };
            let name = format!("{}.{ext}", self.opts.title);
            if let Some(p) = rfd::FileDialog::new().add_filter(ext, &[ext]).set_file_name(name).save_file() {
                self.start(ctx, p);
            }
        }
        open
    }
}

fn char_edit(ui: &mut egui::Ui, c: &mut char) {
    let mut s = c.to_string();
    if ui.add(egui::TextEdit::singleline(&mut s).desired_width(30.0)).changed() {
        if let Some(n) = s.chars().rfind(char::is_ascii) {
            *c = n;
        }
    }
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

fn write_file(rs: &ResultSet, opts: &ExportOptions, dialect: Dialect, path: &std::path::Path) -> Result<u64, String> {
    if opts.format == ExportFormat::Sql {
        std::fs::write(path, sql_inserts(rs, &opts.sql_table, dialect, opts.sql_rows_per_insert)).map_err(|e| e.to_string())?;
        return Ok(rs.rows.len() as u64);
    }
    let mut f = std::io::BufWriter::new(std::fs::File::create(path).map_err(|e| e.to_string())?);
    let n = export_result(rs, opts, &mut f).map_err(|e| e.to_string())?;
    std::io::Write::flush(&mut f).map_err(|e| e.to_string())?;
    Ok(n)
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
