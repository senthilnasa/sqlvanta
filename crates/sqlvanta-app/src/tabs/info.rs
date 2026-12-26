//! "Info" pane: facts about the object selected in the object browser —
//! server, database, table, view, routine, trigger or event — as formatted
//! text or plain text, with a search box.

use crate::i18n::tr;
use egui::RichText;
use sqlvanta_core::db::meta::{ColumnInfo, DbObjects, ForeignKeyInfo, IndexInfo, ObjectKind, TableInfo};
use sqlvanta_core::engine::{Connection, Dialect};

use super::{Action, AppCtx, Selection, ServerHandle};
use crate::explorer::{human_bytes, Node, ObjCmd};
use crate::icons::{self, Icon};
use crate::runtime::{self, Task};
use crate::theme;

#[derive(Clone)]
#[allow(clippy::large_enum_variant)] // one value per pane
enum Info {
    Server(Vec<Section>),
    Database(Box<DbObjects>, Vec<Section>),
    Table {
        columns: Vec<ColumnInfo>,
        indexes: Vec<IndexInfo>,
        fks: Vec<ForeignKeyInfo>,
        extra: Vec<Section>,
        ddl: String,
    },
    /// A routine, trigger or event.
    Object {
        extra: Vec<Section>,
        ddl: String,
    },
}

#[derive(Default)]
pub struct InfoPane {
    loaded: Option<(Selection, Result<Info, String>)>,
    wanted: Option<Selection>,
    task: Task<Result<Info, String>>,
    plain: bool,
    search: String,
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
            out.push(tr!("{table}: index “{index}” is covered by “{other}”", table = table, index = a.name, other = b.name));
        }
    }
    out
}

/// Draw a section; with `links` the first column is clickable and the clicked
/// name is returned.
fn table_grid(ui: &mut egui::Ui, s: &Section, links: bool) -> Option<String> {
    let mut clicked = None;
    egui::Grid::new(&s.title).striped(true).num_columns(s.head.len()).spacing([18.0, 4.0]).show(ui, |ui| {
        for h in &s.head {
            ui.label(RichText::new(h).strong());
        }
        ui.end_row();
        for r in &s.rows {
            for (i, v) in r.iter().enumerate() {
                if links && i == 0 {
                    if ui.link(v).clicked() {
                        clicked = Some(v.clone());
                    }
                } else {
                    ui.add(egui::Label::new(v).selectable(true));
                }
            }
            ui.end_row();
        }
    });
    clicked
}

/// A titled table of the pane.
#[derive(Clone)]
struct Section {
    title: String,
    head: Vec<String>,
    rows: Vec<Vec<String>>,
}

impl Section {
    fn new(title: impl Into<String>, head: &[&str], rows: Vec<Vec<String>>) -> Self {
        Self { title: title.into(), head: head.iter().map(|h| h.to_string()).collect(), rows }
    }

    fn pairs(title: &str, rows: Vec<(String, String)>) -> Self {
        Self::new(title, &[tr("Property"), tr("Value")], rows.into_iter().map(|(k, v)| vec![k, v]).collect())
    }
}

