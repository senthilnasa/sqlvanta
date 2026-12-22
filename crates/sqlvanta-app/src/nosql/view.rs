//! Documents as a table, a tree and JSON.

use std::sync::Arc;

use egui::RichText;
use sqlvanta_core::db::ResultSet;
use sqlvanta_core::io::export::{export_result, ExportFormat, ExportOptions};
use sqlvanta_core::mongo::{data, json};
use sqlvanta_core::mongo::{Bson, Document};

use crate::tabs::AppCtx;
use crate::theme;
use crate::widgets::chart::{ChartView, Source};
use crate::widgets::grid::{self, GridAction, GridEdits, GridOptions, GridState};
use crate::widgets::highlight::{self, Marks};

#[derive(Default, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    #[default]
    Table,
    Tree,
    Json,
    Chart,
}

impl Mode {
    pub const ALL: [Mode; 4] = [Mode::Table, Mode::Tree, Mode::Json, Mode::Chart];

    fn label(self) -> &'static str {
        match self {
            Mode::Table => "Table",
            Mode::Tree => "Tree",
            Mode::Json => "JSON",
            Mode::Chart => "Chart",
        }
    }
}

/// The tree shows at most this many documents.
const TREE_LIMIT: usize = 500;

#[derive(Default)]
pub struct DocsView {
    pub mode: Mode,
    pub documents: Arc<Vec<Document>>,
    table: Option<Arc<ResultSet>>,
    text: String,
    grid: GridState,
    chart: ChartView,
    /// Document picked in the tree or JSON view.
    picked: Option<usize>,
}

/// What the person did with a document.
pub enum DocAction {
    Edit(usize),
}

impl DocsView {
    pub fn set(&mut self, documents: Vec<Document>) {
        self.documents = Arc::new(documents);
        self.table = None;
        self.text.clear();
        self.picked = None;
        self.grid = GridState::for_documents();
    }

    /// Indexes of the selected documents.
    pub fn selected(&self) -> Vec<usize> {
        let n = self.documents.len();
        match self.mode {
            Mode::Table if !self.grid.selected_rows.is_empty() => self.grid.selected_rows.iter().copied().filter(|r| *r < n).collect(),
            Mode::Table => self.grid.selected.map(|s| s.0).filter(|r| *r < n).into_iter().collect(),
            _ => self.picked.filter(|r| *r < n).into_iter().collect(),
        }
    }

    pub fn switch(&mut self, ui: &mut egui::Ui) {
        for m in Mode::ALL {
            ui.selectable_value(&mut self.mode, m, m.label());
        }
    }

    pub fn next_mode(&mut self) {
        let i = Mode::ALL.iter().position(|m| *m == self.mode).unwrap_or(0);
        self.mode = Mode::ALL[(i + 1) % Mode::ALL.len()];
    }

    fn result(&mut self) -> Arc<ResultSet> {
        self.table.get_or_insert_with(|| Arc::new(data::table(&self.documents))).clone()
    }

    /// Save the documents to a JSON, JSON Lines or CSV file.
    pub fn export(&mut self, ctx: &mut AppCtx, name: &str) {
        let dialog = rfd::FileDialog::new()
            .add_filter("JSON", &["json"])
            .add_filter("JSON Lines", &["jsonl"])
            .add_filter("CSV", &["csv"])
            .set_file_name(format!("{name}.json"));
        let Some(path) = dialog.save_file() else { return };
        let extension = path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
        let out = match extension.as_str() {
            "csv" => {
                let mut buf = Vec::new();
                let options = ExportOptions { format: ExportFormat::Csv, ..Default::default() };
                export_result(&self.result(), &options, &mut buf).map(|_| buf).map_err(|e| e.to_string())
            }
            "jsonl" => Ok(self.documents.iter().map(|d| json::compact_document(d) + "\n").collect::<String>().into_bytes()),
            _ => {
                let all: Vec<String> = self.documents.iter().map(json::pretty_document).collect();
                Ok(format!("[\n{}\n]\n", all.join(",\n")).into_bytes())
            }
        };
        match out.and_then(|b| std::fs::write(&path, b).map_err(|e| e.to_string())) {
            Ok(()) => ctx.toasts.success(format!("Exported {} documents to {}", self.documents.len(), path.display())),
            Err(e) => ctx.toasts.error(format!("Cannot export: {e}")),
        }
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, id: egui::Id, ctx: &mut AppCtx) -> Option<DocAction> {
        if self.documents.is_empty() {
            ui.label(RichText::new("No documents.").color(theme::muted(ui)));
            return None;
        }
        let font = ctx.settings.font_size;
        match self.mode {
            Mode::Table => self.table_ui(ui, id, font),
            Mode::Tree => self.tree_ui(ui, id),
            Mode::Json => {
                self.json_ui(ui, id, ctx);
                None
            }
            Mode::Chart => {
                let rs = self.result();
                let source = Source { rs: &rs, order: (Vec::new(), Vec::new()), notes: Vec::new() };
                match self.chart.ui(ui, id.with("chart"), source, || None) {
                    Some(Ok(m)) => ctx.toasts.success(m),
                    Some(Err(e)) => ctx.toasts.error(e),
                    None => {}
                }
                None
            }
        }
    }

