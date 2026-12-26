//! Snippet library: built-in and user snippets with variables.

use crate::i18n::tr;
use std::collections::BTreeMap;

use egui::RichText;
use sqlvanta_core::profile::EngineKind;
use sqlvanta_core::snippets::{self, Snippet, SnippetStore};
use uuid::Uuid;

use super::{Action, AppCtx, TabView};
use crate::theme;
use crate::widgets::editor::{self, Completions, EditorState};

const ENGINES: [EngineKind; 5] = [EngineKind::MySql, EngineKind::Postgres, EngineKind::SqlServer, EngineKind::Sqlite, EngineKind::Oracle];

/// Editable copy of a snippet.
struct Draft {
    /// `None` while the snippet has not been saved yet.
    id: Option<Uuid>,
    builtin: bool,
    name: String,
    description: String,
    tags: String,
    engine: Option<EngineKind>,
    prefix: String,
    sql: String,
    original: String,
    editor: EditorState,
}

impl Draft {
    fn blank() -> Self {
        Self {
            id: None,
            builtin: false,
            name: tr("New snippet").into(),
            description: String::new(),
            tags: String::new(),
            engine: None,
            prefix: String::new(),
            sql: "SELECT ${columns:*}\nFROM ${table};\n".into(),
            original: String::new(),
            editor: EditorState::default(),
        }
    }

    fn from_snippet(s: &Snippet) -> Self {
        let d = Self {
            id: Some(s.id),
            builtin: s.builtin,
            name: s.name.clone(),
            description: s.description.clone(),
            tags: s.tags.join(", "),
            engine: s.engine,
            prefix: s.prefix.clone(),
            sql: s.sql.clone(),
            original: String::new(),
            editor: EditorState::default(),
        };
        Self { original: d.fingerprint(), ..d }
    }

    fn fingerprint(&self) -> String {
        format!("{}\u{1}{}\u{1}{}\u{1}{:?}\u{1}{}\u{1}{}", self.name, self.description, self.tags, self.engine, self.prefix, self.sql)
    }

    fn dirty(&self) -> bool {
        self.id.is_none() || self.fingerprint() != self.original
    }

    fn to_snippet(&self) -> Snippet {
        let mut s = Snippet::new(self.name.trim(), &self.sql);
        if let Some(id) = self.id {
            s.id = id;
        }
        s.description = self.description.trim().to_string();
        s.tags = parse_tags(&self.tags);
        s.engine = self.engine;
        s.prefix = self.prefix.trim().to_string();
        s
    }
}

/// Split a comma separated tag list, trimming and dropping empties and
/// duplicates.
pub fn parse_tags(s: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for t in s.split(',').map(str::trim).filter(|t| !t.is_empty()) {
        if !out.iter().any(|o| o.eq_ignore_ascii_case(t)) {
            out.push(t.to_string());
        }
    }
    out
}

/// Tags that make a snippet a favorite, in `folder` if one is given.
pub fn favorite_tags(folder: &str) -> Vec<String> {
    let folder = folder.trim().replace(',', " ");
    let mut tags = vec!["favorite".to_string()];
    if !folder.is_empty() {
        tags.push(format!("folder:{folder}"));
    }
    tags
}

/// The entries of the Favorites menu, grouped by folder; returns the SQL of
/// the one clicked.
pub fn favorites_menu(ui: &mut egui::Ui, data_dir: &std::path::Path, engine: Option<EngineKind>) -> Option<String> {
    let store = SnippetStore::load(data_dir).ok()?;
    let mut folders: BTreeMap<&str, Vec<&Snippet>> = BTreeMap::new();
    for s in store.user.iter().filter(|s| s.applies_to(engine) && s.tags.iter().any(|t| t == "favorite")) {
        let folder = s.tags.iter().find_map(|t| t.strip_prefix("folder:")).unwrap_or("");
        folders.entry(folder).or_default().push(s);
    }
    if folders.is_empty() {
        ui.add_enabled(false, egui::Button::new(crate::icons::indented(tr("No favorites yet"))));
    }
    let mut picked = None;
    let mut entry = |ui: &mut egui::Ui, s: &Snippet| {
        if ui.button(crate::icons::indented(s.name.as_str())).on_hover_text(&s.sql).clicked() {
            picked = Some(expand_with(&s.sql, &[]));
            ui.close();
        }
    };
    for (folder, list) in folders {
        if folder.is_empty() {
            for s in list {
                entry(ui, s);
            }
        } else {
            ui.menu_button(crate::icons::indented(folder), |ui| {
                for s in list {
                    entry(ui, s);
                }
            });
        }
    }
    picked
}

/// Expand `sql` with the values typed into the variable form.
pub fn expand_with(sql: &str, vars: &[(String, String)]) -> String {
    let map: BTreeMap<String, String> = vars.iter().cloned().collect();
    snippets::expand(sql, &map)
}

