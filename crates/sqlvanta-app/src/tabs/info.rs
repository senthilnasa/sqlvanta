//! "Info" pane: facts about the object selected in the object browser —
//! server, database or table — as formatted text or plain text.

use egui::RichText;
use sqlvanta_core::db::meta::{ColumnInfo, DbObjects, ForeignKeyInfo, IndexInfo, ObjectKind, TableInfo};

use super::{AppCtx, Selection, ServerHandle};
use crate::explorer::human_bytes;
use crate::icons::{self, Icon};
use crate::runtime::{self, Task};
use crate::theme;

#[derive(Clone)]
#[allow(clippy::large_enum_variant)] // one value per pane
enum Info {
    Server(Vec<(String, String)>),
    Database(Box<DbObjects>),
    Table { columns: Vec<ColumnInfo>, indexes: Vec<IndexInfo>, fks: Vec<ForeignKeyInfo>, status: Option<TableInfo>, ddl: String },
}

#[derive(Default)]
pub struct InfoPane {
    loaded: Option<(Selection, Result<Info, String>)>,
    wanted: Option<Selection>,
    task: Task<Result<Info, String>>,
    plain: bool,
    redundant: Option<Task<Vec<String>>>,
    redundant_result: Option<Vec<String>>,
}

/// Indexes whose columns are a leading prefix of another index.
pub fn redundant(table: &str, idx: &[IndexInfo]) -> Vec<String> {
    let cols = |i: &IndexInfo| i.columns.iter().map(|c| (c.name.to_lowercase(), c.sub_part)).collect::<Vec<_>>();
    let mut out = Vec::new();
    for (n, a) in idx.iter().enumerate() {
        if a.is_primary() || !matches!(a.index_type.to_uppercase().as_str(), "BTREE" | "") {
            continue;
        }
        let ca = cols(a);
        let by = idx.iter().enumerate().find(|(m, b)| {
            let cb = cols(b);
            *m != n
                && b.index_type.eq_ignore_ascii_case(&a.index_type)
                && cb.starts_with(&ca)
                // A unique index is only covered by an equal unique index.
                && (!a.unique || (b.unique && ca.len() == cb.len()))
                // Of two equal indexes, report only the later one.
                && (ca.len() < cb.len() || (b.unique && !a.unique) || (b.unique == a.unique && *m < n))
        });
        if let Some((_, b)) = by {
            out.push(format!("{table}: index “{}” is covered by “{}”", a.name, b.name));
        }
    }
    out
}

fn table_grid(ui: &mut egui::Ui, id: &str, head: &[&str], rows: &[Vec<String>], numeric_from: usize) {
    egui::Grid::new(id).striped(true).num_columns(head.len()).spacing([18.0, 4.0]).show(ui, |ui| {
        for h in head {
            ui.label(RichText::new(*h).strong());
        }
        ui.end_row();
        for r in rows {
            for (i, v) in r.iter().enumerate() {
                if i >= numeric_from {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| ui.label(v));
                } else {
                    ui.add(egui::Label::new(v).selectable(true));
                }
            }
            ui.end_row();
        }
    });
}