fn sections(info: &Info) -> Vec<Section> {
    let names = |t: &str, v: Vec<String>| Section::new(t, &[tr("Name")], v.into_iter().map(|n| vec![n]).collect());
    match info {
        Info::Server(v) => v.clone(),
        Info::Object { extra, .. } => extra.clone(),
        Info::Database(o, extra) => {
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
            let head = [tr("Name"), tr("Engine"), tr("Rows (approx.)"), tr("Data size"), tr("Index size"), tr("Total size")];
            let tables = Section::new(tr!("Tables ({count})", count = o.tables.len()), &head, o.tables.iter().map(row).collect());
            let mut v = vec![tables];
            // MySQL gives more about views and routines than their names.
            if extra.is_empty() {
                v.push(names(tr("Views"), o.views.clone()));
                v.push(names(tr("Stored procedures"), o.procedures.iter().map(|r| r.name.clone()).collect()));
                v.push(names(tr("Functions"), o.functions.iter().map(|r| r.name.clone()).collect()));
            }
            v.extend(extra.clone());
            v.push(names(
                tr("Triggers"),
                o.triggers
                    .iter()
                    .map(|t| {
                        tr!("{name} ({timing} {event} on {table})", name = t.name, timing = t.timing, event = t.event, table = t.table)
                    })
                    .collect(),
            ));
            v.push(names(tr("Events"), o.events.iter().map(|e| e.name.clone()).collect()));
            v
        }
        Info::Table { columns, indexes, fks, extra, .. } => {
            let cols = columns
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
                .collect();
            let head = [tr("Name"), tr("Type"), tr("Collation"), tr("Null"), tr("Key"), tr("Default"), tr("Extra"), tr("Comment")];
            let mut v = vec![Section::new(tr("Columns"), &head, cols)];
            let idx = indexes
                .iter()
                .map(|i| {
                    let cols: Vec<String> = i.columns.iter().map(|c| c.name.clone()).collect();
                    vec![i.name.clone(), cols.join(", "), if i.unique { tr("Yes") } else { tr("No") }.into(), i.index_type.clone()]
                })
                .collect();
            v.push(Section::new(tr("Indexes"), &[tr("Name"), tr("Columns"), tr("Unique"), tr("Type")], idx));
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
            v.push(Section::new(tr("Foreign keys"), &[tr("Name"), tr("Columns"), tr("References"), tr("On delete"), tr("On update")], fk));
            v.extend(extra.clone());
            v
        }
    }
}

/// Keep the rows that mention `needle`, and the sections that still have any.
fn matching(mut sections: Vec<Section>, needle: &str) -> Vec<Section> {
    let needle = needle.to_lowercase();
    for s in &mut sections {
        s.rows.retain(|r| needle.is_empty() || r.iter().any(|v| v.to_lowercase().contains(&needle)));
    }
    sections.retain(|s| !s.rows.is_empty());
    sections
}

fn plain_text(title: &str, sections: &[Section], ddl: Option<&str>) -> String {
    let mut out = format!("{title}\n{}\n", "=".repeat(title.chars().count()));
    for s in sections {
        let w: Vec<usize> = (0..s.head.len())
            .map(|i| s.rows.iter().map(|r| r[i].chars().count()).max().unwrap_or(0).max(s.head[i].chars().count()))
            .collect();
        let line = |r: &[String]| r.iter().zip(&w).map(|(v, w)| format!("{v:<w$}")).collect::<Vec<_>>().join("  ").trim_end().to_string();
        out.push_str(&format!("\n{}\n{}\n{}\n", s.title, "-".repeat(s.title.chars().count()), line(&s.head)));
        for r in &s.rows {
            out.push_str(&line(r));
            out.push('\n');
        }
    }
    if let Some(ddl) = ddl {
        out.push_str(&format!("\nDDL\n---\n{ddl}\n"));
    }
    out
}

fn ddl_of(info: &Info) -> Option<&str> {
    match info {
        Info::Table { ddl, .. } | Info::Object { ddl, .. } => Some(ddl),
        _ => None,
    }
}

/// The text rows of one query; nothing when the server refuses it.
async fn rows(c: &mut Connection, sql: &str) -> Vec<Vec<String>> {
    let out = c.execute_script(sql, &Default::default(), &Default::default(), |_, _| {}).await;
    let set = out.into_iter().next().and_then(|o| o.result_sets.into_iter().next());
    set.map(|s| s.rows.iter().map(|r| r.iter().map(|v| v.display()).collect()).collect()).unwrap_or_default()
}