struct FillForm {
    server: Uuid,
    sql: String,
    vars: Vec<(String, String)>,
}

struct ListRow {
    id: Uuid,
    name: String,
    builtin: bool,
    engine: Option<EngineKind>,
    prefix: String,
    description: String,
}

pub struct SnippetsTab {
    server: Option<Uuid>,
    store: Option<SnippetStore>,
    load_error: Option<String>,
    search: String,
    only_engine: bool,
    selected: Option<Uuid>,
    draft: Option<Draft>,
    confirm_delete: Option<Uuid>,
    fill: Option<FillForm>,
    target: Option<Uuid>,
    id: Uuid,
}

impl SnippetsTab {
    pub fn new(server: Option<Uuid>) -> Self {
        Self {
            server,
            store: None,
            load_error: None,
            search: String::new(),
            only_engine: true,
            selected: None,
            draft: None,
            confirm_delete: None,
            fill: None,
            target: server,
            id: Uuid::new_v4(),
        }
    }

    fn engine(&self, ctx: &AppCtx) -> Option<EngineKind> {
        self.server.and_then(|id| ctx.server(id)).map(|s| s.session.kind())
    }

    fn rows(&self, engine: Option<EngineKind>) -> Vec<ListRow> {
        let Some(store) = &self.store else { return Vec::new() };
        let list = if self.only_engine { store.search(&self.search, engine) } else { store.search(&self.search, None) };
        list.into_iter()
            .map(|s| ListRow {
                id: s.id,
                name: s.name.clone(),
                builtin: s.builtin,
                engine: s.engine,
                prefix: s.prefix.clone(),
                description: s.description.clone(),
            })
            .collect()
    }

    fn select(&mut self, id: Uuid) {
        self.selected = Some(id);
        self.draft = self.store.as_ref().and_then(|s| s.get(id)).map(Draft::from_snippet);
    }

    fn save_draft(&mut self, ctx: &mut AppCtx) {
        let (Some(store), Some(d)) = (self.store.as_mut(), self.draft.as_mut()) else { return };
        let snippet = d.to_snippet();
        let result = if d.id.is_some() { store.update(snippet.clone()).map(|_| snippet.id) } else { store.add(snippet) };
        match result {
            Ok(id) => {
                ctx.toasts.success(tr("Snippet saved"));
                self.select(id);
            }
            Err(e) => ctx.toasts.error(e.to_string()),
        }
    }

    fn insert(&mut self, ctx: &mut AppCtx) {
        let Some(d) = &self.draft else { return };
        let first = ctx.servers.values().find(|s| s.session.kind().is_sql()).map(|s| s.id);
        let server = self.server.or(self.target).filter(|id| ctx.server(*id).is_some_and(|s| s.session.kind().is_sql())).or(first);
        let Some(server) = server else {
            ctx.toasts.warn(tr("Connect to a server first"));
            return;
        };
        let vars = snippets::variables(&d.sql);
        if vars.is_empty() {
            ctx.push(Action::OpenQuery { server, database: None, sql: d.sql.clone() });
        } else {
            self.fill = Some(FillForm { server, sql: d.sql.clone(), vars });
        }
    }

