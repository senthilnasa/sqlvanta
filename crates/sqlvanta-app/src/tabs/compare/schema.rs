//! Schema synchronisation: colour-coded side-by-side trees of both databases,
//! the two definitions of the selected object and the script.

use crate::i18n::tr;
use std::collections::HashSet;
use std::sync::Arc;

use egui::{Color32, RichText};
use sqlvanta_core::compare::schema::{ApplyReport, SyncOptions};
use sqlvanta_core::compare::{compare_databases, like_match, DiffItem, DiffKind, DiffStatus, SchemaCompareOptions, SchemaDiff};
use sqlvanta_core::db::CancelToken;
use sqlvanta_core::engine::Dialect;
use uuid::Uuid;

use super::{confirm, save_text, Ends};
use crate::runtime::{self, Task};
use crate::tabs::{Action, AppCtx};
use crate::theme;

#[derive(Clone, Copy, Default, PartialEq)]
enum Bottom {
    #[default]
    Definitions,
    Script,
}

/// Which groups are hidden (and therefore left out of the script).
#[derive(Clone, Copy, Default)]
pub struct Hidden {
    identical: bool,
    different: bool,
    only_source: bool,
    only_target: bool,
}

impl Hidden {
    fn hides(&self, s: DiffStatus) -> bool {
        match s {
            DiffStatus::Same => self.identical,
            DiffStatus::Different => self.different,
            DiffStatus::OnlyInSource => self.only_source,
            DiffStatus::OnlyInTarget => self.only_target,
        }
    }
}

pub struct SchemaPane {
    opts: SchemaCompareOptions,
    hidden: Hidden,
    filter: String,
    disable_fk: bool,
    include_drops: bool,
    task: Task<Result<SchemaDiff, String>>,
    /// The result with the server and database it would be applied to.
    diff: Option<Arc<SchemaDiff>>,
    target: (Uuid, String),
    error: Option<String>,
    /// Objects the user unticked; kept over a new comparison.
    unchecked: HashSet<(&'static str, String)>,
    selected: Option<usize>,
    open: HashSet<usize>,
    bottom: Bottom,
    apply: Task<Result<ApplyReport, String>>,
    report: Option<Result<ApplyReport, String>>,
    ask: bool,
    refresh: Option<(Uuid, String)>,
}

impl Default for SchemaPane {
    fn default() -> Self {
        Self {
            opts: Default::default(),
            hidden: Default::default(),
            filter: String::new(),
            disable_fk: true,
            include_drops: false,
            task: Task::idle(),
            diff: None,
            target: Default::default(),
            error: None,
            unchecked: HashSet::new(),
            selected: None,
            open: HashSet::new(),
            bottom: Default::default(),
            apply: Task::idle(),
            report: None,
            ask: false,
            refresh: None,
        }
    }
}

fn key(it: &DiffItem) -> (&'static str, String) {
    (it.kind.keyword(), it.name.clone())
}

/// Shown in the tree: not hidden and matching the name filter.
pub fn visible(it: &DiffItem, hidden: &Hidden, filter: &str) -> bool {
    !hidden.hides(it.status) && (filter.is_empty() || like_match(filter, &it.name))
}

/// Whether the item can take part in the script.
pub fn selectable(it: &DiffItem, include_drops: bool) -> bool {
    it.status != DiffStatus::Same && !it.sql(include_drops).is_empty() && (include_drops || !it.destructive)
}

/// Indices of the items that go into the script: ticked, visible and possible.
pub fn chosen(diff: &SchemaDiff, unchecked: &HashSet<(&'static str, String)>, hidden: &Hidden, filter: &str, drops: bool) -> Vec<usize> {
    (0..diff.items.len())
        .filter(|&i| {
            let it = &diff.items[i];
            selectable(it, drops) && visible(it, hidden, filter) && !unchecked.contains(&key(it))
        })
        .collect()
}

fn colour(status: DiffStatus, dark: bool) -> Option<Color32> {
    let c = |d: (u8, u8, u8), l: (u8, u8, u8)| {
        let (r, g, b) = if dark { d } else { l };
        Some(Color32::from_rgb(r, g, b))
    };
    match status {
        DiffStatus::Different => c((0x6c, 0xa8, 0xff), (0x1d, 0x4e, 0xd8)),
        DiffStatus::OnlyInSource => c((0x55, 0xd0, 0x8a), (0x0f, 0x7a, 0x45)),
        DiffStatus::OnlyInTarget => c((0xff, 0x9d, 0x5c), (0xb4, 0x45, 0x09)),
        DiffStatus::Same => None,
    }
}

/// One cell of a tree: the name in the status colour, or a grey dash.
fn cell(ui: &mut egui::Ui, width: f32, indent: f32, text: Option<&str>, status: DiffStatus, selected: bool, dark: bool) -> bool {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, ui.spacing().interact_size.y), egui::Sense::click());
    if selected {
        ui.painter().rect_filled(rect, 2.0, ui.visuals().selection.bg_fill);
    } else if response.hovered() {
        ui.painter().rect_filled(rect, 2.0, ui.visuals().widgets.hovered.weak_bg_fill);
    }
    let fg = match (text, selected) {
        (_, true) => ui.visuals().selection.stroke.color,
        (None, _) => theme::muted(ui),
        (Some(_), _) => colour(status, dark).unwrap_or_else(|| ui.visuals().text_color()),
    };
    let font = egui::TextStyle::Body.resolve(ui.style());
    let painter = ui.painter_at(rect);
    painter.text(rect.left_center() + egui::vec2(indent + 4.0, 0.0), egui::Align2::LEFT_CENTER, text.unwrap_or("-"), font, fg);
    response.clicked()
}

