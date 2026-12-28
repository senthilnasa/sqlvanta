//! Execution plan visualisation.
//!
//! Shows the tabular `EXPLAIN` output and, when the engine provides a JSON
//! plan (MySQL/MariaDB `FORMAT=JSON`, PostgreSQL `FORMAT JSON`), a tree of
//! plan operations with cost/row bars and warnings for full scans.
//!
//! The Profiler tab shows these plans with the other profile sections.

use crate::i18n::tr;
use egui::{Color32, RichText};
use serde_json::Value;
use sqlvanta_core::db::query::ProfileSection;
use sqlvanta_core::db::ResultSet;

use crate::theme;

/// One operation in the plan tree.
#[derive(Debug, Clone, PartialEq)]
pub struct PlanNode {
    pub label: String,
    pub detail: Vec<(String, String)>,
    pub cost: Option<f64>,
    pub rows: Option<f64>,
    pub warning: Option<String>,
    pub children: Vec<PlanNode>,
}

fn num(v: Option<&Value>) -> Option<f64> {
    match v? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

fn scalar(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        Value::Array(a) if a.iter().all(|x| x.is_string()) => Some(a.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join(", ")),
        _ => None,
    }
}

/// PostgreSQL: `[{"Plan": {...}}]`.
fn pg_node(plan: &Value) -> PlanNode {
    let obj = plan.as_object();
    let ty = plan.get("Node Type").and_then(|v| v.as_str()).unwrap_or("?").to_string();
    let rel = plan.get("Relation Name").and_then(|v| v.as_str());
    let idx = plan.get("Index Name").and_then(|v| v.as_str());
    let mut label = ty.clone();
    if let Some(r) = rel {
        label.push_str(&tr!(" on {r}", r = r));
    }
    if let Some(i) = idx {
        label.push_str(&tr!(" using {i}", i = i));
    }
    let mut detail = Vec::new();
    if let Some(o) = obj {
        for (k, v) in o {
            if k == tr("Plans") {
                continue;
            }
            if let Some(s) = scalar(v) {
                detail.push((k.clone(), s));
            }
        }
    }
    let warning = (ty == "Seq Scan" || ty == "TABLE ACCESS FULL")
        .then(|| tr("Sequential scan: consider an index on the filtered columns").to_string());
    PlanNode {
        label,
        detail,
        cost: num(plan.get("Total Cost")),
        rows: num(plan.get("Plan Rows")),
        warning,
        children: plan.get("Plans").and_then(|p| p.as_array()).map(|a| a.iter().map(pg_node).collect()).unwrap_or_default(),
    }
}

/// MySQL / MariaDB: nested `query_block`, `nested_loop`, `table`, ...
fn mysql_node(key: &str, v: &Value) -> PlanNode {
    let mut node =
        PlanNode { label: key.replace('_', " "), detail: Vec::new(), cost: None, rows: None, warning: None, children: Vec::new() };
    match v {
        Value::Object(o) => {
            if key == "table" {
                let name = o.get("table_name").and_then(|x| x.as_str()).unwrap_or("?");
                let access = o.get("access_type").and_then(|x| x.as_str()).unwrap_or("");
                node.label = tr!("table {name} ({access})", name = name, access = access);
                if access == "ALL" {
                    node.warning = Some(tr("Full table scan").into());
                }
                node.rows = num(o.get("rows_examined_per_scan")).or(num(o.get("rows")));
            }
            node.cost = o
                .get("cost_info")
                .and_then(|c| num(c.get("query_cost")).or(num(c.get("prefix_cost"))).or(num(c.get("read_cost"))))
                .or(num(o.get("cost")))
                .or(num(o.get("r_total_time_ms")));
            for (k, child) in o {
                match child {
                    // Costs are shown on the node itself.
                    Value::Object(_) if k == "cost_info" => {}
                    Value::Object(_) => node.children.push(mysql_node(k, child)),
                    Value::Array(items) if items.iter().any(|x| x.is_object()) => {
                        // `nested_loop: [{table: ..}, ..]` becomes one group node.
                        let mut group = mysql_node(k, &Value::Null);
                        for it in items {
                            if let Value::Object(inner) = it {
                                if inner.len() == 1 {
                                    let (ik, iv) = inner.iter().next().unwrap();
                                    group.children.push(mysql_node(ik, iv));
                                } else {
                                    group.children.push(mysql_node(k, it));
                                }
                            }
                        }
                        node.children.push(group);
                    }
                    other => {
                        if let Some(s) = scalar(other) {
                            node.detail.push((k.clone(), s));
                        }
                    }
                }
            }
        }
        other => {
            if let Some(s) = scalar(other) {
                node.detail.push((key.to_string(), s));
            }
        }
    }
    node
}