    fn list_ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx, engine: Option<EngineKind>) {
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.search)
                    .hint_text(tr("Search snippets"))
                    .desired_width(ui.available_width() - theme::button_room(ui, tr("➕ New"), 70.0)),
            );
            if ui.button(tr("➕ New")).clicked() {
                self.selected = None;
                self.draft = Some(Draft::blank());
            }
        });
        if let Some(e) = engine {
            ui.checkbox(&mut self.only_engine, tr!("Only {e}", e = e.label()));
        }
        ui.separator();
        let rows = self.rows(engine);
        let mut pick = None;
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            for r in &rows {
                let sel = self.selected == Some(r.id);
                let title = format!("{}{}", if r.builtin { "" } else { "★ " }, r.name);
                let resp = ui.selectable_label(sel, title);
                let hint = format!(
                    "{}{}{}",
                    r.description,
                    if r.prefix.is_empty() { String::new() } else { tr!("\nprefix: {prefix}", prefix = r.prefix) },
                    r.engine.map(|e| tr!("\nengine: {e}", e = e.label())).unwrap_or_default()
                );
                let resp = if hint.trim().is_empty() { resp } else { resp.on_hover_text(hint) };
                if resp.clicked() {
                    pick = Some(r.id);
                }
            }
            if rows.is_empty() {
                ui.label(RichText::new(tr("No snippets match.")).color(theme::muted(ui)));
            }
        });
        let _ = ctx;
        if let Some(id) = pick {
            self.select(id);
        }
    }

    fn editor_ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        let Some(draft) = self.draft.as_mut() else {
            ui.add_space(20.0);
            ui.label(RichText::new(tr("Select a snippet, or create a new one.")).color(theme::muted(ui)));
            return;
        };
        let mut save = false;
        let mut duplicate = false;
        let mut delete = false;
        let mut insert = false;
        let builtin = draft.builtin;
        ui.horizontal(|ui| {
            if builtin {
                ui.label(RichText::new(tr("Built-in (read-only)")).color(theme::muted(ui)));
                duplicate = ui.button(tr("🗐 Duplicate to my snippets")).clicked();
            } else {
                save = ui.add_enabled(draft.dirty(), egui::Button::new(tr("💾 Save"))).clicked();
                if draft.id.is_some() {
                    duplicate = ui.button(tr("🗐 Duplicate")).clicked();
                    delete = ui.button(RichText::new(tr("🗑 Delete")).color(theme::danger())).clicked();
                }
            }
            insert = ui.button(RichText::new(tr("▶ Insert into new query tab")).color(theme::success())).clicked() || insert;
        });
        ui.add_space(4.0);
        egui::Grid::new(("snip-meta", self.id)).num_columns(2).spacing([8.0, 4.0]).show(ui, |ui| {
            ui.label(tr("Name"));
            ui.add_enabled(!builtin, egui::TextEdit::singleline(&mut draft.name).desired_width(360.0));
            ui.end_row();
            ui.label(tr("Description"));
            ui.add_enabled(!builtin, egui::TextEdit::singleline(&mut draft.description).desired_width(360.0));
            ui.end_row();
            ui.label(tr("Tags"));
            ui.add_enabled(!builtin, egui::TextEdit::singleline(&mut draft.tags).hint_text(tr("comma separated")).desired_width(360.0));
            ui.end_row();
            ui.label(tr("Engine"));
            ui.add_enabled_ui(!builtin, |ui| {
                egui::ComboBox::from_id_salt(("snip-engine", self.id))
                    .selected_text(draft.engine.map(|e| e.label()).unwrap_or(tr("Any engine")))
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut draft.engine, None, tr("Any engine"));
                        for e in ENGINES {
                            ui.selectable_value(&mut draft.engine, Some(e), e.label());
                        }
                    });
            });
            ui.end_row();
            ui.label(tr("Prefix"));
            ui.add_enabled(
                !builtin,
                egui::TextEdit::singleline(&mut draft.prefix).hint_text(tr("autocomplete shortcut, e.g. tsize")).desired_width(200.0),
            );
            ui.end_row();
        });
        let vars = snippets::variables(&draft.sql);
        if !vars.is_empty() {
            let names: Vec<String> =
                vars.iter().map(|(n, d)| if d.is_empty() { format!("${{{n}}}") } else { format!("${{{n}:{d}}}") }).collect();
            ui.label(RichText::new(tr!("Variables: {names}", names = names.join("  "))).small().color(theme::muted(ui)));
        }
        ui.add_space(4.0);
        ui.label("SQL");
        egui::Frame::new().fill(ui.visuals().extreme_bg_color).inner_margin(4.0).show(ui, |ui| {
            let id = egui::Id::unique(self.id).with("snip-editor");
            let mut none = |_: &str, _: usize| Completions::default();
            if builtin {
                let mut copy = draft.sql.clone();
                editor::code_editor(ui, id, &mut copy, &mut draft.editor, ctx.settings.font_size, false, ctx.dark, &mut none);
            } else {
                editor::code_editor(ui, id, &mut draft.sql, &mut draft.editor, ctx.settings.font_size, false, ctx.dark, &mut none);
            }
        });

        if save {
            self.save_draft(ctx);
        }
        if duplicate {
            let id = self.draft.as_ref().and_then(|d| d.id);
            if let (Some(id), Some(store)) = (id, self.store.as_mut()) {
                match store.duplicate(id) {
                    Ok(new) => {
                        ctx.toasts.success(tr("Duplicated"));
                        self.select(new);
                    }
                    Err(e) => ctx.toasts.error(e.to_string()),
                }
            }
        }
        if delete {
            self.confirm_delete = self.draft.as_ref().and_then(|d| d.id);
        }
        if insert {
            self.insert(ctx);
        }
    }

    fn dialogs(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        if let Some(id) = self.confirm_delete {
            let name = self.store.as_ref().and_then(|s| s.get(id)).map(|s| s.name.clone()).unwrap_or_default();
            let mut close = false;
            egui::Modal::new(egui::Id::unique(self.id).with("snip-del")).show(ui.ctx(), |ui| {
                ui.heading(tr("Delete snippet"));
                ui.label(tr!("Delete \"{name}\"? This cannot be undone.", name = name));
                ui.horizontal(|ui| {
                    if ui.button(RichText::new(tr("Delete")).color(theme::danger())).clicked() {
                        if let Some(store) = self.store.as_mut() {
                            match store.delete(id) {
                                Ok(()) => {
                                    ctx.toasts.success(tr("Snippet deleted"));
                                    self.selected = None;
                                    self.draft = None;
                                }
                                Err(e) => ctx.toasts.error(e.to_string()),
                            }
                        }
                        close = true;
                    }
                    if ui.button(tr("Cancel")).clicked() {
                        close = true;
                    }
                });
            });
            if close {
                self.confirm_delete = None;
            }
        }

        if self.fill.is_some() {
            let mut run = false;
            let mut cancel = false;
            egui::Modal::new(egui::Id::unique(self.id).with("snip-fill")).show(ui.ctx(), |ui| {
                ui.heading(tr("Snippet variables"));
                if let Some(f) = self.fill.as_mut() {
                    egui::Grid::new(("snip-fill-grid", self.id)).num_columns(2).spacing([8.0, 6.0]).show(ui, |ui| {
                        for (name, value) in f.vars.iter_mut() {
                            ui.label(RichText::new(name.as_str()).monospace());
                            ui.add(egui::TextEdit::singleline(value).desired_width(260.0));
                            ui.end_row();
                        }
                    });
                }
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    run = ui.button(RichText::new(tr("Insert")).color(theme::success())).clicked();
                    cancel = ui.button(tr("Cancel")).clicked();
                });
            });
            if run {
                if let Some(f) = self.fill.take() {
                    let sql = expand_with(&f.sql, &f.vars);
                    ctx.push(Action::OpenQuery { server: f.server, database: None, sql });
                }
            } else if cancel {
                self.fill = None;
            }
        }
    }
}

