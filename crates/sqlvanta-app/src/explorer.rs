//! Object explorer: servers ➡ databases ➡ object folders ➡ objects ➡
//! columns, with lazy loading, search and context menus.

use std::collections::HashMap;

use egui::{CollapsingHeader, RichText};
use sqlvanta_core::db::admin;
use sqlvanta_core::db::meta::{self, ColumnInfo, DatabaseInfo, DbObjects, ObjectKind};
use sqlvanta_core::engine::Dialect;
use uuid::Uuid;

use crate::runtime::{self, Task};
use crate::tabs::{self, Action, ServerHandle};
use crate::theme;

/// Builds the action for a prompt from (input, current database).
type MakeAction = Box<dyn Fn(&str, &str) -> Result<Action, String>>;
/// Loads a definition: (server, database, SQL).
type EditTask = Task<Result<(Uuid, String, String), String>>;

#[derive(Default)]
struct ServerTree {
    dbs: Option<Result<Vec<DatabaseInfo>, String>>,
    dbs_task: Task<Result<Vec<DatabaseInfo>, String>>,
    objects: HashMap<String, Result<DbObjects, String>>,
    obj_tasks: HashMap<String, Task<Result<DbObjects, String>>>,
    columns: HashMap<(String, String), Vec<ColumnInfo>>,
    col_tasks: HashMap<(String, String), Task<Vec<ColumnInfo>>>,
}

/// A text prompt (create database, rename table...).
struct Prompt {
    title: String,
    label: String,
    value: String,
    extra_label: Option<String>,
    extra: String,
    make: MakeAction,
    error: Option<String>,
}

#[derive(Default)]
pub struct Explorer {
    pub filter: String,
    pub show_system: bool,
    trees: HashMap<Uuid, ServerTree>,
    prompt: Option<Prompt>,
    edit_tasks: Vec<EditTask>,
}

fn matches(filter: &str, name: &str) -> bool {
    filter.is_empty() || name.to_lowercase().contains(&filter.to_lowercase())
}

impl Explorer {
    pub fn forget(&mut self, server: Uuid) {
        self.trees.remove(&server);
    }

    /// Reload databases (database = None) or one database's objects.
    pub fn refresh(&mut self, server: Uuid, database: Option<&str>) {
        if let Some(t) = self.trees.get_mut(&server) {
            match database {
                None => {
                    t.dbs = None;
                    t.objects.clear();
                    t.columns.clear();
                }
                Some(d) => {
                    t.objects.remove(d);
                    t.columns.retain(|(db, _), _| db != d);
                    t.dbs = None;
                }
            }
        }
    }

    fn poll(&mut self, ctx: &egui::Context, servers: &HashMap<Uuid, ServerHandle>) {
        for (id, s) in servers {
            let t = self.trees.entry(*id).or_default();
            if let Some(r) = t.dbs_task.take() {
                t.dbs = Some(r);
            }
            if t.dbs.is_none() && !t.dbs_task.is_running() {
                let session = s.session.clone();
                t.dbs_task = runtime::spawn(ctx, async move {
                    let mut c = session.conn().await.map_err(|e| e.to_string())?;
                    c.list_databases().await.map_err(|e| e.to_string())
                });
            }
            let done: Vec<String> = t.obj_tasks.iter_mut().filter_map(|(k, v)| v.poll().then(|| k.clone())).collect();
            for k in done {
                if let Some(mut task) = t.obj_tasks.remove(&k) {
                    if let Some(v) = task.take() {
                        t.objects.insert(k, v);
                    }
                }
            }
            let done: Vec<(String, String)> = t.col_tasks.iter_mut().filter_map(|(k, v)| v.poll().then(|| k.clone())).collect();
            for k in done {
                if let Some(mut task) = t.col_tasks.remove(&k) {
                    if let Some(v) = task.take() {
                        t.columns.insert(k, v);
                    }
                }
            }
        }
        self.trees.retain(|id, _| servers.contains_key(id));
    }