/// Views and routines of a database with definer and security (MySQL).
async fn database_extra(c: &mut Connection, db: &str) -> Vec<Section> {
    let d = Dialect::MySql.quote_literal(db);
    let views = rows(
        c,
        &format!(
            "SELECT TABLE_NAME, IS_UPDATABLE, DEFINER, SECURITY_TYPE FROM information_schema.VIEWS WHERE TABLE_SCHEMA = {d} ORDER BY 1"
        ),
    )
    .await;
    let routines = rows(c, &format!("SELECT ROUTINE_NAME, ROUTINE_TYPE, DEFINER, SECURITY_TYPE, ROUTINE_COMMENT FROM information_schema.ROUTINES WHERE ROUTINE_SCHEMA = {d} ORDER BY 2 DESC, 1")).await;
    vec![
        Section::new(tr("Views"), &[tr("Name"), tr("Updatable"), tr("Definer"), tr("Security")], views),
        Section::new(
            tr("Stored procedures and functions"),
            &[tr("Name"), tr("Type"), tr("Definer"), tr("Security"), tr("Comment")],
            routines,
        ),
    ]
}

/// Property / value rows of the only row of `information_schema.<view>`.
async fn properties(c: &mut Connection, what: &[&str], from: &str) -> Vec<(String, String)> {
    let list = rows(c, &format!("SELECT {} FROM information_schema.{from}", what.join(", "))).await;
    let label = |w: &str| {
        let l = w.to_lowercase().replace('_', " ");
        l[..1].to_uppercase() + &l[1..]
    };
    list.into_iter().next().map(|r| what.iter().zip(r).map(|(w, v)| (label(w), v)).collect()).unwrap_or_default()
}

/// Facts about a view, routine, trigger or event (MySQL).
async fn object_extra(c: &mut Connection, db: &str, kind: ObjectKind, name: &str) -> Vec<Section> {
    let (d, n) = (Dialect::MySql.quote_literal(db), Dialect::MySql.quote_literal(name));
    let (title, what, from): (&str, &[&str], String) = match kind {
        ObjectKind::View => (
            tr("View"),
            &["IS_UPDATABLE", "DEFINER", "SECURITY_TYPE", "CHECK_OPTION"],
            format!("VIEWS WHERE TABLE_SCHEMA = {d} AND TABLE_NAME = {n}"),
        ),
        ObjectKind::Procedure | ObjectKind::Function => (
            tr("Routine"),
            &[
                "ROUTINE_TYPE",
                "DTD_IDENTIFIER",
                "DEFINER",
                "SECURITY_TYPE",
                "IS_DETERMINISTIC",
                "SQL_DATA_ACCESS",
                "CREATED",
                "LAST_ALTERED",
                "ROUTINE_COMMENT",
            ],
            format!("ROUTINES WHERE ROUTINE_SCHEMA = {d} AND ROUTINE_NAME = {n} AND ROUTINE_TYPE = '{}'", kind.keyword()),
        ),
        ObjectKind::Trigger => (
            tr("Trigger"),
            &["EVENT_OBJECT_TABLE", "ACTION_TIMING", "EVENT_MANIPULATION", "DEFINER", "CREATED"],
            format!("TRIGGERS WHERE TRIGGER_SCHEMA = {d} AND TRIGGER_NAME = {n}"),
        ),
        _ => (
            tr("Event"),
            &[
                "STATUS",
                "EVENT_TYPE",
                "EXECUTE_AT",
                "INTERVAL_VALUE",
                "INTERVAL_FIELD",
                "STARTS",
                "ENDS",
                "DEFINER",
                "LAST_EXECUTED",
                "EVENT_COMMENT",
            ],
            format!("EVENTS WHERE EVENT_SCHEMA = {d} AND EVENT_NAME = {n}"),
        ),
    };
    vec![Section::pairs(title, properties(c, what, &from).await)]
}