/// Parse a JSON plan of either engine into a tree.
pub fn parse_plan(json: &str) -> Option<PlanNode> {
    let v: Value = serde_json::from_str(json).ok()?;
    if let Some(first) = v.as_array().and_then(|a| a.first()) {
        if let Some(plan) = first.get("Plan") {
            return Some(pg_node(plan));
        }
    }
    if let Some(qb) = v.get("query_block") {
        return Some(mysql_node("query_block", qb));
    }
    None
}

fn max_cost(n: &PlanNode) -> f64 {
    n.children.iter().map(max_cost).fold(n.cost.unwrap_or(0.0), f64::max)
}

/// The plan tree on its own, for plans that are not SQL.
pub fn tree_ui(ui: &mut egui::Ui, n: &PlanNode) {
    node_ui(ui, n, 0, max_cost(n), &mut Vec::new());
}

fn node_ui(ui: &mut egui::Ui, n: &PlanNode, depth: usize, max: f64, path: &mut Vec<usize>) {
    let id = ui.make_persistent_id(("plan", path.clone()));
    egui::collapsing_header::CollapsingState::load_with_default_open(ui.ctx(), id, depth < 6)
        .show_header(ui, |ui| {
            let color = if n.warning.is_some() { theme::warning() } else { ui.visuals().text_color() };
            ui.label(RichText::new(&n.label).strong().color(color));
            if let Some(c) = n.cost {
                let frac = if max > 0.0 { (c / max) as f32 } else { 0.0 };
                let (rect, _) = ui.allocate_exact_size(egui::vec2(80.0, 10.0), egui::Sense::hover());
                ui.painter().rect_filled(rect, 2.0, ui.visuals().faint_bg_color);
                let mut fill = rect;
                fill.set_width(rect.width() * frac.clamp(0.0, 1.0));
                ui.painter().rect_filled(fill, 2.0, Color32::from_rgb(0x3b, 0x82, 0xf6).gamma_multiply(0.8));
                ui.label(RichText::new(tr!("cost {c}", c = format!("{:.1}", c))).small());
            }
            if let Some(r) = n.rows {
                ui.label(RichText::new(tr!("rows {r}", r = format!("{:.0}", r))).small().color(theme::muted(ui)));
            }
            if let Some(w) = &n.warning {
                ui.label(RichText::new(format!("⚠ {w}")).small().color(theme::warning()));
            }
        })
        .body(|ui| {
            for (k, v) in &n.detail {
                ui.label(RichText::new(format!("{k}: {v}")).small().color(theme::muted(ui)));
            }
            for (i, c) in n.children.iter().enumerate() {
                path.push(i);
                node_ui(ui, c, depth + 1, max, path);
                path.pop();
            }
        });
}

/// What the Profiler tab shows.
pub struct Profile {
    pub sql: String,
    pub sections: Vec<ProfileSection>,
    /// JSON plan for the visual tree.
    pub json: Option<String>,
}

fn section_grid(ui: &mut egui::Ui, id: egui::Id, t: &ResultSet, font: f32) {
    let head = if ui.visuals().dark_mode { Color32::from_rgb(0x2b, 0x4f, 0x76) } else { Color32::from_rgb(0xb7, 0xd7, 0xf5) };
    let header = ui.painter().add(egui::Shape::Noop);
    let grid = egui::Grid::new(id).striped(true).spacing([14.0, 2.0]).show(ui, |ui| {
        let mut bottom = 0.0f32;
        for c in &t.columns {
            bottom = bottom.max(ui.label(RichText::new(&c.name).strong().size(font)).rect.bottom());
        }
        ui.end_row();
        for row in &t.rows {
            for cell in row {
                let text = if cell.is_null() { "(NULL)".to_string() } else { cell.display() };
                ui.add(egui::Label::new(RichText::new(text).monospace().size(font)).wrap_mode(egui::TextWrapMode::Extend).selectable(true));
            }
            ui.end_row();
        }
        bottom
    });
    let mut band = grid.response.rect.expand2(egui::vec2(3.0, 1.0));
    band.max.y = grid.inner + 1.0;
    ui.painter().set(header, egui::Shape::rect_filled(band, 0.0, head));
}