    pub fn ui(
        &mut self,
        ui: &mut egui::Ui,
        servers: &HashMap<Uuid, ServerHandle>,
        actions: &mut Vec<Action>,
        toasts: &mut crate::toast::Toasts,
    ) {
        let ctx = ui.ctx().clone();
        self.poll(&ctx, servers);
        let mut i = 0;
        while i < self.edit_tasks.len() {
            if let Some(r) = self.edit_tasks[i].take() {
                match r {
                    Ok((server, d, sql)) => actions.push(Action::OpenQuery { server, database: Some(d), sql }),
                    Err(e) => toasts.error(e),
                }
                self.edit_tasks.remove(i);
            } else {
                i += 1;
            }
        }

        ui.horizontal(|ui| {
            ui.label("🔍");
            ui.add(egui::TextEdit::singleline(&mut self.filter).hint_text("Filter objects").desired_width(f32::INFINITY));
        });
        ui.checkbox(&mut self.show_system, "Show system databases");
        ui.separator();

        if servers.is_empty() {
            ui.add_space(20.0);
            ui.vertical_centered(|ui| {
                ui.label(RichText::new("No open connections").color(theme::muted(ui)));
                ui.label(RichText::new("Use “Connect” (Ctrl+N) to open one.").small().color(theme::muted(ui)));
            });
            return;
        }

        let mut sorted: Vec<&ServerHandle> = servers.values().collect();
        sorted.sort_by(|a, b| a.name.cmp(&b.name));
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            for s in sorted {
                self.server_ui(ui, s, actions);
            }
        });

        self.prompt_ui(&ctx, actions);
    }

    fn server_ui(&mut self, ui: &mut egui::Ui, s: &ServerHandle, actions: &mut Vec<Action>) {
        let info = s.session.info().clone();
        let caps = s.session.capabilities();
        let dialect = s.session.dialect();
        let mut title = RichText::new(format!("🖧 {}", s.name)).strong();
        if let Some(c) = s.color {
            title = title.color(theme::rgb(c));
        }
        let header = CollapsingHeader::new(title).id_salt(("srv", s.id)).default_open(true).show(ui, |ui| {
            let filter = self.filter.clone();
            let show_system = self.show_system;
            let tree = self.trees.entry(s.id).or_default();
            match &tree.dbs {
                None => {
                    ui.spinner();
                }
                Some(Err(e)) => {
                    ui.colored_label(theme::DANGER, e);
                }
                Some(Ok(dbs)) => {
                    let visible: Vec<String> = dbs
                        .iter()
                        .filter(|d| show_system || !meta::is_system_schema(&d.name))
                        .filter(|d| {
                            // Show a database if its name or any loaded object matches.
                            matches(&filter, &d.name)
                                || tree
                                    .objects
                                    .get(&d.name)
                                    .and_then(|o| o.as_ref().ok())
                                    .map(|o| {
                                        o.tables.iter().any(|t| matches(&filter, &t.name)) || o.views.iter().any(|v| matches(&filter, v))
                                    })
                                    .unwrap_or(false)
                        })
                        .map(|d| d.name.clone())
                        .collect();
                    for name in visible {
                        self.database_ui(ui, s, &name, dialect, caps, actions);
                    }
                }
            }
        });
        header
            .header_response
            .on_hover_text(format!(
                "{}\n{}\n{}{}",
                s.session.profile().display_target(),
                info.version,
                if info.tls { "TLS encrypted" } else { "Not encrypted" },
                if s.session.profile().ssh.enabled { " · via SSH tunnel" } else { "" }
            ))
            .context_menu(|ui| {
                if ui.button("🖹 New query").clicked() {
                    actions.push(Action::OpenQuery { server: s.id, database: None, sql: String::new() });
                    ui.close();
                }
                if ui.button("⟳ Refresh").clicked() {
                    actions.push(Action::Refresh { server: s.id, database: None });
                    ui.close();
                }
                if caps.create_database && ui.button("➕ Create database…").clicked() {
                    let mysql = matches!(dialect, Dialect::MySql);
                    self.prompt = Some(Prompt {
                        title: "Create database".into(),
                        label: "Name".into(),
                        value: String::new(),
                        extra_label: mysql.then(|| "Collation (optional)".to_string()),
                        extra: String::new(),
                        make: {
                            let sid = s.id;
                            Box::new(move |name, coll| {
                                let sql = if mysql {
                                    admin::create_database_sql(name, "", coll).map_err(|e| e.to_string())?
                                } else {
                                    sqlvanta_core::sql::ident::validate_ident(name)?;
                                    format!(
                                        "CREATE {} {}",
                                        if matches!(dialect, Dialect::Postgres) { "SCHEMA" } else { "DATABASE" },
                                        dialect.quote_ident(name)
                                    )
                                };
                                Ok(Action::RunSql {
                                    server: sid,
                                    database: None,
                                    statements: vec![sql],
                                    success: format!("Created {name}"),
                                    refresh: true,
                                })
                            })
                        },
                        error: None,
                    });
                    ui.close();
                }
                ui.separator();
                if caps.users && ui.button("👥 Users & privileges").clicked() {
                    actions.push(Action::OpenTab(Box::new(tabs::users::UsersTab::new(s.clone()))));
                    ui.close();
                }
                if caps.processlist && ui.button("⚙ Process list").clicked() {
                    actions.push(Action::OpenTab(Box::new(tabs::processes::ProcessTab::new(s.clone()))));
                    ui.close();
                }
                if ui.button("📈 Server dashboard").clicked() {
                    actions.push(Action::OpenTab(Box::new(tabs::dashboard::DashboardTab::new(s.clone()))));
                    ui.close();
                }
                ui.separator();
                if caps.backup && ui.button("💾 Backup…").clicked() {
                    actions.push(Action::OpenTab(Box::new(tabs::backup::BackupTab::new(s.clone(), None))));
                    ui.close();
                }
                if caps.schema_compare && ui.button("⬌ Schema / data compare").clicked() {
                    actions.push(Action::OpenTab(Box::new(tabs::compare::CompareTab::new(s.clone(), None))));
                    ui.close();
                }
                ui.separator();
                if ui.button(RichText::new("⏏ Disconnect").color(theme::DANGER)).clicked() {
                    actions.push(Action::Disconnect(s.id));
                    ui.close();
                }
            });
    }

    fn database_ui(
        &mut self,
        ui: &mut egui::Ui,
        s: &ServerHandle,
        db: &str,
        dialect: Dialect,
        caps: sqlvanta_core::engine::Capabilities,
        actions: &mut Vec<Action>,
    ) {
        let ctx = ui.ctx().clone();
        let filter = self.filter.clone();
        let resp = CollapsingHeader::new(RichText::new(format!("🗄 {db}"))).id_salt(("db", s.id, db)).default_open(!filter.is_empty()).show(
            ui,
            |ui| {
                let tree = self.trees.entry(s.id).or_default();
                if !tree.objects.contains_key(db) && !tree.obj_tasks.contains_key(db) {
                    let session = s.session.clone();
                    let d = db.to_string();
                    tree.obj_tasks.insert(
                        db.to_string(),
                        runtime::spawn(&ctx, async move {
                            let mut c = session.conn().await.map_err(|e| e.to_string())?;
                            c.list_objects(&d).await.map_err(|e| e.to_string())
                        }),
                    );
                }
                match tree.objects.get(db).cloned() {
                    None => {
                        ui.spinner();
                    }
                    Some(Err(e)) => {
                        ui.colored_label(theme::DANGER, e);
                    }
                    Some(Ok(o)) => {
                        self.objects_ui(ui, s, db, &o, dialect, caps, actions);
                    }
                }
            },
        );
        let sid = s.id;
        resp.header_response.context_menu(|ui| {
            if ui.button("🖹 New query").clicked() {
                actions.push(Action::OpenQuery { server: sid, database: Some(db.into()), sql: String::new() });
                ui.close();
            }
            if ui.button("⟳ Refresh").clicked() {
                actions.push(Action::Refresh { server: sid, database: Some(db.into()) });
                ui.close();
            }
            ui.separator();
            if caps.table_designer && ui.button("➕ Create table…").clicked() {
                actions.push(Action::OpenTab(Box::new(tabs::designer::DesignerTab::open(s.clone(), db.into(), None))));
                ui.close();
            }
            if matches!(dialect, Dialect::MySql) {
                ui.menu_button("➕ Create object", |ui| {
                    for k in [ObjectKind::View, ObjectKind::Procedure, ObjectKind::Function, ObjectKind::Trigger, ObjectKind::Event] {
                        if ui.button(k.keyword()).clicked() {
                            actions.push(Action::OpenQuery { server: sid, database: Some(db.into()), sql: admin::create_template(k, db) });
                            ui.close();
                        }
                    }
                });
            }
            if ui.button("🔗 ER diagram").clicked() {
                actions.push(Action::OpenTab(Box::new(tabs::er::ErTab::new(s.clone(), db.into()))));
                ui.close();
            }
            if ui.button("🔧 Visual query builder").clicked() {
                actions.push(Action::OpenTab(Box::new(tabs::builder::QueryBuilderTab::new(s.clone(), db.into()))));
                ui.close();
            }
            ui.separator();
            if caps.backup && ui.button("💾 Backup database…").clicked() {
                actions.push(Action::OpenTab(Box::new(tabs::backup::BackupTab::new(s.clone(), Some(db.into())))));
                ui.close();
            }
            if caps.schema_compare && ui.button("⬌ Compare with…").clicked() {
                actions.push(Action::OpenTab(Box::new(tabs::compare::CompareTab::new(s.clone(), Some(db.into())))));
                ui.close();
            }
            if ui.button("📋 Copy name").clicked() {
                ui.ctx().copy_text(db.to_string());
                ui.close();
            }
            if matches!(dialect, Dialect::MySql) {
                ui.separator();
                if ui.button("✏ Alter collation…").clicked() {
                    let d = db.to_string();
                    self.prompt = Some(Prompt {
                        title: format!("Alter database {db}"),
                        label: "Collation".into(),
                        value: String::new(),
                        extra_label: None,
                        extra: String::new(),
                        make: Box::new(move |coll, _| {
                            let sql = admin::alter_database_sql(&d, "", coll).map_err(|e| e.to_string())?;
                            Ok(Action::RunSql { server: sid, database: None, statements: vec![sql], success: "Database altered".into(), refresh: true })
                        }),
                        error: None,
                    });
                    ui.close();
                }
                if ui.button("✏ Rename…").clicked() {
                    let d = db.to_string();
                    let session = s.session.clone();
                    self.prompt = Some(Prompt {
                        title: format!("Rename database {db}"),
                        label: "New name".into(),
                        value: db.to_string(),
                        extra_label: None,
                        extra: String::new(),
                        make: Box::new(move |to, _| {
                            let (d, to2, session) = (d.clone(), to.to_string(), session.clone());
                            // Planning needs the server: done synchronously on the runtime.
                            let plan = runtime::handle().block_on(async move {
                                let mut c = session.conn().await.map_err(|e| e.to_string())?;
                                let m = c.as_mysql().map_err(|e| e.to_string())?;
                                admin::rename_database_plan(m, &d, &to2).await.map_err(|e| e.to_string())
                            })?;
                            Ok(Action::Confirm {
                                title: "Rename database".into(),
                                message: format!("This will run:\n\n{}", plan.join(";\n")),
                                confirm_label: "Rename".into(),
                                danger: true,
                                then: Box::new(Action::RunSql { server: sid, database: None, statements: plan, success: "Database renamed".into(), refresh: true }),
                            })
                        }),
                        error: None,
                    });
                    ui.close();
                }
            }
            if caps.create_database {
                ui.separator();
                if ui.button(RichText::new("🗑 Drop database…").color(theme::DANGER)).clicked() {
                    let sql = match dialect {
                        Dialect::MySql => admin::drop_database_sql(db),
                        Dialect::Postgres => format!("DROP SCHEMA {} CASCADE", dialect.quote_ident(db)),
                        _ => format!("DROP DATABASE {}", dialect.quote_ident(db)),
                    };
                    actions.push(Action::Confirm {
                        title: "Drop database".into(),
                        message: format!("Permanently delete database “{db}” and ALL of its tables and data?\n\nThis cannot be undone. Consider taking a backup first."),
                        confirm_label: "Drop database".into(),
                        danger: true,
                        then: Box::new(Action::RunSql { server: sid, database: None, statements: vec![sql], success: format!("Dropped {db}"), refresh: true }),
                    });
                    ui.close();
                }
            }
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn objects_ui(
        &mut self,
        ui: &mut egui::Ui,
        s: &ServerHandle,
        db: &str,
        o: &DbObjects,
        dialect: Dialect,
        caps: sqlvanta_core::engine::Capabilities,
        actions: &mut Vec<Action>,
    ) {
        let filter = self.filter.clone();
        let ctx = ui.ctx().clone();
        let sid = s.id;

        let tables: Vec<_> = o.tables.iter().filter(|t| matches(&filter, &t.name)).collect();
        CollapsingHeader::new(format!("Tables ({})", tables.len())).id_salt(("tables", sid, db)).default_open(true).show(ui, |ui| {
            for t in tables {
                let label = RichText::new(format!("⊞ {}", t.name));
                let r = CollapsingHeader::new(label).id_salt(("t", sid, db, &t.name)).show(ui, |ui| {
                    let tree = self.trees.entry(sid).or_default();
                    let key = (db.to_string(), t.name.clone());
                    if !tree.columns.contains_key(&key) && !tree.col_tasks.contains_key(&key) {
                        let session = s.session.clone();
                        let (d, n) = key.clone();
                        tree.col_tasks.insert(
                            key.clone(),
                            runtime::spawn(&ctx, async move {
                                match session.conn().await {
                                    Ok(mut c) => c.columns(&d, &n).await.unwrap_or_default(),
                                    Err(_) => Vec::new(),
                                }
                            }),
                        );
                    }
                    match tree.columns.get(&key) {
                        None => {
                            ui.spinner();
                        }
                        Some(cols) => {
                            for c in cols {
                                let icon = if c.key == "PRI" {
                                    "🔑"
                                } else if c.key == "MUL" || c.key == "UNI" {
                                    "♦"
                                } else {
                                    "·"
                                };
                                ui.label(RichText::new(format!("{icon} {}  {}", c.name, c.column_type)).small()).on_hover_text(format!(
                                    "{}{}",
                                    if c.nullable { "NULL" } else { "NOT NULL" },
                                    if c.comment.is_empty() { String::new() } else { format!("\n{}", c.comment) }
                                ));
                            }
                        }
                    }
                });
                let resp = r.header_response.on_hover_text(format!(
                    "{} · ~{} rows · {}",
                    t.engine,
                    t.rows,
                    human_bytes(t.data_length + t.index_length)
                ));
                if resp.double_clicked() {
                    actions.push(Action::OpenTable { server: sid, database: db.into(), table: t.name.clone(), is_view: false });
                }
                let name = t.name.clone();
                resp.context_menu(|ui| self.table_menu(ui, s, db, &name, dialect, caps, actions));
            }
        });

        let views: Vec<_> = o.views.iter().filter(|v| matches(&filter, v)).collect();
        if !views.is_empty() || filter.is_empty() {
            CollapsingHeader::new(format!("Views ({})", views.len())).id_salt(("views", sid, db)).show(ui, |ui| {
                for v in views {
                    let r = ui.add(egui::Label::new(format!("👁 {v}")).sense(egui::Sense::click()));
                    if r.double_clicked() {
                        actions.push(Action::OpenTable { server: sid, database: db.into(), table: v.clone(), is_view: true });
                    }
                    let v = v.clone();
                    r.context_menu(|ui| {
                        if ui.button("⊞ Open data").clicked() {
                            actions.push(Action::OpenTable { server: sid, database: db.into(), table: v.clone(), is_view: true });
                            ui.close();
                        }
                        if ui.button("✏ Edit definition").clicked() {
                            self.open_definition(&ctx, s, db, &v, ObjectKind::View);
                            ui.close();
                        }
                        drop_item(ui, sid, db, &v, ObjectKind::View, dialect, actions);
                    });
                }
            });
        }

        let routines = [
            (ObjectKind::Procedure, o.procedures.iter().map(|r| r.name.clone()).collect::<Vec<_>>(), caps.procedures, "ƒ"),
            (ObjectKind::Function, o.functions.iter().map(|r| r.name.clone()).collect(), caps.functions, "ƒx"),
            (ObjectKind::Trigger, o.triggers.iter().map(|t| t.name.clone()).collect(), caps.triggers, "⚡"),
            (ObjectKind::Event, o.events.iter().map(|e| e.name.clone()).collect(), caps.events, "⏰"),
        ];
        for (kind, names, supported, icon) in routines {
            if !supported {
                continue;
            }
            let names: Vec<_> = names.into_iter().filter(|n| matches(&filter, n)).collect();
            if names.is_empty() && !filter.is_empty() {
                continue;
            }
            CollapsingHeader::new(format!("{} ({})", kind.plural(), names.len())).id_salt((kind.keyword(), sid, db)).show(ui, |ui| {
                for n in names {
                    let r = ui.add(egui::Label::new(format!("{icon} {n}")).sense(egui::Sense::click()));
                    if r.double_clicked() {
                        self.open_definition(&ctx, s, db, &n, kind);
                    }
                    r.context_menu(|ui| {
                        if ui.button("✏ Edit").clicked() {
                            self.open_definition(&ctx, s, db, &n, kind);
                            ui.close();
                        }
                        if ui.button("📋 Copy name").clicked() {
                            ui.ctx().copy_text(n.clone());
                            ui.close();
                        }
                        drop_item(ui, sid, db, &n, kind, dialect, actions);
                    });
                }
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn table_menu(
        &mut self,
        ui: &mut egui::Ui,
        s: &ServerHandle,
        db: &str,
        table: &str,
        dialect: Dialect,
        caps: sqlvanta_core::engine::Capabilities,
        actions: &mut Vec<Action>,
    ) {
        let sid = s.id;
        let ctx = ui.ctx().clone();
        if ui.button("⊞ Open data").clicked() {
            actions.push(Action::OpenTable { server: sid, database: db.into(), table: table.into(), is_view: false });
            ui.close();
        }
        if caps.table_designer && ui.button("✏ Design table").clicked() {
            actions.push(Action::OpenTab(Box::new(tabs::designer::DesignerTab::open(s.clone(), db.into(), Some(table.into())))));
            ui.close();
        }
        if ui.button("🖹 SELECT in new query").clicked() {
            actions.push(Action::OpenQuery {
                server: sid,
                database: Some(db.into()),
                sql: format!("{};\n", dialect.select_limit(db, table, 1000)),
            });
            ui.close();
        }
        if ui.button("📜 Show CREATE statement").clicked() {
            self.open_definition(&ctx, s, db, table, ObjectKind::Table);
            ui.close();
        }
        ui.separator();
        if ui.button("⬆ Import data (CSV/JSON)…").clicked() {
            actions.push(Action::OpenTab(Box::new(tabs::import::ImportTab::new(s.clone(), db.into(), table.into()))));
            ui.close();
        }
        if ui.button("🎲 Generate test data…").clicked() {
            actions.push(Action::OpenTab(Box::new(tabs::datagen::DataGenTab::new(s.clone(), db.into(), table.into()))));
            ui.close();
        }
        if caps.backup && ui.button("💾 Backup table…").clicked() {
            let mut b = tabs::backup::BackupTab::new(s.clone(), Some(db.into()));
            b.select_tables(vec![table.to_string()]);
            actions.push(Action::OpenTab(Box::new(b)));
            ui.close();
        }
        ui.separator();
        if ui.button("✏ Rename…").clicked() {
            let (d, t) = (db.to_string(), table.to_string());
            self.prompt = Some(Prompt {
                title: format!("Rename table {table}"),
                label: "New name".into(),
                value: table.to_string(),
                extra_label: None,
                extra: String::new(),
                make: Box::new(move |to, _| {
                    sqlvanta_core::sql::ident::validate_ident(to)?;
                    let sql = match dialect {
                        Dialect::MySql => admin::rename_table_sql(&d, &t, to).map_err(|e| e.to_string())?,
                        Dialect::SqlServer => format!(
                            "EXEC {}.sys.sp_rename {}, {}",
                            dialect.quote_ident(&d),
                            dialect.quote_literal(&t.to_string()),
                            dialect.quote_literal(to)
                        ),
                        _ => format!("ALTER TABLE {} RENAME TO {}", dialect.qualified(&d, &t), dialect.quote_ident(to)),
                    };
                    Ok(Action::RunSql {
                        server: sid,
                        database: Some(d.clone()),
                        statements: vec![sql],
                        success: "Table renamed".into(),
                        refresh: true,
                    })
                }),
                error: None,
            });
            ui.close();
        }
        if matches!(dialect, Dialect::MySql) {
            if ui.button("🗐 Duplicate…").clicked() {
                let (d, t) = (db.to_string(), table.to_string());
                self.prompt = Some(Prompt {
                    title: format!("Duplicate {table}"),
                    label: "New table name".into(),
                    value: format!("{table}_copy"),
                    extra_label: Some("Copy data? (yes/no)".into()),
                    extra: "yes".into(),
                    make: Box::new(move |to, data| {
                        let stmts =
                            admin::duplicate_table_sql(&d, &t, to, data.trim().eq_ignore_ascii_case("yes")).map_err(|e| e.to_string())?;
                        Ok(Action::RunSql {
                            server: sid,
                            database: Some(d.clone()),
                            statements: stmts,
                            success: "Table duplicated".into(),
                            refresh: true,
                        })
                    }),
                    error: None,
                });
                ui.close();
            }
            ui.menu_button("🛠 Maintenance", |ui| {
                for (label, m) in [
                    ("Analyze", admin::TableMaintenance::Analyze),
                    ("Check", admin::TableMaintenance::Check),
                    ("Optimize", admin::TableMaintenance::Optimize),
                    ("Repair", admin::TableMaintenance::Repair),
                ] {
                    if ui.button(label).clicked() {
                        actions.push(Action::OpenQuery { server: sid, database: Some(db.into()), sql: format!("{};\n", m.sql(db, table)) });
                        ui.close();
                    }
                }
            });
        }
        if ui.button("📋 Copy name").clicked() {
            ui.ctx().copy_text(table.to_string());
            ui.close();
        }
        ui.separator();
        if ui.button(RichText::new("⊗ Empty (truncate)…").color(theme::DANGER)).clicked() {
            let sql = match dialect {
                Dialect::MySql => admin::truncate_table_sql(db, table),
                Dialect::Sqlite => format!("DELETE FROM {}", dialect.qualified(db, table)),
                _ => format!("TRUNCATE TABLE {}", dialect.qualified(db, table)),
            };
            actions.push(Action::Confirm {
                title: "Empty table".into(),
                message: format!("Delete ALL rows of “{db}.{table}”?\n\nThis cannot be undone."),
                confirm_label: "Empty table".into(),
                danger: true,
                then: Box::new(Action::RunSql {
                    server: sid,
                    database: Some(db.into()),
                    statements: vec![sql],
                    success: format!("{table} emptied"),
                    refresh: true,
                }),
            });
            ui.close();
        }
        drop_item(ui, sid, db, table, ObjectKind::Table, dialect, actions);
    }

    /// Load an object's definition and open it in a query tab for editing.
    fn open_definition(&mut self, ctx: &egui::Context, s: &ServerHandle, db: &str, name: &str, kind: ObjectKind) {
        let session = s.session.clone();
        let (sid, d, n) = (s.id, db.to_string(), name.to_string());
        let mysql = matches!(s.session.dialect(), Dialect::MySql);
        self.edit_tasks.push(runtime::spawn(ctx, async move {
            let mut c = session.conn().await.map_err(|e| e.to_string())?;
            let ddl = c.show_create(kind, &d, &n).await.map_err(|e| e.to_string())?;
            let sql = if mysql { admin::edit_script(kind, &d, &n, &ddl) } else { ddl };
            Ok((sid, d, sql))
        }));
    }

    fn prompt_ui(&mut self, ctx: &egui::Context, actions: &mut Vec<Action>) {
        let Some(p) = &mut self.prompt else { return };
        let mut close = false;
        egui::Modal::new(egui::Id::unique("explorer_prompt")).show(ctx, |ui| {
            ui.set_min_width(360.0);
            ui.heading(&p.title);
            ui.label(&p.label);
            let r = ui.text_edit_singleline(&mut p.value);
            r.request_focus();
            if let Some(l) = &p.extra_label {
                ui.label(l);
                ui.text_edit_singleline(&mut p.extra);
            }
            if let Some(e) = &p.error {
                ui.colored_label(theme::DANGER, e);
            }
            ui.horizontal(|ui| {
                let ok = ui.button("OK").clicked() || ui.input(|i| i.key_pressed(egui::Key::Enter));
                if ok {
                    match (p.make)(p.value.trim(), p.extra.trim()) {
                        Ok(a) => {
                            actions.push(a);
                            close = true;
                        }
                        Err(e) => p.error = Some(e),
                    }
                }
                if ui.button("Cancel").clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                    close = true;
                }
            });
        });
        if close {
            self.prompt = None;
        }
    }
}

fn drop_item(ui: &mut egui::Ui, sid: Uuid, db: &str, name: &str, kind: ObjectKind, dialect: Dialect, actions: &mut Vec<Action>) {
    ui.separator();
    if ui.button(RichText::new(format!("🗑 Drop {}…", kind.keyword().to_lowercase())).color(theme::DANGER)).clicked() {
        let sql = match dialect {
            Dialect::MySql => admin::drop_object_sql(kind, db, name),
            Dialect::SqlServer => format!("DROP {} IF EXISTS {}", kind.keyword(), dialect.qualified(db, name)),
            _ => format!("DROP {} IF EXISTS {}", kind.keyword(), dialect.qualified(db, name)),
        };
        actions.push(Action::Confirm {
            title: format!("Drop {}", kind.keyword().to_lowercase()),
            message: format!("Permanently drop {} “{db}.{name}”?\n\nThis cannot be undone.", kind.keyword().to_lowercase()),
            confirm_label: "Drop".into(),
            danger: true,
            then: Box::new(Action::RunSql {
                server: sid,
                database: Some(db.into()),
                statements: vec![sql],
                success: format!("Dropped {name}"),
                refresh: true,
            }),
        });
        ui.close();
    }
}

pub fn human_bytes(b: u64) -> String {
    const U: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{b} B")
    } else {
        format!("{v:.1} {}", U[i])
    }
}