impl SchemaPane {
    pub fn busy(&mut self) -> bool {
        self.task.working() || self.apply.working()
    }

    pub fn running(&self) -> bool {
        self.apply.is_running()
    }

    pub fn take_refresh(&mut self) -> Option<(Uuid, String)> {
        self.refresh.take()
    }

    fn compare(&mut self, egui_ctx: &egui::Context, ctx: &AppCtx, ends: &Ends) {
        let Some((s, t)) = ends.sessions(ctx) else {
            self.error = Some(tr("Both servers must be connected").into());
            return;
        };
        let (sdb, tdb, opts) = (ends.source.db.clone(), ends.target.db.clone(), self.opts);
        self.target = (ends.target.server, tdb.clone());
        self.error = None;
        self.diff = None;
        self.selected = None;
        self.open.clear();
        self.report = None;
        self.task = runtime::spawn(egui_ctx, async move { compare_databases(&s, &sdb, &t, &tdb, &opts).await.map_err(|e| e.to_string()) });
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx, ends: &mut Ends, autorun: bool) {
        let egui_ctx = ui.ctx().clone();
        if let Some(r) = self.task.take() {
            match r {
                Ok(d) => self.diff = Some(Arc::new(d)),
                Err(e) => self.error = Some(e),
            }
        }
        if let Some(r) = self.apply.take() {
            self.report = Some(r);
            self.refresh = Some(self.target.clone());
        }
        if ends.ui(ui, ctx, |s| s.session.capabilities().schema_compare) {
            self.diff = None;
        }
        let Some(dialect) = ctx.server(ends.source.server).map(|s| s.session.dialect()) else {
            ui.add_space(12.0);
            ui.label(RichText::new(tr("Choose a source connection.")).color(theme::muted(ui)));
            return;
        };
        self.options_ui(ui, dialect);
        ui.horizontal(|ui| {
            let ok = ends.ready() && !self.task.is_running() && !self.apply.is_running();
            if ui.add_enabled(ok, egui::Button::new(tr("⬌ Compare"))).clicked() || (autorun && ends.ready()) {
                self.compare(&egui_ctx, ctx, ends);
            }
            if self.task.is_running() {
                ui.spinner();
            }
        });
        if let Some(e) = &self.error {
            ui.colored_label(theme::danger(), e);
        }
        let Some(diff) = self.diff.clone() else { return };
        let dark = ctx.dark;
        let c = diff.counts();
        ui.horizontal_wrapped(|ui| {
            for (status, label) in [
                (DiffStatus::Different, tr!("{different} different", different = c.different)),
                (DiffStatus::OnlyInSource, tr!("{only_in_source} only in source (to be created)", only_in_source = c.only_in_source)),
                (DiffStatus::OnlyInTarget, tr!("{only_in_target} only in target (to be dropped)", only_in_target = c.only_in_target)),
                (DiffStatus::Same, tr!("{same} identical", same = c.same)),
            ] {
                let fg = colour(status, dark).unwrap_or_else(|| ui.visuals().text_color());
                ui.label(RichText::new(label).color(fg));
                ui.add_space(8.0);
            }
        });
        if !diff.warnings.is_empty() {
            egui::ScrollArea::vertical().id_salt("schema_warnings").max_height(54.0).show(ui, |ui| {
                for w in &diff.warnings {
                    ui.label(RichText::new(w).color(theme::warning()));
                }
            });
        }
        if diff.is_identical() {
            ui.label(RichText::new(tr("The schemas are identical.")).color(theme::success()));
        }

        // The splitter: the definitions and script below, the trees above.
        egui::Panel::bottom(egui::Id::unique("schema_bottom")).resizable(true).default_size(230.0).min_size(90.0).show(ui, |ui| {
            self.bottom_ui(ui, ctx, ends, &diff);
        });
        egui::CentralPanel::default().show(ui, |ui| self.tree_ui(ui, ends, &diff, dark));

        if self.ask {
            let sel = chosen(&diff, &self.unchecked, &self.hidden, &self.filter, self.include_drops);
            let lossy = sel.iter().filter(|&&i| !diff.data_loss(i, self.include_drops).is_empty()).count();
            let mut text = trn!("{count} object change will be executed on database '{db}' of {name}.{else} This cannot be undone.", "{count} object changes will be executed on database '{db}' of {name}.{else} This cannot be undone.", sel.len(), count = sel.len(), db = ends.target.db, name = ends.name(ctx, &ends.target), else = if self.include_drops { tr(" DROP statements are included.") } else { "" });
            if lossy > 0 {
                text.push_str(&tr!(" {lossy} of them can lose data (marked ⚠).", lossy = lossy));
            }
            let commits = commits_each(ctx, ends);
            if commits {
                text.push_str(tr(" Oracle commits each statement: if one fails, the ones before it are not rolled back."));
            }
            match confirm(&egui_ctx, "schema_apply", tr("Apply schema changes?"), &text, tr("Apply")) {
                Some(true) => {
                    self.ask = false;
                    if let Some((_, t)) = ends.sessions(ctx) {
                        let opts =
                            SyncOptions { include_drops: self.include_drops, stop_on_error: true, disable_fk_checks: self.disable_fk };
                        let diff = diff.clone();
                        self.report = None;
                        self.apply = runtime::spawn(&egui_ctx, async move {
                            diff.apply_to(&t, Some(&sel), opts, &CancelToken::new()).await.map_err(|e| e.to_string())
                        });
                    }
                }
                Some(false) => self.ask = false,
                None => {}
            }
        }
    }