/// (heading, column titles, rows, first right-aligned column)
type Section = (String, Vec<&'static str>, Vec<Vec<String>>, usize);

fn sections(info: &Info) -> Vec<Section> {
    let names = |t: &str, v: Vec<String>| (t.to_string(), vec!["Name"], v.into_iter().map(|n| vec![n]).collect::<Vec<_>>(), usize::MAX);
    match info {
        Info::Server(v) => {
            vec![("Server".into(), vec!["Variable", "Value"], v.iter().map(|(k, v)| vec![k.clone(), v.clone()]).collect(), usize::MAX)]
        }
        Info::Database(o) => {
            let row = |t: &TableInfo| {
                vec![
                    t.name.clone(),
                    t.engine.clone(),
                    t.rows.to_string(),
                    human_bytes(t.data_length),
                    human_bytes(t.index_length),
                    human_bytes(t.data_length + t.index_length),
                ]
            };
            let head = vec!["Name", "Engine", "Rows (approx.)", "Data size", "Index size", "Total size"];
            vec![
                (format!("Tables ({})", o.tables.len()), head, o.tables.iter().map(row).collect(), 2),
                names("Views", o.views.clone()),
                names("Stored procedures", o.procedures.iter().map(|r| r.name.clone()).collect()),
                names("Functions", o.functions.iter().map(|r| r.name.clone()).collect()),
                names("Triggers", o.triggers.iter().map(|t| format!("{} ({} {} on {})", t.name, t.timing, t.event, t.table)).collect()),
                names("Events", o.events.iter().map(|e| e.name.clone()).collect()),
            ]
        }
        Info::Table { columns, indexes, fks, status, .. } => {
            let mut v = vec![(
                "Columns".to_string(),
                vec!["Name", "Type", "Collation", "Null", "Key", "Default", "Extra", "Comment"],
                columns
                    .iter()
                    .map(|c| {
                        vec![
                            c.name.clone(),
                            c.column_type.clone(),
                            c.collation.clone(),
                            if c.nullable { "YES" } else { "NO" }.into(),
                            c.key.clone(),
                            c.default.clone().unwrap_or_else(|| "(NULL)".into()),
                            c.extra.clone(),
                            c.comment.clone(),
                        ]
                    })
                    .collect::<Vec<_>>(),
                usize::MAX,
            )];
            let idx = indexes
                .iter()
                .map(|i| {
                    let cols: Vec<String> = i.columns.iter().map(|c| c.name.clone()).collect();
                    vec![i.name.clone(), cols.join(", "), if i.unique { "Yes" } else { "No" }.into(), i.index_type.clone()]
                })
                .collect();
            v.push(("Indexes".into(), vec!["Name", "Columns", "Unique", "Type"], idx, usize::MAX));
            let fk = fks
                .iter()
                .map(|f| {
                    vec![
                        f.name.clone(),
                        f.columns.join(", "),
                        format!("{}.{} ({})", f.ref_schema, f.ref_table, f.ref_columns.join(", ")),
                        f.on_delete.clone(),
                        f.on_update.clone(),
                    ]
                })
                .collect();
            v.push(("Foreign keys".into(), vec!["Name", "Columns", "References", "On delete", "On update"], fk, usize::MAX));
            if let Some(t) = status {
                let rows = [
                    ("Engine", t.engine.clone()),
                    ("Rows (approx.)", t.rows.to_string()),
                    ("Data size", human_bytes(t.data_length)),
                    ("Index size", human_bytes(t.index_length)),
                    ("Collation", t.collation.clone()),
                    ("Comment", t.comment.clone()),
                ];
                let rows = rows.into_iter().map(|(k, v)| vec![k.to_string(), v]).collect();
                v.push(("Table".into(), vec!["Property", "Value"], rows, usize::MAX));
            }
            v
        }
    }
}

fn plain_text(title: &str, info: &Info) -> String {
    let mut out = format!("{title}\n{}\n", "=".repeat(title.chars().count()));
    for (h, head, rows, _) in sections(info) {
        if rows.is_empty() {
            continue;
        }
        let w: Vec<usize> =
            (0..head.len()).map(|i| rows.iter().map(|r| r[i].chars().count()).max().unwrap_or(0).max(head[i].chars().count())).collect();
        let line = |r: Vec<String>| r.iter().zip(&w).map(|(v, w)| format!("{v:<w$}")).collect::<Vec<_>>().join("  ").trim_end().to_string();
        out.push_str(&format!("\n{h}\n{}\n", "-".repeat(h.chars().count())));
        out.push_str(&line(head.iter().map(|h| h.to_string()).collect()));
        out.push('\n');
        for r in rows {
            out.push_str(&line(r));
            out.push('\n');
        }
    }
    if let Info::Table { ddl, .. } = info {
        out.push_str(&format!("\nDDL\n---\n{ddl}\n"));
    }
    out
}

impl InfoPane {
    fn load(&mut self, ctx: &egui::Context, s: &ServerHandle, sel: Selection) {
        self.wanted = Some(sel.clone());
        self.redundant_result = None;
        let session = s.session.clone();
        self.task = runtime::spawn(ctx, async move {
            let mut c = session.conn().await.map_err(|e| e.to_string())?;
            let e = |e: sqlvanta_core::error::Error| e.to_string();
            match (sel.database, sel.table) {
                (Some(d), Some((t, view))) => {
                    let columns = c.columns(&d, &t).await.map_err(e)?;
                    let indexes = c.indexes(&d, &t).await.unwrap_or_default();
                    let fks = c.foreign_keys(&d, &t).await.unwrap_or_default();
                    let kind = if view { ObjectKind::View } else { ObjectKind::Table };
                    let ddl = c.show_create(kind, &d, &t).await.unwrap_or_else(|e| format!("-- {e}"));
                    let status = c.list_objects(&d).await.ok().and_then(|o| o.tables.into_iter().find(|x| x.name == t));
                    Ok(Info::Table { columns, indexes, fks, status, ddl })
                }
                (Some(d), None) => Ok(Info::Database(Box::new(c.list_objects(&d).await.map_err(e)?))),
                _ => {
                    let i = session.info();
                    let mut v = vec![
                        ("Server".to_string(), i.label()),
                        ("Connected as".into(), i.current_user.clone()),
                        ("Encrypted (TLS)".into(), if i.tls { "Yes" } else { "No" }.into()),
                    ];
                    v.extend(c.status().await.map_err(e)?);
                    Ok(Info::Server(v))
                }
            }
        });
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx, s: &ServerHandle) {
        let egui = ui.ctx().clone();
        if let Some(r) = self.task.take() {
            if let Some(w) = self.wanted.clone() {
                self.loaded = Some((w, r));
            }
        }
        let sel = ctx.selection.clone();
        if self.wanted.as_ref() != Some(&sel) {
            self.load(&egui, s, sel.clone());
        }
        let title = match (&sel.database, &sel.table) {
            (Some(d), Some((t, _))) => format!("{d}.{t}"),
            (Some(d), None) => format!("Database {d}"),
            _ => s.session.profile().display_target(),
        };
        ui.horizontal(|ui| {
            ui.label("Format:");
            ui.selectable_value(&mut self.plain, false, "Formatted");
            ui.selectable_value(&mut self.plain, true, "Text");
            if icons::button(ui, Icon::Refresh, 16.0, !self.task.is_running(), false, "Refresh").clicked() {
                self.load(&egui, s, sel.clone());
            }
            if let (Some(db), None) = (&sel.database, &sel.table) {
                let busy = self.redundant.is_some();
                if ui.add_enabled(!busy, egui::Button::new("Find redundant indexes")).clicked() {
                    let (session, db) = (s.session.clone(), db.clone());
                    self.redundant = Some(runtime::spawn(&egui, async move {
                        let mut out = Vec::new();
                        if let Ok(mut c) = session.conn().await {
                            for t in c.list_objects(&db).await.map(|o| o.tables).unwrap_or_default() {
                                out.extend(redundant(&t.name, &c.indexes(&db, &t.name).await.unwrap_or_default()));
                            }
                        }
                        out
                    }));
                }
            }
            if self.task.is_running() || self.redundant.is_some() {
                ui.spinner();
            }
        });
        if let Some(r) = self.redundant.as_mut().and_then(|t| t.take()) {
            self.redundant = None;
            self.redundant_result = Some(r);
        }
        egui::ScrollArea::both().auto_shrink([false, false]).show(ui, |ui| match &self.loaded {
            Some((w, Ok(info))) if *w == sel => {
                if self.plain {
                    let t = plain_text(&title, info);
                    ui.add(egui::Label::new(RichText::new(t).monospace()).selectable(true).wrap_mode(egui::TextWrapMode::Extend));
                    return;
                }
                ui.heading(&title);
                if let Some(r) = &self.redundant_result {
                    if r.is_empty() {
                        ui.colored_label(theme::SUCCESS, "No redundant indexes found.");
                    }
                    for l in r {
                        ui.colored_label(theme::WARNING, l);
                    }
                }
                for (h, head, rows, num) in sections(info) {
                    if !rows.is_empty() {
                        ui.add_space(8.0);
                        ui.label(RichText::new(&h).strong().color(theme::ACCENT));
                        table_grid(ui, &h, &head, &rows, num);
                    }
                }
                if let Info::Table { ddl, .. } = info {
                    ui.add_space(8.0);
                    ui.label(RichText::new("DDL").strong().color(theme::ACCENT));
                    let font = egui::FontId::monospace(ctx.settings.font_size);
                    ui.add(egui::Label::new(crate::widgets::highlight::layout(ddl, font, &theme::syntax(ctx.dark))).selectable(true));
                }
            }
            Some((w, Err(e))) if *w == sel => {
                ui.colored_label(theme::DANGER, e);
            }
            _ => {}
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlvanta_core::db::meta::IndexColumn;

    fn idx(name: &str, unique: bool, cols: &[&str]) -> IndexInfo {
        let columns = cols.iter().map(|c| IndexColumn { name: c.to_string(), ..Default::default() }).collect();
        IndexInfo { name: name.into(), unique, index_type: "BTREE".into(), columns, comment: String::new() }
    }

    #[test]
    fn redundant_indexes() {
        let i = [idx("PRIMARY", true, &["id"]), idx("a", false, &["x"]), idx("ab", false, &["x", "y"]), idx("u", true, &["x"])];
        let r = redundant("t", &i);
        assert_eq!(r.len(), 1, "{r:?}");
        assert!(r[0].contains("“a”"));
        assert_eq!(redundant("t", &[idx("p", false, &["x"]), idx("q", false, &["x"])]).len(), 1);
        assert!(redundant("t", &[idx("p", false, &["y"]), idx("q", false, &["x", "y"])]).is_empty());
    }
}
