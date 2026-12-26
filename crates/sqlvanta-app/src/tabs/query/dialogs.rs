//! "Insert template" and "Add to favorites".

use crate::i18n::tr;
use egui::{Key, RichText};
use sqlvanta_core::snippets::{expand, statement_templates, Snippet, SnippetStore};

use super::QueryTab;
use crate::tabs::snippets::{favorite_tags, SnippetsTab};
use crate::tabs::{Action, AppCtx};

/// State of the "Insert template" window.
#[derive(Default)]
pub(super) struct TemplatePicker {
    filter: String,
    selected: usize,
    /// Own templates as `(group, name, sql)`, read once when it opens.
    own: Option<Vec<(String, String, String)>>,
}

/// State of the "Add to favorites" window.
pub(super) struct Favorite {
    name: String,
    folder: String,
    sql: String,
}

impl QueryTab {
    /// The selection, else the statement at the cursor.
    pub(super) fn current_text(&self) -> String {
        self.target_sql(true).0.trim().to_string()
    }

    pub(super) fn add_favorite(&mut self, ctx: &mut AppCtx) {
        let sql = self.current_text();
        if sql.is_empty() {
            ctx.toasts.warn(tr("Write or select the SQL to keep first."));
            return;
        }
        let name = super::first_line(&sql);
        self.favorite = Some(Favorite { name, folder: String::new(), sql });
    }

    pub(super) fn favorite_ui(&mut self, ctx: &mut AppCtx, egui: &egui::Context) {
        let Some(mut f) = self.favorite.take() else { return };
        let mut done = None;
        egui::Modal::new(egui::Id::unique(self.id).with("favorite")).show(egui, |ui| {
            ui.set_width(380.0);
            ui.heading(tr("Add to favorites"));
            ui.label(tr("Name"));
            let r = ui.add(egui::TextEdit::singleline(&mut f.name).desired_width(f32::INFINITY));
            if ui.memory(|m| m.focused()).is_none() {
                r.request_focus();
            }
            ui.label(tr("Folder (optional)"));
            ui.add(egui::TextEdit::singleline(&mut f.folder).desired_width(f32::INFINITY));
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if ui.button(tr("Add")).clicked() || ui.input(|i| i.key_pressed(Key::Enter)) {
                    done = Some(true);
                }
                if ui.button(tr("Cancel")).clicked() || ui.input(|i| i.key_pressed(Key::Escape)) {
                    done = Some(false);
                }
            });
        });
        match done {
            Some(true) if !f.name.trim().is_empty() => {
                let mut s = Snippet::new(f.name.trim(), &f.sql);
                s.tags = favorite_tags(&f.folder);
                s.engine = Some(self.server.session.kind());
                match SnippetStore::load(ctx.data_dir).and_then(|mut store| store.add(s)) {
                    Ok(_) => {
                        self.snippet_entries = None;
                        ctx.toasts.success(tr("Added to favorites"));
                    }
                    Err(e) => ctx.toasts.error(e.to_string()),
                }
            }
            Some(false) => {}
            _ => self.favorite = Some(f),
        }
    }

    pub(super) fn template_ui(&mut self, ctx: &mut AppCtx, egui: &egui::Context) {
        let Some(mut p) = self.templates.take() else { return };
        let kind = self.server.session.kind();
        let own = p.own.get_or_insert_with(|| {
            let store = SnippetStore::load(ctx.data_dir);
            let user = store.map(|s| s.user).unwrap_or_default();
            user.into_iter().filter(|s| s.applies_to(Some(kind))).map(|s| (tr("My templates").to_string(), s.name, s.sql)).collect()
        });
        let needle = p.filter.to_lowercase();
        let all = statement_templates(kind).iter().map(|t| (t.0, t.1, t.2)).chain(own.iter().map(|t| (&*t.0, &*t.1, &*t.2)));
        let shown: Vec<(&str, &str, &str)> =
            all.filter(|t| needle.is_empty() || format!("{} {}", t.0, t.1).to_lowercase().contains(&needle)).collect();
        let (up, down) =
            egui.input_mut(|i| (i.consume_key(egui::Modifiers::NONE, Key::ArrowUp), i.consume_key(egui::Modifiers::NONE, Key::ArrowDown)));
        p.selected = if down { p.selected + 1 } else { p.selected.saturating_sub(usize::from(up)) };
        p.selected = p.selected.min(shown.len().saturating_sub(1));
        let (mut insert, mut close, mut organize) = (false, false, false);
        egui::Modal::new(egui::Id::unique(self.id).with("templates")).show(egui, |ui| {
            ui.set_width(720.0);
            ui.heading(tr("Insert template"));
            let r = ui.add(egui::TextEdit::singleline(&mut p.filter).hint_text(tr("Search")).desired_width(f32::INFINITY));
            if ui.memory(|m| m.focused()).is_none() {
                r.request_focus();
            }
            ui.columns(2, |cols| {
                egui::ScrollArea::vertical().id_salt("list").auto_shrink([false, false]).max_height(340.0).show(&mut cols[0], |ui| {
                    let mut group = "";
                    for (i, t) in shown.iter().enumerate() {
                        if t.0 != group {
                            group = t.0;
                            ui.label(RichText::new(group).strong());
                        }
                        let r = ui.selectable_label(i == p.selected, t.1);
                        if i == p.selected && (up || down) {
                            r.scroll_to_me(None);
                        }
                        if r.clicked() {
                            p.selected = i;
                        }
                        insert |= r.double_clicked();
                    }
                });
                if let Some(t) = shown.get(p.selected) {
                    egui::ScrollArea::both().id_salt("preview").max_height(340.0).show(&mut cols[1], |ui| {
                        ui.add(egui::Label::new(RichText::new(t.2).monospace()).selectable(true));
                    });
                }
            });
            ui.separator();
            ui.horizontal(|ui| {
                insert |= ui.button(tr("Insert")).clicked() || ui.input(|i| i.key_pressed(Key::Enter));
                close = ui.button(tr("Cancel")).clicked() || ui.input(|i| i.key_pressed(Key::Escape));
                organize = ui.button(tr("Organize favorites and templates…")).clicked();
            });
        });
        let text = shown.get(p.selected).map(|t| expand(t.2, &Default::default()));
        if insert {
            if let Some(t) = text {
                self.editor.insert(&mut self.sql, &t);
                self.editor.focus(egui);
            }
        } else if organize {
            ctx.push(Action::OpenTab(Box::new(SnippetsTab::new(Some(self.server.id)))));
        } else if !close {
            self.templates = Some(p);
        }
    }
}
