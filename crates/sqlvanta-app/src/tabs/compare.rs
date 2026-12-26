//! Schema synchronisation, data synchronisation and visual data compare.

mod data;
mod schema;
mod visual;

use crate::i18n::tr;
use std::collections::HashMap;
use std::sync::Arc;

use egui::{Color32, RichText};
use sqlvanta_core::engine::Session;
use uuid::Uuid;

use super::backup::is_system_schema;
use super::{Action, AppCtx, ServerHandle, TabView};
use crate::runtime::{self, Task};
use crate::theme;

/// Which of the three tools the tab shows.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Schema,
    Data,
    Visual,
}

impl Mode {
    fn title(self) -> &'static str {
        match self {
            Mode::Schema => tr("Schema Sync"),
            Mode::Data => tr("Data Sync"),
            Mode::Visual => tr("Visual Data Compare"),
        }
    }
}

#[derive(Clone, Default, PartialEq)]
struct Endpoint {
    server: Uuid,
    db: String,
}

type DbList = Task<Result<Vec<String>, String>>;

/// The source and target pickers.
struct Ends {
    source: Endpoint,
    target: Endpoint,
    dbs: HashMap<Uuid, Vec<String>>,
    loading: Vec<(Uuid, DbList)>,
    error: Option<String>,
}

/// A small square in the connection's colour, if it has one.
fn swatch(ui: &mut egui::Ui, colour: Option<[u8; 3]>) {
    if let Some([r, g, b]) = colour {
        let (rect, _) = ui.allocate_exact_size(egui::vec2(12.0, 12.0), egui::Sense::hover());
        ui.painter().rect_filled(rect, 2.0, Color32::from_rgb(r, g, b));
    }
}

impl Ends {
    fn new(server: Uuid, db: &str) -> Self {
        Self {
            source: Endpoint { server, db: db.to_string() },
            target: Endpoint { server, db: String::new() },
            dbs: HashMap::new(),
            loading: Vec::new(),
            error: None,
        }
    }

    /// Start and collect the database lists of both servers.
    fn update(&mut self, egui_ctx: &egui::Context, ctx: &AppCtx) {
        for id in [self.source.server, self.target.server] {
            if self.dbs.contains_key(&id) || self.loading.iter().any(|(i, _)| *i == id) {
                continue;
            }
            let Some(h) = ctx.server(id) else { continue };
            let sess = h.session.clone();
            let task = runtime::spawn(egui_ctx, async move {
                let mut c = sess.conn().await.map_err(|e| e.to_string())?;
                let list = c.list_databases().await.map_err(|e| e.to_string())?;
                Ok(list
                    .into_iter()
                    .map(|d| d.name)
                    .filter(|n| !is_system_schema(n) && n != "pg_catalog" && !sqlvanta_core::db::meta::is_oracle_system(n))
                    .collect())
            });
            self.loading.push((id, task));
        }
        let mut done = Vec::new();
        for (id, t) in &mut self.loading {
            if let Some(r) = t.take() {
                done.push((*id, r));
            }
        }
        self.loading.retain(|(_, t)| t.is_running());
        for (id, r) in done {
            let list = r.unwrap_or_else(|e| {
                self.error = Some(e);
                Vec::new()
            });
            self.dbs.insert(id, list);
        }
    }

    /// Draw the pickers. `allow` limits the source connections; the target
    /// must be the same kind of server. Returns true when a choice changed.
    fn ui(&mut self, ui: &mut egui::Ui, ctx: &AppCtx, allow: impl Fn(&ServerHandle) -> bool) -> bool {
        let mut servers: Vec<&ServerHandle> = ctx.servers.values().filter(|s| s.session.kind().is_sql() && allow(s)).collect();
        servers.sort_by(|a, b| a.name.cmp(&b.name));
        let before = (self.source.clone(), self.target.clone());
        let dbs = &self.dbs;
        let pick = |ui: &mut egui::Ui, salt: &str, label: &str, ep: &mut Endpoint, list: &[&ServerHandle]| {
            ui.label(RichText::new(label).strong());
            let current = list.iter().find(|s| s.id == ep.server);
            swatch(ui, current.and_then(|s| s.color));
            let name = current.map_or(tr("(choose connection)"), |s| s.name.as_str());
            egui::ComboBox::from_id_salt((salt, "srv")).selected_text(name).width(150.0).show_ui(ui, |ui| {
                for s in list {
                    ui.horizontal(|ui| {
                        swatch(ui, s.color);
                        if ui.selectable_label(ep.server == s.id, &s.name).clicked() && ep.server != s.id {
                            ep.server = s.id;
                            ep.db.clear();
                        }
                    });
                }
            });
            let text = if ep.db.is_empty() { tr("Choose database…") } else { ep.db.as_str() };
            egui::ComboBox::from_id_salt((salt, "db")).selected_text(text).width(160.0).show_ui(ui, |ui| {
                for d in dbs.get(&ep.server).map(Vec::as_slice).unwrap_or(&[]) {
                    ui.selectable_value(&mut ep.db, d.clone(), d);
                }
            });
        };
        let kind = ctx.server(self.source.server).map(|s| s.session.dialect());
        let targets: Vec<&ServerHandle> = servers.iter().copied().filter(|s| Some(s.session.dialect()) == kind).collect();
        ui.horizontal_wrapped(|ui| {
            pick(ui, "cmp_src", tr("Source"), &mut self.source, &servers);
            if ui.button(tr("⬌ Swap")).on_hover_text(tr("Swap source and target")).clicked() {
                std::mem::swap(&mut self.source, &mut self.target);
            }
            pick(ui, "cmp_dst", tr("Target"), &mut self.target, &targets);
        });
        if let Some(e) = &self.error {
            ui.colored_label(theme::danger(), e);
        }
        before != (self.source.clone(), self.target.clone())
    }