    fn table_ui(&mut self, ui: &mut egui::Ui, id: egui::Id, font: f32) -> Option<DocAction> {
        let rs = self.result();
        self.grid.document_mode = true;
        let filtered = !self.grid.client_filters.is_empty();
        let opts = GridOptions { editable: &[], font_size: font, server_sort: None, filtered, table: None, session: None, width_keys: &[] };
        let mut edits = GridEdits::default();
        let inside = ui.available_rect_before_wrap();
        let r = grid::result_grid(ui, id.with("grid"), &rs, &mut self.grid, &mut edits, &opts);
        grid::overlays(ui, &rs, &mut self.grid, &mut edits, &opts);
        if let Some((c, _)) = r.sort_clicked {
            self.grid.client_sort = match self.grid.client_sort.first() {
                Some((k, false)) if *k == c => vec![(c, true)],
                Some((k, true)) if *k == c => Vec::new(),
                _ => vec![(c, false)],
            };
        }
        match r.action {
            Some(GridAction::Unsort) => self.grid.client_sort.clear(),
            Some(GridAction::Filter(f)) => self.grid.client_filters.push(f),
            Some(GridAction::ResetFilter) => self.grid.client_filters.clear(),
            Some(GridAction::Export | GridAction::CopyDialog { .. }) => {
                ui.ctx().copy_text(grid::rows_to_tsv(&rs, self.grid.order(), true));
            }
            _ => {}
        }
        // A double click on a row opens its document.
        let double = ui.input(|i| {
            i.pointer.button_double_clicked(egui::PointerButton::Primary) && i.pointer.interact_pos().is_some_and(|p| inside.contains(p))
        });
        self.grid.selected.filter(|_| double).map(|s| DocAction::Edit(s.0))
    }

    fn tree_ui(&mut self, ui: &mut egui::Ui, id: egui::Id) -> Option<DocAction> {
        let mut action = None;
        let documents = self.documents.clone();
        egui::ScrollArea::both().id_salt(id.with("tree")).auto_shrink([false, false]).show(ui, |ui| {
            for (i, d) in documents.iter().enumerate().take(TREE_LIMIT) {
                let key = d.get("_id").map(shown_value).unwrap_or_default();
                let head = format!("{}  {}", i + 1, key);
                let picked = self.picked == Some(i);
                let text = if picked { RichText::new(head).strong().color(theme::ACCENT) } else { RichText::new(head) };
                let r = egui::CollapsingHeader::new(text).id_salt(id.with(i)).show(ui, |ui| {
                    for (k, v) in d {
                        node(ui, id.with((i, k)), k, v);
                    }
                });
                if r.header_response.clicked() {
                    self.picked = Some(i);
                }
                if r.header_response.double_clicked() {
                    action = Some(DocAction::Edit(i));
                }
                r.header_response.context_menu(|ui| {
                    self.picked = Some(i);
                    if ui.button("Edit document…").clicked() {
                        action = Some(DocAction::Edit(i));
                        ui.close();
                    }
                    if ui.button("Copy as JSON").clicked() {
                        ui.ctx().copy_text(json::pretty_document(d));
                        ui.close();
                    }
                });
            }
            if documents.len() > TREE_LIMIT {
                ui.label(RichText::new(format!("Only the first {TREE_LIMIT} documents are in the tree.")).color(theme::muted(ui)));
            }
        });
        action
    }

    fn json_ui(&mut self, ui: &mut egui::Ui, id: egui::Id, ctx: &AppCtx) {
        if self.text.is_empty() {
            self.text = self.documents.iter().map(json::pretty_document).collect::<Vec<_>>().join("\n");
        }
        let colors = theme::syntax(ctx.dark);
        let font = theme::font(theme::Area::Editor, ctx.settings.font_size);
        let mut layouter = |ui: &egui::Ui, buf: &dyn egui::TextBuffer, _: f32| {
            let marks = Marks { script: true, ..Default::default() };
            let job = highlight::layout_marked(buf.as_str(), font.clone(), &colors, &marks);
            ui.fonts_mut(|f| f.layout_job(job))
        };
        egui::ScrollArea::both().id_salt(id.with("json")).auto_shrink([false, false]).show(ui, |ui| {
            let mut shown = self.text.as_str();
            ui.add(egui::TextEdit::multiline(&mut shown).desired_width(f32::INFINITY).layouter(&mut layouter));
        });
    }
}

/// A value as the tree shows it: ids in the short shell form.
fn shown_value(v: &Bson) -> String {
    match v {
        Bson::ObjectId(id) => format!("ObjectId(\"{}\")", id.to_hex()),
        other => json::compact(other),
    }
}

/// One value of the tree; objects and arrays open.
fn node(ui: &mut egui::Ui, id: egui::Id, name: &str, value: &Bson) {
    let open = |ui: &mut egui::Ui, summary: String, children: &mut dyn FnMut(&mut egui::Ui)| {
        egui::CollapsingHeader::new(format!("{name}  {summary}")).id_salt(id).show(ui, |ui| children(ui));
    };
    match value {
        Bson::Document(d) => open(ui, format!("{{{}}}", d.len()), &mut |ui| {
            for (k, v) in d {
                node(ui, id.with(k), k, v);
            }
        }),
        Bson::Array(a) => open(ui, format!("[{}]", a.len()), &mut |ui| {
            for (i, v) in a.iter().enumerate().take(TREE_LIMIT) {
                node(ui, id.with(i), &i.to_string(), v);
            }
        }),
        other => {
            ui.horizontal(|ui| {
                ui.label(RichText::new(format!("{name}:")).strong());
                let text = json::compact(other);
                let shown: String = shown_value(other).chars().take(400).collect();
                let r = ui.add(egui::Label::new(RichText::new(shown).monospace()).sense(egui::Sense::click()));
                r.on_hover_text(data::type_name(other)).context_menu(|ui| {
                    if ui.button("Copy value").clicked() {
                        ui.ctx().copy_text(text.clone());
                        ui.close();
                    }
                });
            });
        }
    }
}