/// Draw the profile; returns true when "Save Profiler to File" was chosen.
pub fn profile_ui(ui: &mut egui::Ui, id: egui::Id, p: &Profile, font: f32) -> bool {
    let mut save = false;
    let rect = ui.available_rect_before_wrap();
    let back = ui.interact(rect, id.with("menu"), egui::Sense::click());
    egui::ScrollArea::both().id_salt(id).auto_shrink([false, false]).show(ui, |ui| {
        for (i, s) in p.sections.iter().enumerate() {
            ui.add_space(if i == 0 { 2.0 } else { 14.0 });
            ui.label(RichText::new(&s.title).strong().size(font + 2.0));
            ui.add_space(4.0);
            if !s.note.is_empty() {
                ui.label(RichText::new(&s.note).color(theme::muted(ui)));
            } else if s.table.rows.is_empty() {
                ui.label(RichText::new(tr("Nothing to show.")).color(theme::muted(ui)));
            } else {
                section_grid(ui, id.with(("section", i)), &s.table, font);
            }
        }
        if let Some(tree) = p.json.as_deref().and_then(parse_plan) {
            ui.add_space(14.0);
            egui::CollapsingHeader::new(RichText::new(tr("Visual plan")).strong().size(font + 2.0)).id_salt(id.with("tree")).show(
                ui,
                |ui| {
                    node_ui(ui, &tree, 0, max_cost(&tree), &mut Vec::new());
                    if ui.button(tr("Copy JSON")).clicked() {
                        ui.ctx().copy_text(p.json.clone().unwrap_or_default());
                    }
                },
            );
        }
    });
    back.context_menu(|ui| {
        if ui.button(tr("Save Profiler to File…")).clicked() {
            save = true;
            ui.close();
        }
    });
    save
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// The profile as a self-contained HTML page.
pub fn profile_html(p: &Profile) -> String {
    let mut h = String::from(
        "<!DOCTYPE html>\n<html><head><meta charset=\"utf-8\"><title>Query profile</title><style>\n\
         body{font-family:sans-serif;margin:24px}table{border-collapse:collapse}\n\
         th,td{border:1px solid #ccc;padding:3px 8px;text-align:left;font-family:monospace}th{background:#b7d7f5}\n\
         pre{background:#f4f4f4;padding:10px;white-space:pre-wrap}</style></head><body>\n",
    );
    h.push_str(&format!("<h1>Query profile</h1>\n<pre>{}</pre>\n", escape(&p.sql)));
    for s in &p.sections {
        h.push_str(&format!("<h2>{}</h2>\n", escape(&s.title)));
        if !s.note.is_empty() {
            h.push_str(&format!("<p>{}</p>\n", escape(&s.note)));
            continue;
        }
        h.push_str("<table><tr>");
        for c in &s.table.columns {
            h.push_str(&format!("<th>{}</th>", escape(&c.name)));
        }
        h.push_str("</tr>\n");
        for row in &s.table.rows {
            h.push_str("<tr>");
            for cell in row {
                let text = if cell.is_null() { "(NULL)".to_string() } else { cell.display() };
                h.push_str(&format!("<td>{}</td>", escape(&text)));
            }
            h.push_str("</tr>\n");
        }
        h.push_str("</table>\n");
    }
    h.push_str("</body></html>\n");
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_postgres_plan() {
        let j = r#"[{"Plan":{"Node Type":"Hash Join","Total Cost":12.5,"Plan Rows":10,"Plans":[{"Node Type":"Seq Scan","Relation Name":"users","Total Cost":4.0,"Plan Rows":100}]}}]"#;
        let t = parse_plan(j).unwrap();
        assert_eq!(t.label, "Hash Join");
        assert_eq!(t.children[0].label, "Seq Scan on users");
        assert!(t.children[0].warning.is_some());
        assert_eq!(max_cost(&t), 12.5);
    }

    #[test]
    fn profile_page_escapes_text() {
        let sections = vec![ProfileSection::table("A <b>", &["x"], vec![vec!["a&b".into()]]), ProfileSection::note("N", "none")];
        let h = profile_html(&Profile { sql: "select '<'".into(), sections, json: None });
        assert!(h.contains("A &lt;b&gt;") && h.contains("<td>a&amp;b</td>") && h.contains("select '&lt;'") && h.contains("<p>none</p>"));
    }

    #[test]
    fn parses_mysql_plan() {
        let j = r#"{"query_block":{"select_id":1,"cost_info":{"query_cost":"3.25"},"nested_loop":[{"table":{"table_name":"u","access_type":"ALL","rows_examined_per_scan":30}},{"table":{"table_name":"t","access_type":"eq_ref","rows_examined_per_scan":1}}]}}"#;
        let t = parse_plan(j).unwrap();
        assert_eq!(t.cost, Some(3.25));
        let nl = &t.children[0];
        assert_eq!(nl.children.len(), 2);
        assert_eq!(nl.children[0].label, "table u (ALL)");
        assert!(nl.children[0].warning.is_some());
        assert!(nl.children[1].warning.is_none());
    }
}
