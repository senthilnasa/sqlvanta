//! Export of a result set from the grid (CSV, TSV, JSON, SQL INSERT,
//! Markdown) to a file or the clipboard.

use sqlvanta_core::db::ResultSet;

use crate::tabs::AppCtx;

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
    pub fn ext(self) -> &'static str {
        match self {
            Format::Csv => "csv",
            Format::Tsv => "tsv",
            Format::Json => "json",
            Format::Sql => "sql",
            Format::Markdown => "md",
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

/// Render a result set in a format. `table` names the target of INSERTs.
pub fn render(rs: &ResultSet, f: Format, table: &str) -> String {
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
        Format::Sql => {
            let cols: Vec<String> = rs.columns.iter().map(|c| sqlvanta_core::sql::quote_ident(&c.name)).collect();
            let mut out = String::new();
            for chunk in rs.rows.chunks(200) {
                out.push_str(&format!(
                    "INSERT INTO {} ({}) VALUES\n",
                    sqlvanta_core::sql::quote_ident(table),
                    cols.join(", ")
                ));
                let vals: Vec<String> = chunk
                    .iter()
                    .map(|row| {
                        let v: Vec<String> = row.iter().zip(&rs.columns).map(|(c, m)| c.to_sql_literal(m.numeric)).collect();
                        format!("  ({})", v.join(", "))
                    })
                    .collect();
                out.push_str(&vals.join(",\n"));
                out.push_str(";\n");
            }
            out
        }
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

/// "Export" drop-down for a result set.
pub fn export_menu(ui: &mut egui::Ui, ctx: &mut AppCtx, rs: &ResultSet, base_name: &str) {
    ui.menu_button("⬇ Export", |ui| {
        for f in Format::ALL {
            ui.menu_button(f.label(), |ui| {
                if ui.button("Save to file…").clicked() {
                    ui.close();
                    if let Some(p) = rfd::FileDialog::new()
                        .add_filter(f.label(), &[f.ext()])
                        .set_file_name(format!("{base_name}.{}", f.ext()))
                        .save_file()
                    {
                        match std::fs::write(&p, render(rs, f, base_name)) {
                            Ok(()) => ctx.toasts.success(format!("Exported {} rows to {}", rs.rows.len(), p.display())),
                            Err(e) => ctx.toasts.error(format!("Export failed: {e}")),
                        }
                    }
                }
                if ui.button("Copy to clipboard").clicked() {
                    ui.close();
                    ui.ctx().copy_text(render(rs, f, base_name));
                    ctx.toasts.success(format!("Copied {} rows", rs.rows.len()));
                }
            });
        }
    });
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
        assert_eq!(render(&rs(), Format::Csv, "t"), "id,name\n1,\"a,\"\"b\"\"\"\n2,\n");
        let j: serde_json::Value = serde_json::from_str(&render(&rs(), Format::Json, "t")).unwrap();
        assert_eq!(j[0]["id"], 1);
        assert_eq!(j[1]["name"], serde_json::Value::Null);
        assert_eq!(render(&rs(), Format::Sql, "t"), "INSERT INTO `t` (`id`, `name`) VALUES\n  (1, 'a,\"b\"'),\n  (2, NULL);\n");
        assert!(render(&rs(), Format::Markdown, "t").starts_with("| id | name |"));
    }
}