impl TabView for SnippetsTab {
    fn title(&self) -> String {
        tr("Snippets").into()
    }
    fn icon(&self) -> crate::icons::Icon {
        crate::icons::Icon::Text
    }
    fn server(&self) -> Option<Uuid> {
        self.server
    }
    fn key(&self) -> Option<String> {
        Some("snippets".into())
    }
    fn dirty(&self) -> bool {
        self.draft.as_ref().map(|d| !d.builtin && d.id.is_some() && d.dirty()).unwrap_or(false)
    }

    fn ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        if self.store.is_none() && self.load_error.is_none() {
            match SnippetStore::load(ctx.data_dir) {
                Ok(s) => self.store = Some(s),
                Err(e) => self.load_error = Some(e.to_string()),
            }
        }
        if let Some(e) = &self.load_error {
            ui.colored_label(theme::danger(), tr!("Cannot load snippets: {e}", e = e));
            return;
        }
        let engine = self.engine(ctx);
        // Without a bound server the insert target is chosen here.
        if self.server.is_none() {
            ui.horizontal(|ui| {
                ui.label(tr("Insert into server:"));
                let mut servers: Vec<_> = ctx.servers.values().filter(|s| s.session.kind().is_sql()).collect();
                servers.sort_by(|a, b| a.name.cmp(&b.name));
                let current = self.target.and_then(|t| ctx.server(t)).map(|s| s.name.clone()).unwrap_or_else(|| "(none)".into());
                egui::ComboBox::from_id_salt(("snip-target", self.id)).selected_text(current).show_ui(ui, |ui| {
                    for s in servers {
                        ui.selectable_value(&mut self.target, Some(s.id), &s.name);
                    }
                });
            });
            ui.separator();
        }

        egui::Panel::left(egui::Id::unique(self.id).with("snip-list"))
            .resizable(true)
            .default_size(280.0)
            .show(ui, |ui| self.list_ui(ui, ctx, engine));
        egui::CentralPanel::default().show(ui, |ui| self.editor_ui(ui, ctx));
        self.dialogs(ui, ctx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tags() {
        assert_eq!(parse_tags(" a, b ,,A, c"), vec!["a", "b", "c"]);
        assert!(parse_tags("").is_empty());
    }

    #[test]
    fn expansion() {
        let sql = "SELECT * FROM ${t} LIMIT ${n:10}";
        let vars = snippets::variables(sql);
        assert_eq!(vars.len(), 2);
        let filled = vec![("t".to_string(), "users".to_string()), ("n".to_string(), "10".to_string())];
        assert_eq!(expand_with(sql, &filled), "SELECT * FROM users LIMIT 10");
        assert_eq!(expand_with(sql, &[("t".to_string(), "x".to_string())]), "SELECT * FROM x LIMIT 10");
    }

    #[test]
    fn draft_roundtrip() {
        let mut d = Draft::blank();
        d.tags = "x, y".into();
        d.prefix = " pre ".into();
        let s = d.to_snippet();
        assert_eq!(s.tags, vec!["x", "y"]);
        assert_eq!(s.prefix, "pre");
        let d2 = Draft::from_snippet(&s);
        assert!(!d2.dirty());
    }
}