    fn options_ui(&mut self, ui: &mut egui::Ui, dialect: Dialect) {
        let o = &mut self.opts;
        let mysql = dialect == Dialect::MySql;
        ui.horizontal_wrapped(|ui| {
            ui.label(tr("Compare:"));
            let tables = match dialect {
                Dialect::Postgres => tr("Tables, types, sequences"),
                Dialect::Oracle => tr("Tables, types, sequences, synonyms"),
                Dialect::SqlServer => tr("Tables, sequences"),
                _ => tr("Tables"),
            };
            ui.checkbox(&mut o.tables, tables);
            ui.checkbox(&mut o.views, tr("Views"));
            if dialect != Dialect::Sqlite {
                ui.checkbox(&mut o.routines, tr("Routines"));
            }
            ui.checkbox(&mut o.triggers, tr("Triggers"));
            if mysql {
                ui.checkbox(&mut o.events, tr("Events"));
            }
            if ui.small_button(tr("Only tables")).clicked() {
                (o.tables, o.views, o.routines, o.triggers, o.events) = (true, false, false, false, false);
            }
            if ui.small_button(tr("All objects")).clicked() {
                (o.tables, o.views, o.routines, o.triggers, o.events) = (true, true, true, true, true);
            }
        });
        ui.horizontal_wrapped(|ui| {
            ui.label(tr("Hide and ignore:"));
            let h = &mut self.hidden;
            ui.checkbox(&mut h.identical, tr("Identical"));
            ui.checkbox(&mut h.different, tr("Different"));
            ui.checkbox(&mut h.only_source, tr("To be created in target"));
            ui.checkbox(&mut h.only_target, tr("To be dropped in target"));
            ui.end_row();
            ui.label(tr("Filter"));
            ui.add(egui::TextEdit::singleline(&mut self.filter).hint_text(tr("name, % and _; \\ escapes")).desired_width(170.0));
        });
        ui.horizontal_wrapped(|ui| {
            ui.label(tr("Ignore:"));
            if mysql {
                ui.checkbox(&mut o.ignore_definer, "DEFINER");
                ui.checkbox(&mut o.ignore_charset, tr("Charset / collation"));
            } else if dialect != Dialect::Sqlite {
                ui.checkbox(&mut o.ignore_charset, tr("Collation"));
            }
            ui.checkbox(&mut o.ignore_comments, tr("Comments"));
            if mysql {
                ui.checkbox(&mut o.ignore_auto_increment, "AUTO_INCREMENT");
                ui.checkbox(&mut o.ignore_row_format, "ROW_FORMAT");
            }
            ui.separator();
            if mysql {
                ui.checkbox(&mut self.disable_fk, tr("Set FOREIGN_KEY_CHECKS=0 for target"));
            }
            ui.checkbox(&mut self.include_drops, tr("Include DROPs"))
                .on_hover_text(tr("Also remove what exists only in the target: objects, columns, indexes, foreign keys and checks. \
                 Off: nothing is ever removed."));
        });
    }