    /// Both databases are chosen and they are not the same one.
    fn ready(&self) -> bool {
        !self.source.db.is_empty() && !self.target.db.is_empty() && self.source != self.target
    }

    fn sessions(&self, ctx: &AppCtx) -> Option<(Arc<Session>, Arc<Session>)> {
        Some((ctx.server(self.source.server)?.session.clone(), ctx.server(self.target.server)?.session.clone()))
    }

    fn name(&self, ctx: &AppCtx, ep: &Endpoint) -> String {
        ctx.server(ep.server).map(|s| s.name.clone()).unwrap_or_default()
    }

    fn read_only(&self, ctx: &AppCtx, ep: &Endpoint) -> bool {
        ctx.server(ep.server).is_none_or(|h| h.session.profile().read_only)
    }
}

/// A modal question; `Some(true)` = do it, `Some(false)` = cancelled.
fn confirm(egui_ctx: &egui::Context, id: &str, title: &str, text: &str, action: &str) -> Option<bool> {
    let mut decision = None;
    let response = egui::Modal::new(egui::Id::unique(id)).show(egui_ctx, |ui| {
        ui.set_max_width(460.0);
        ui.heading(title);
        ui.label(text);
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            if ui.button(RichText::new(action).color(theme::danger())).clicked() {
                decision = Some(true);
            }
            if ui.button(tr("Cancel")).clicked() {
                decision = Some(false);
            }
        });
    });
    if response.should_close() {
        decision.get_or_insert(false);
    }
    decision
}

/// Ask for a file name and write `text` to it.
fn save_text(ctx: &mut AppCtx, name: &str, text: &str) {
    if let Some(p) = rfd::FileDialog::new().set_file_name(name).add_filter("SQL", &["sql"]).save_file() {
        match std::fs::write(&p, text) {
            Ok(()) => ctx.toasts.success(tr!("Saved {path}", path = p.display())),
            Err(e) => ctx.toasts.error(tr!("Cannot save: {e}", e = e)),
        }
    }
}

pub struct CompareTab {
    server: ServerHandle,
    database: Option<String>,
    mode: Mode,
    ends: Ends,
    schema: schema::SchemaPane,
    data: data::DataPane,
    visual: visual::VisualPane,
    /// Development screenshots: run the comparison on the first frame.
    autorun: bool,
}

impl CompareTab {
    pub fn new(server: ServerHandle, database: Option<String>) -> Self {
        Self::with_mode(server, database, Mode::Schema)
    }

    pub fn with_mode(server: ServerHandle, database: Option<String>, mode: Mode) -> Self {
        let ends = Ends::new(server.id, database.as_deref().unwrap_or(""));
        Self {
            server,
            database,
            mode,
            ends,
            schema: Default::default(),
            data: Default::default(),
            visual: Default::default(),
            autorun: false,
        }
    }

    /// Choose the table of the visual compare.
    pub fn show_table(&mut self, table: &str) {
        self.visual.open(table);
    }

    /// Preset both databases and start (used by the screenshot targets).
    pub fn preset(&mut self, source: &str, target: &str) {
        self.ends.source.db = source.into();
        self.ends.target.db = target.into();
        self.autorun = true;
    }
}

impl TabView for CompareTab {
    fn title(&self) -> String {
        match &self.database {
            Some(d) => format!("{} · {d}", self.mode.title()),
            None => self.mode.title().into(),
        }
    }
    fn icon(&self) -> crate::icons::Icon {
        crate::icons::Icon::DbSync
    }
    fn busy(&mut self) -> bool {
        self.data.busy() || self.schema.busy() || self.visual.working()
    }
    fn server(&self) -> Option<Uuid> {
        Some(self.server.id)
    }
    fn dirty(&self) -> bool {
        self.data.running() || self.schema.running()
    }

    fn ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        let egui_ctx = ui.ctx().clone();
        self.ends.update(&egui_ctx, ctx);
        ui.horizontal(|ui| {
            for m in [Mode::Schema, Mode::Data, Mode::Visual] {
                ui.selectable_value(&mut self.mode, m, m.title());
            }
        });
        ui.separator();
        let autorun = std::mem::take(&mut self.autorun);
        match self.mode {
            Mode::Schema => self.schema.ui(ui, ctx, &mut self.ends, autorun),
            Mode::Data => self.data.ui(ui, ctx, &mut self.ends, autorun),
            Mode::Visual => self.visual.ui(ui, ctx, &mut self.ends, autorun),
        }
        if let Some(table) = self.data.take_visual() {
            self.visual.open(&table);
            self.mode = Mode::Visual;
        }
        if let Some((server, db)) = self.schema.take_refresh().or_else(|| self.data.take_refresh()).or_else(|| self.visual.take_refresh()) {
            ctx.push(Action::Refresh { server, database: Some(db) });
        }
    }
}
