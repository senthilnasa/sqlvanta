//! Printable HTML documentation of a database's tables, one table per page.

use crate::db::meta::ObjectKind;
use crate::engine::Connection;
use crate::Result;

fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn html_table(out: &mut String, caption: &str, head: &[&str], rows: &[Vec<String>]) {
    if rows.is_empty() {
        return;
    }
    out.push_str(&format!("<h3>{}</h3>\n<table>\n<tr>", escape(caption)));
    for h in head {
        out.push_str(&format!("<th>{}</th>", escape(h)));
    }
    out.push_str("</tr>\n");
    for r in rows {
        out.push_str("<tr>");
        for v in r {
            out.push_str(&format!("<td>{}</td>", escape(v)));
        }
        out.push_str("</tr>\n");
    }
    out.push_str("</table>\n");
}

const STYLE: &str = "body{font-family:system-ui,sans-serif;margin:24px;color:#1a1a1a}\
table{border-collapse:collapse;margin-bottom:12px}th,td{border:1px solid #bbb;padding:3px 8px;text-align:left;font-size:13px}\
th{background:#e8eef7}pre{background:#f6f6f6;padding:8px;white-space:pre-wrap;font-size:12px}\
section{page-break-after:always}";

/// The documentation of `tables` as one HTML page.
pub async fn schema_html(conn: &mut Connection, db: &str, tables: &[String]) -> Result<String> {
    let mut out = format!(
        "<!DOCTYPE html>\n<html>\n<head>\n<meta charset=\"utf-8\">\n<title>Schema of {0}</title>\n<style>{STYLE}</style>\n\
         </head>\n<body>\n<h1>Schema of {0}</h1>\n<ul>\n",
        escape(db)
    );
    for (i, t) in tables.iter().enumerate() {
        out.push_str(&format!("<li><a href=\"#t{i}\">{}</a></li>\n", escape(t)));
    }
    out.push_str("</ul>\n");
    for (i, t) in tables.iter().enumerate() {
        out.push_str(&format!("<section id=\"t{i}\">\n<h2>{}</h2>\n", escape(t)));
        let columns: Vec<Vec<String>> = conn
            .columns(db, t)
            .await?
            .into_iter()
            .map(|c| {
                let null = if c.nullable { "YES" } else { "NO" };
                vec![c.name, c.column_type, c.collation, null.into(), c.key, c.default.unwrap_or_default(), c.extra, c.comment]
            })
            .collect();
        html_table(&mut out, "Columns", &["Name", "Type", "Collation", "Null", "Key", "Default", "Extra", "Comment"], &columns);
        let indexes: Vec<Vec<String>> = conn
            .indexes(db, t)
            .await?
            .into_iter()
            .map(|x| {
                let cols: Vec<String> = x.columns.into_iter().map(|c| c.name).collect();
                vec![x.name, cols.join(", "), if x.unique { "Yes" } else { "No" }.into(), x.index_type]
            })
            .collect();
        html_table(&mut out, "Indexes", &["Name", "Columns", "Unique", "Type"], &indexes);
        let keys: Vec<Vec<String>> = conn
            .foreign_keys(db, t)
            .await?
            .into_iter()
            .map(|f| {
                let target = format!("{}.{} ({})", f.ref_schema, f.ref_table, f.ref_columns.join(", "));
                vec![f.name, f.columns.join(", "), target, f.on_delete, f.on_update]
            })
            .collect();
        html_table(&mut out, "Foreign keys", &["Name", "Columns", "References", "On delete", "On update"], &keys);
        let ddl = conn.show_create(ObjectKind::Table, db, t).await?;
        out.push_str(&format!("<h3>DDL</h3>\n<pre>{}</pre>\n</section>\n", escape(&ddl)));
    }
    out.push_str("</body>\n</html>\n");
    Ok(out)
}