    fn tree_ui(&mut self, ui: &mut egui::Ui, ends: &Ends, diff: &SchemaDiff, dark: bool) {
        let shown: Vec<usize> = (0..diff.items.len()).filter(|&i| visible(&diff.items[i], &self.hidden, &self.filter)).collect();
        ui.horizontal(|ui| {
            if ui.small_button(tr("Select all")).clicked() {
                for &i in &shown {
                    self.unchecked.remove(&key(&diff.items[i]));
                }
            }
            if ui.small_button(tr("Deselect all")).clicked() {
                self.unchecked.extend(shown.iter().map(|&i| key(&diff.items[i])));
            }
            if ui.small_button(tr("Invert selection")).clicked() {
                for &i in &shown {
                    let k = key(&diff.items[i]);
                    if !self.unchecked.remove(&k) {
                        self.unchecked.insert(k);
                    }
                }
            }
            if shown.is_empty() {
                ui.label(RichText::new(tr("Nothing to show.")).color(theme::muted(ui)));
            }
        });
        const LEAD: f32 = 52.0;
        let width = ((ui.available_width() - LEAD - 24.0) / 2.0).max(120.0);
        ui.horizontal(|ui| {
            ui.add_space(LEAD);
            for (label, db) in [(tr("Source"), &ends.source.db), (tr("Target"), &ends.target.db)] {
                cell(ui, width, 0.0, Some(&format!("{label}: {db}")), DiffStatus::Same, false, dark);
            }
        });
        ui.separator();
        egui::ScrollArea::vertical().id_salt("schema_tree").auto_shrink([false, false]).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 1.0;
            let mut kind: Option<DiffKind> = None;
            let mut ordered = shown.clone();
            ordered.sort_by_key(|&i| (diff.items[i].kind.keyword() != "TABLE", diff.items[i].kind.keyword(), diff.items[i].name.clone()));
            for i in ordered {
                let it = &diff.items[i];
                if kind != Some(it.kind) {
                    kind = Some(it.kind);
                    ui.label(RichText::new(crate::i18n::tr_or(it.kind.plural())).strong());
                }
                let open = self.open.contains(&i);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    let can = selectable(it, self.include_drops);
                    let k = key(it);
                    let mut on = can && !self.unchecked.contains(&k);
                    if ui.add_enabled(can, egui::Checkbox::without_text(&mut on)).changed() {
                        if on {
                            self.unchecked.remove(&k);
                        } else {
                            self.unchecked.insert(k);
                        }
                    }
                    let expand = !it.children.is_empty();
                    let sign = if !expand {
                        " "
                    } else if open {
                        "-"
                    } else {
                        "+"
                    };
                    if ui.add_enabled(expand, egui::Button::new(sign).min_size(egui::vec2(20.0, 0.0)).frame(false)).clicked() {
                        if open {
                            self.open.remove(&i);
                        } else {
                            self.open.insert(i);
                        }
                    }
                    let selected = self.selected == Some(i);
                    let loss = diff.data_loss(i, self.include_drops);
                    let in_source = (it.status != DiffStatus::OnlyInTarget).then_some(it.name.as_str());
                    let in_target = (it.status != DiffStatus::OnlyInSource).then_some(it.name.as_str());
                    ui.add_space((LEAD - 4.0 - ui.min_rect().width()).max(0.0));
                    let a = cell(ui, width, 8.0, in_source, it.status, selected, dark);
                    let flagged = (!loss.is_empty()).then(|| tr!("{name}  ⚠ data loss", name = it.name));
                    let b = cell(ui, width, 8.0, flagged.as_deref().or(in_target), it.status, selected, dark);
                    if a || b {
                        self.selected = Some(i);
                        self.bottom = Bottom::Definitions;
                    }
                });
                if !open {
                    continue;
                }
                for child in &it.children {
                    if self.hidden.identical && child.status == DiffStatus::Same {
                        continue;
                    }
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        ui.add_space(LEAD);
                        let label = format!("{}: {}", child.kind, child.name);
                        for side in [&child.source, &child.target] {
                            let text =
                                side.as_ref()
                                    .map(|d| if child.status == DiffStatus::Same { label.clone() } else { format!("{label}  {d}") });
                            if cell(ui, width, 28.0, text.as_deref(), child.status, false, dark) {
                                self.selected = Some(i);
                            }
                        }
                    });
                }
            }
        });
    }

    fn bottom_ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx, ends: &Ends, diff: &SchemaDiff) {
        let sel = chosen(diff, &self.unchecked, &self.hidden, &self.filter, self.include_drops);
        let script = diff.sync_script_for(Some(&sel), self.include_drops);
        ui.horizontal_wrapped(|ui| {
            ui.selectable_value(&mut self.bottom, Bottom::Definitions, tr("Definitions"));
            ui.selectable_value(&mut self.bottom, Bottom::Script, tr("Sync script"));
            ui.separator();
            if ui.button(tr("Copy script")).clicked() {
                ui.ctx().copy_text(script.clone());
            }
            if ui.button(tr("Save script…")).clicked() {
                save_text(ctx, "schema_sync.sql", &script);
            }
            if ui.button(tr("Open in query tab")).clicked() {
                ctx.push(Action::OpenQuery { server: ends.target.server, database: Some(ends.target.db.clone()), sql: script.clone() });
            }
            let ro = ends.read_only(ctx, &ends.target);
            let busy = self.apply.is_running();
            let button = egui::Button::new(RichText::new(tr!("Execute {count} selected…", count = sel.len())).color(theme::danger()));
            if ui.add_enabled(!sel.is_empty() && !ro && !busy, button).clicked() {
                self.ask = true;
            }
            if ro {
                ui.label(RichText::new(tr("The target connection is read-only")).color(theme::warning()));
            }
            if busy {
                ui.spinner();
            }
        });
        match &self.report {
            Some(Ok(r)) => {
                let colour = if r.failures.is_empty() { theme::success() } else { theme::warning() };
                let text = if r.rolled_back {
                    tr("A statement failed, so the whole transaction was rolled back: the target is unchanged.").to_string()
                } else {
                    tr!(
                        "Applied {objects} objects, {statements} statements, {failed} failed. Compare again to see the result.",
                        objects = r.items_applied,
                        statements = r.statements_executed,
                        failed = r.failures.len()
                    )
                };
                ui.colored_label(colour, text);
                for f in &r.failures {
                    ui.colored_label(theme::danger(), format!("{} — {}", f.sql, f.error));
                }
                if !r.failures.is_empty() && commits_each(ctx, ends) {
                    let note = tr("Nothing was rolled back: Oracle commits each statement, so what ran before stays applied.");
                    ui.colored_label(theme::warning(), note);
                }
            }
            Some(Err(e)) => {
                ui.colored_label(theme::danger(), e);
            }
            None => {}
        }
        let code = |ui: &mut egui::Ui, id: &str, text: &str| {
            egui::ScrollArea::both().id_salt(id).auto_shrink([false, false]).show(ui, |ui| {
                ui.add(egui::TextEdit::multiline(&mut &*text).code_editor().desired_width(f32::INFINITY).frame(egui::Frame::NONE));
            });
        };
        match self.bottom {
            Bottom::Script => code(ui, "schema_script", &script),
            Bottom::Definitions => match self.selected.and_then(|i| diff.items.get(i)) {
                None => {
                    ui.label(RichText::new(tr("Click an object to see both definitions side by side.")).color(theme::muted(ui)));
                }
                Some(it) => {
                    ui.columns(2, |cols| {
                        for (n, (title, sql)) in
                            [(tr("Source (new definition)"), &it.source_sql), (tr("Target (old definition)"), &it.target_sql)]
                                .into_iter()
                                .enumerate()
                        {
                            cols[n].label(RichText::new(format!("{title}: {} {}", it.kind.keyword(), it.name)).strong());
                            code(&mut cols[n], title, sql.as_deref().unwrap_or(tr("(does not exist)")));
                        }
                    });
                }
            },
        }
    }
}