async fn table_properties(c: &mut Connection, db: &str, table: &str) -> Vec<Section> {
    let t = c.list_objects(db).await.ok().and_then(|o| o.tables.into_iter().find(|x| x.name == table));
    let Some(t) = t else { return Vec::new() };
    let rows = [
        (tr("Engine"), t.engine.clone()),
        (tr("Rows (approx.)"), t.rows.to_string()),
        (tr("Data size"), human_bytes(t.data_length)),
        (tr("Index size"), human_bytes(t.index_length)),
        (tr("Collation"), t.collation.clone()),
        (tr("Comment"), t.comment.clone()),
    ];
    vec![Section::pairs(tr("Table"), rows.into_iter().map(|(k, v)| (k.to_string(), v)).collect())]
}

impl InfoPane {
    fn load(&mut self, ctx: &egui::Context, s: &ServerHandle, sel: Selection) {
        self.wanted = Some(sel.clone());
        self.redundant_result = None;
        let session = s.session.clone();
        self.task = runtime::spawn(ctx, async move {
            let mut c = session.conn().await.map_err(|e| e.to_string())?;
            let e = |e: sqlvanta_core::error::Error| e.to_string();
            let mysql = session.dialect() == Dialect::MySql;
            if let (Some(d), Some((kind, name))) = (&sel.database, &sel.object) {
                let ddl = c
                    .show_create(*kind, d, name)
                    .await
                    .unwrap_or_else(|e| format!("-- {}", sqlvanta_core::sql::comment_text(&e.to_string())));
                let extra = if mysql { object_extra(&mut c, d, *kind, name).await } else { Vec::new() };
                return Ok(Info::Object { extra, ddl });
            }
            match (sel.database, sel.table) {
                (Some(d), Some((t, view))) => {
                    let columns = c.columns(&d, &t).await.map_err(e)?;
                    let indexes = c.indexes(&d, &t).await.unwrap_or_default();
                    let fks = c.foreign_keys(&d, &t).await.unwrap_or_default();
                    let kind = if view { ObjectKind::View } else { ObjectKind::Table };
                    let ddl = c
                        .show_create(kind, &d, &t)
                        .await
                        .unwrap_or_else(|e| format!("-- {}", sqlvanta_core::sql::comment_text(&e.to_string())));
                    let extra = match view {
                        true if mysql => object_extra(&mut c, &d, kind, &t).await,
                        true => Vec::new(),
                        false => table_properties(&mut c, &d, &t).await,
                    };
                    Ok(Info::Table { columns, indexes, fks, extra, ddl })
                }
                (Some(d), None) => {
                    let objects = c.list_objects(&d).await.map_err(e)?;
                    let extra = if mysql { database_extra(&mut c, &d).await } else { Vec::new() };
                    Ok(Info::Database(Box::new(objects), extra))
                }
                _ => {
                    let i = session.info();
                    let mut v = vec![Section::pairs(
                        tr("Server"),
                        vec![
                            (tr("Server").to_string(), i.label()),
                            (tr("Connected as").into(), i.current_user.clone()),
                            (tr("Encrypted (TLS)").into(), if i.tls { tr("Yes") } else { tr("No") }.into()),
                        ],
                    )];
                    v.push(Section::pairs(tr("Status"), c.status().await.map_err(e)?));
                    // A missing privilege hides the settings, not the page.
                    v.push(match c.variables(true).await {
                        Ok(vars) => Section::new(
                            tr("Variables"),
                            &[tr("Variable"), tr("Value")],
                            vars.into_iter().map(|(k, v)| vec![k, v]).collect(),
                        ),
                        Err(err) => Section::pairs(tr("Variables"), vec![(tr("Not available").to_string(), err.to_string())]),
                    });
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
        let title = match (&sel.database, &sel.object, &sel.table) {
            (Some(d), Some((_, n)), _) => format!("{d}.{n}"),
            (Some(d), None, Some((t, _))) => format!("{d}.{t}"),
            (Some(d), None, None) => tr!("Database {d}", d = d),
            _ => s.session.profile().display_target(),
        };
        let current = self.loaded.as_ref().filter(|(w, _)| *w == sel).map(|(_, r)| r.clone());
        let shown = current.as_ref().and_then(|r| r.as_ref().ok()).map(|i| (matching(sections(i), &self.search), ddl_of(i)));
        let database = sel.database.clone().filter(|_| sel.object.is_none() && sel.table.is_none());
        let table = sel.database.clone().zip(sel.table.clone()).filter(|(_, t)| !t.1 && sel.object.is_none());
        ui.horizontal_wrapped(|ui| {
            ui.label(tr("Format:"));
            ui.selectable_value(&mut self.plain, false, tr("Formatted"));
            ui.selectable_value(&mut self.plain, true, tr("Text"));
            if icons::button(ui, Icon::Refresh, 16.0, !self.task.is_running(), false, tr("Refresh")).clicked() {
                self.load(&egui, s, sel.clone());
            }
            ui.add(egui::TextEdit::singleline(&mut self.search).hint_text(tr("Search")).desired_width(160.0));
            if ui.add_enabled(shown.is_some(), egui::Button::new(tr("Copy"))).clicked() {
                if let Some((v, ddl)) = &shown {
                    egui.copy_text(plain_text(&title, v, *ddl));
                }
            }
            if let Some(db) = &database {
                if ui.add_enabled(self.redundant.is_none(), egui::Button::new(tr("Find redundant indexes"))).clicked() {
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
            if let Some((_, (t, _))) = &table {
                if let Some(Ok(Info::Table { indexes, .. })) = &current {
                    if ui.button(tr("Find redundant indexes")).clicked() {
                        self.redundant_result = Some(redundant(t, indexes));
                    }
                }
                let mysql = s.session.dialect() == Dialect::MySql;
                if mysql && ui.button(tr("Calculate optimal data types")).clicked() {
                    ctx.actions.push(Action::Command { server: s.id, cmd: ObjCmd::Optimizer });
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
        egui::ScrollArea::both().auto_shrink([false, false]).show(ui, |ui| {
            if let Some(Err(e)) = &current {
                ui.colored_label(theme::danger(), e);
            }
            let Some((sections, ddl)) = &shown else { return };
            if self.plain {
                let t = plain_text(&title, sections, *ddl);
                ui.add(egui::Label::new(RichText::new(t).monospace()).selectable(true).wrap_mode(egui::TextWrapMode::Extend));
                return;
            }
            ui.heading(&title);
            if let Some(r) = &self.redundant_result {
                if r.is_empty() {
                    ui.colored_label(theme::success(), tr("No redundant indexes found."));
                }
                for l in r {
                    ui.colored_label(theme::danger(), l);
                }
            }
            for sec in sections {
                ui.add_space(8.0);
                ui.label(RichText::new(&sec.title).strong().color(theme::ACCENT));
                // The names in a database's table list lead to the table.
                let link = database.as_deref().filter(|_| sec.title.starts_with("Tables ("));
                if let Some(table) = table_grid(ui, sec, link.is_some()) {
                    if let Some(db) = link {
                        let node = Node::Object(db.to_string(), ObjectKind::Table, table);
                        ctx.actions.push(Action::Reveal { server: s.id, node });
                    }
                }
            }
            if let Some(ddl) = ddl {
                ui.add_space(8.0);
                ui.label(RichText::new("DDL").strong().color(theme::ACCENT));
                let font = egui::FontId::monospace(ctx.settings.font_size);
                ui.add(egui::Label::new(crate::widgets::highlight::layout(ddl, font, &theme::syntax(ctx.dark))).selectable(true));
            }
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
    fn search_keeps_matching_rows_in_the_text() {
        let rows = vec![vec!["id".into(), "int".into()], vec!["name".into(), "varchar".into()]];
        let found = matching(vec![Section::new("Columns", &["Name", "Type"], rows)], "VAR");
        assert_eq!(found[0].rows.len(), 1);
        let text = plain_text("d.t", &found, None);
        assert!(text.contains("name  varchar") && !text.contains("int"), "{text}");
        assert!(matching(found, "nothing").is_empty());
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