/// Whether the target keeps what ran before a failing statement.
fn commits_each(ctx: &AppCtx, ends: &Ends) -> bool {
    ctx.server(ends.target.server).is_some_and(|s| s.session.dialect() == Dialect::Oracle)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(name: &str, status: DiffStatus) -> DiffItem {
        let sql = if status == DiffStatus::Same { vec![] } else { vec![format!("-- {name}")] };
        let destructive = status == DiffStatus::OnlyInTarget;
        DiffItem {
            kind: DiffKind::Table,
            name: name.into(),
            status,
            statements: if destructive { vec![] } else { sql.clone() },
            with_drops: sql,
            destructive,
            summary: String::new(),
            source_sql: None,
            target_sql: None,
            children: Vec::new(),
        }
    }

    #[test]
    fn choice_respects_drops_hidden_groups_filter_and_unticked() {
        let diff = SchemaDiff {
            items: vec![
                item("new_a", DiffStatus::OnlyInSource),
                item("same", DiffStatus::Same),
                item("old", DiffStatus::OnlyInTarget),
                item("chg", DiffStatus::Different),
            ],
            ..Default::default()
        };
        let none = HashSet::new();
        let all = Hidden::default();
        assert_eq!(chosen(&diff, &none, &all, "", false), [0, 3]);
        assert_eq!(chosen(&diff, &none, &all, "", true), [0, 2, 3]);
        assert_eq!(chosen(&diff, &none, &Hidden { different: true, ..all }, "", true), [0, 2]);
        assert_eq!(chosen(&diff, &none, &Hidden { only_target: true, only_source: true, ..all }, "", true), [3]);
        assert_eq!(chosen(&diff, &none, &all, "new\\_%", true), [0]);
        let unticked = HashSet::from([("TABLE", "chg".to_string())]);
        assert_eq!(chosen(&diff, &unticked, &all, "", false), [0]);
    }
}
