//! Server information, slow log, clients, publish / subscribe and the access
//! control list of Redis / Valkey.

use crate::i18n::tr;
use std::collections::VecDeque;
use std::time::Duration;

use egui::RichText;
use sqlvanta_core::kv::admin::{AclUser, Message, Section, SlowEntry};
use tokio::sync::mpsc;

use super::{buttons, confirm, error_label, redis_task, show_bytes, Ask};
use crate::icons::Icon;
use crate::runtime::{self, Task};
use crate::tabs::{AppCtx, Cmd, ServerHandle, TabView};
use crate::theme;

/// Messages kept in the viewer.
const KEPT: usize = 1000;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ServerPage {
    Info,
    SlowLog,
    Clients,
    PubSub,
    Acl,
}

type Loading<T> = Task<Result<T, String>>;
type Client = Vec<(String, String)>;

enum Op {
    Kill(u64),
    ResetSlowLog,
    DeleteUser(String),
}

struct UserForm {
    existing: bool,
    name: String,
    rules: String,
    password: String,
}

/// A running subscription; ends when dropped.
struct Listening {
    messages: mpsc::UnboundedReceiver<Message>,
    /// Why it ended, once it has.
    ended: mpsc::UnboundedReceiver<String>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Listening {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub struct ServerTab {
    server: ServerHandle,
    page: ServerPage,
    info: Loading<Vec<Section>>,
    info_data: Option<Result<Vec<Section>, String>>,
    slow: Loading<Vec<SlowEntry>>,
    slow_data: Option<Result<Vec<SlowEntry>, String>>,
    clients: Loading<Vec<Client>>,
    client_data: Option<Result<Vec<Client>, String>>,
    users: Loading<Vec<AclUser>>,
    user_data: Option<Result<Vec<AclUser>, String>>,
    patterns: String,
    listening: Option<Listening>,
    received: VecDeque<String>,
    channel: String,
    payload: String,
    ended: String,
    form: Option<UserForm>,
    ask: Option<Ask<Op>>,
    change: Loading<String>,
}

impl ServerTab {
    pub fn new(server: ServerHandle, page: ServerPage) -> Self {
        Self {
            server,
            page,
            info: Task::idle(),
            info_data: None,
            slow: Task::idle(),
            slow_data: None,
            clients: Task::idle(),
            client_data: None,
            users: Task::idle(),
            user_data: None,
            patterns: "*".into(),
            listening: None,
            received: VecDeque::new(),
            channel: String::new(),
            payload: String::new(),
            ended: String::new(),
            form: None,
            ask: None,
            change: Task::idle(),
        }
    }

    fn writable(&self) -> bool {
        !self.server.session.profile().read_only
    }

    fn reload(&mut self) {
        self.info_data = None;
        self.slow_data = None;
        self.client_data = None;
        self.user_data = None;
    }

    fn poll(&mut self, ctx: &mut AppCtx, egui: &egui::Context) {
        if let Some(r) = self.info.take() {
            self.info_data = Some(r);
        }
        if let Some(r) = self.slow.take() {
            self.slow_data = Some(r);
        }
        if let Some(r) = self.clients.take() {
            self.client_data = Some(r);
        }
        if let Some(r) = self.users.take() {
            self.user_data = Some(r);
        }
        if let Some(r) = self.change.take() {
            match r {
                Ok(m) => ctx.toasts.success(m),
                Err(e) => ctx.toasts.error(e),
            }
            self.reload();
        }
        let s = &self.server.session;
        match self.page {
            ServerPage::Info if self.info_data.is_none() && !self.info.is_running() => {
                self.info = redis_task!(egui, s, |r| r.server_info());
            }
            ServerPage::SlowLog if self.slow_data.is_none() && !self.slow.is_running() => {
                self.slow = redis_task!(egui, s, |r| r.slow_log());
            }
            ServerPage::Clients if self.client_data.is_none() && !self.clients.is_running() => {
                self.clients = redis_task!(egui, s, |r| r.clients());
            }
            ServerPage::Acl if self.user_data.is_none() && !self.users.is_running() => {
                self.users = redis_task!(egui, s, |r| r.acl_users());
            }
            _ => {}
        }
    }

    fn info_ui(&mut self, ui: &mut egui::Ui) {
        if ui.button(tr("Refresh")).clicked() {
            self.info_data = None;
        }
        let sections = match &self.info_data {
            None => {
                ui.spinner();
                return;
            }
            Some(Err(e)) => return error_label(ui, e),
            Some(Ok(s)) => s,
        };
        let value = |name: &str| sections.iter().flat_map(|s| &s.1).find(|f| f.0 == name).map(|f| f.1.as_str());
        egui::ScrollArea::both().auto_shrink([false, false]).show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                for (label, field) in [
                    (tr("Version"), "redis_version"),
                    (tr("Uptime (days)"), "uptime_in_days"),
                    (tr("Clients"), "connected_clients"),
                    (tr("Memory"), "used_memory_human"),
                    (tr("Peak memory"), "used_memory_peak_human"),
                    (tr("Commands per second"), "instantaneous_ops_per_sec"),
                    (tr("Keyspace hits"), "keyspace_hits"),
                    (tr("Misses"), "keyspace_misses"),
                    (tr("Role"), "role"),
                ] {
                    if let Some(v) = value(field) {
                        ui.allocate_ui(egui::vec2(132.0, 54.0), |ui| {
                            egui::Frame::group(ui.style()).show(ui, |ui| {
                                ui.vertical(|ui| {
                                    ui.set_width(118.0);
                                    ui.label(RichText::new(label).small().color(theme::muted(ui)));
                                    ui.label(RichText::new(v).size(17.0).strong());
                                });
                            });
                        });
                    }
                }
            });
            ui.add_space(8.0);
            for (name, fields) in sections {
                egui::CollapsingHeader::new(name).default_open(name == "Keyspace").show(ui, |ui| {
                    egui::Grid::new(name).striped(true).num_columns(2).spacing([18.0, 2.0]).show(ui, |ui| {
                        for (k, v) in fields {
                            ui.label(k);
                            ui.label(RichText::new(v).monospace());
                            ui.end_row();
                        }
                    });
                });
            }
        });
    }

    fn slow_ui(&mut self, ui: &mut egui::Ui) {
        let writable = self.writable();
        ui.horizontal(|ui| {
            if ui.button(tr("Refresh")).clicked() {
                self.slow_data = None;
            }
            if ui.add_enabled(writable, egui::Button::new(tr("Clear…"))).clicked() {
                self.ask =
                    Some(Ask::new(tr("Clear the slow log"), tr("Remove all entries of the slow log?"), tr("Clear"), Op::ResetSlowLog));
            }
        });
        let list = match &self.slow_data {
            None => {
                ui.spinner();
                return;
            }
            Some(Err(e)) => return error_label(ui, e),
            Some(Ok(l)) => l,
        };
        egui::ScrollArea::both().auto_shrink([false, false]).show(ui, |ui| {
            egui::Grid::new("slow").striped(true).num_columns(4).spacing([18.0, 3.0]).show(ui, |ui| {
                for h in [tr("When"), tr("Duration (ms)"), tr("Client"), tr("Command")] {
                    ui.strong(h);
                }
                ui.end_row();
                for e in list {
                    let at = chrono::DateTime::from_timestamp(e.at, 0).map(|t| t.with_timezone(&chrono::Local));
                    ui.label(at.map(|t| t.format("%Y-%m-%d %H:%M:%S").to_string()).unwrap_or_default());
                    ui.label(format!("{:.3}", e.micros as f64 / 1000.0));
                    ui.label(&e.client);
                    let short: String = e.command.chars().take(200).collect();
                    ui.label(RichText::new(short).monospace());
                    ui.end_row();
                }
            });
            if list.is_empty() {
                ui.label(RichText::new(tr("The slow log is empty.")).color(theme::muted(ui)));
            }
        });
    }

    fn clients_ui(&mut self, ui: &mut egui::Ui) {
        let writable = self.writable();
        if ui.button(tr("Refresh")).clicked() {
            self.client_data = None;
        }
        let list = match &self.client_data {
            None => {
                ui.spinner();
                return;
            }
            Some(Err(e)) => return error_label(ui, e),
            Some(Ok(l)) => l,
        };
        let columns = [
            ("id", "ID"),
            ("addr", tr("Address")),
            ("name", tr("Name")),
            ("user", tr("User")),
            ("db", "DB"),
            ("cmd", tr("Last command")),
            ("age", tr("Age (s)")),
            ("idle", tr("Idle (s)")),
        ];
        let mut kill = None;
        egui::ScrollArea::both().auto_shrink([false, false]).show(ui, |ui| {
            egui::Grid::new("clients").striped(true).num_columns(columns.len() + 1).spacing([14.0, 3.0]).show(ui, |ui| {
                ui.label("");
                for c in columns {
                    ui.strong(c.1);
                }
                ui.end_row();
                for client in list {
                    let get = |k: &str| client.iter().find(|f| f.0 == k).map_or("", |f| f.1.as_str());
                    if ui.add_enabled(writable, egui::Button::new(tr("Kill")).small()).clicked() {
                        kill = get("id").parse().ok().map(|id: u64| (id, get("addr").to_string()));
                    }
                    for c in columns {
                        ui.label(get(c.0));
                    }
                    ui.end_row();
                }
            });
        });
        if let Some((id, addr)) = kill {
            let message = tr!("Close the connection of client {id} at {addr}?", id = id, addr = addr);
            self.ask = Some(Ask::new(tr("Kill client"), message, tr("Kill"), Op::Kill(id)));
        }
    }

    fn listen(&mut self, egui: &egui::Context) {
        let patterns: Vec<String> = self.patterns.split_whitespace().map(str::to_string).collect();
        if patterns.is_empty() {
            return;
        }
        let (tx, rx) = mpsc::unbounded_channel();
        let (end, ended) = mpsc::unbounded_channel();
        let session = self.server.session.clone();
        let egui = egui.clone();
        let task = runtime::handle().spawn(async move {
            let Some(r) = session.as_redis() else { return };
            let each = |m| {
                let go = tx.send(m).is_ok();
                egui.request_repaint();
                go
            };
            let out = r.subscribe(&patterns, each).await;
            let _ = end.send(out.err().map_or_else(|| tr("The subscription ended.").to_string(), |e| e.to_string()));
            egui.request_repaint();
        });
        self.ended.clear();
        self.listening = Some(Listening { messages: rx, ended, task });
    }

    fn pubsub_ui(&mut self, ui: &mut egui::Ui) {
        let egui = ui.ctx().clone();
        if let Some(l) = &mut self.listening {
            while let Ok(m) = l.messages.try_recv() {
                let at = chrono::Local::now().format("%H:%M:%S%.3f");
                self.received.push_back(format!("{at}  {}  {}", show_bytes(&m.channel), show_bytes(&m.payload)));
                if self.received.len() > KEPT {
                    self.received.pop_front();
                }
            }
            if let Ok(reason) = l.ended.try_recv() {
                self.ended = reason;
                self.listening = None;
            }
        }
        ui.horizontal(|ui| {
            ui.label(tr("Channel patterns"));
            let on = self.listening.is_some();
            ui.add_enabled(!on, egui::TextEdit::singleline(&mut self.patterns).desired_width(220.0));
            if ui.button(if on { tr("Unsubscribe") } else { tr("Subscribe") }).clicked() {
                if on {
                    self.listening = None;
                } else {
                    self.listen(&egui);
                }
            }
            if ui.button(tr("Clear")).clicked() {
                self.received.clear();
            }
            if on {
                ui.spinner();
                ui.label(tr("Listening"));
                ui.ctx().request_repaint_after(Duration::from_millis(500));
            }
        });
        let writable = self.writable();
        ui.horizontal_wrapped(|ui| {
            ui.label(tr("Publish to"));
            ui.add(egui::TextEdit::singleline(&mut self.channel).hint_text(tr("channel")).desired_width(160.0));
            ui.add(egui::TextEdit::singleline(&mut self.payload).hint_text(tr("message")).desired_width(240.0));
            if ui.add_enabled(writable && !self.channel.is_empty(), egui::Button::new(tr("Publish"))).clicked() {
                let (channel, payload) = (self.channel.clone(), self.payload.clone());
                self.change = redis_task!(&egui, self.server.session, |r| async {
                    r.publish(channel.as_bytes(), payload.as_bytes())
                        .await
                        .map(|n| trn!("Delivered to {n} subscriber", "Delivered to {n} subscribers", n, n = n))
                });
            }
        });
        error_label(ui, &self.ended);
        ui.separator();
        let height = ui.text_style_height(&egui::TextStyle::Monospace) + 2.0;
        let area = egui::ScrollArea::both().auto_shrink([false, false]).stick_to_bottom(true);
        area.show_rows(ui, height, self.received.len(), |ui, range| {
            for m in self.received.range(range) {
                ui.add(egui::Label::new(RichText::new(m).monospace()).wrap_mode(egui::TextWrapMode::Extend));
            }
        });
    }

    fn acl_ui(&mut self, ui: &mut egui::Ui) {
        let writable = self.writable();
        ui.horizontal(|ui| {
            if ui.button(tr("Refresh")).clicked() {
                self.user_data = None;
            }
            if ui.add_enabled(writable, egui::Button::new(tr("New user…"))).clicked() {
                self.form = Some(UserForm { existing: false, name: String::new(), rules: "on ~* +@read".into(), password: String::new() });
            }
        });
        let users = match &self.user_data {
            None => {
                ui.spinner();
                return;
            }
            Some(Err(e)) => return error_label(ui, e),
            Some(Ok(u)) => u,
        };
        let (mut edit, mut delete) = (None, None);
        egui::ScrollArea::both().auto_shrink([false, false]).show(ui, |ui| {
            egui::Grid::new("acl").striped(true).num_columns(3).spacing([18.0, 4.0]).show(ui, |ui| {
                for h in [tr("User"), "", tr("Rules")] {
                    ui.strong(h);
                }
                ui.end_row();
                for u in users {
                    ui.label(&u.name);
                    ui.horizontal(|ui| {
                        if ui.add_enabled(writable, egui::Button::new(tr("Edit…")).small()).clicked() {
                            edit = Some(u.name.clone());
                        }
                        let others = writable && u.name != "default";
                        if ui.add_enabled(others, egui::Button::new(tr("Delete")).small()).clicked() {
                            delete = Some(u.name.clone());
                        }
                    });
                    // Password hashes are not of use on screen.
                    let rules: Vec<&str> = u.rules.split(' ').filter(|r| !r.starts_with('#')).collect();
                    ui.label(RichText::new(rules.join(" ")).monospace());
                    ui.end_row();
                }
            });
        });
        if let Some(name) = edit {
            self.form = Some(UserForm { existing: true, name, rules: String::new(), password: String::new() });
        }
        if let Some(name) = delete {
            let message = tr!("Delete the user “{name}”? Their connections are closed.", name = name);
            self.ask = Some(Ask::new(tr("Delete user"), message, tr("Delete"), Op::DeleteUser(name)));
        }
    }

    fn user_window(&mut self, egui: &egui::Context) {
        let Some(mut f) = self.form.take() else { return };
        let mut answer = None;
        egui::Modal::new(egui::Id::unique(("redis-user", self.server.id))).show(egui, |ui| {
            ui.set_min_width(420.0);
            ui.heading(if f.existing { tr!("User {name}", name = f.name) } else { tr("New user").to_string() });
            ui.label(tr("Name"));
            ui.add_enabled(!f.existing, egui::TextEdit::singleline(&mut f.name));
            ui.label(tr("Rules (ACL SETUSER)"));
            ui.add(egui::TextEdit::multiline(&mut f.rules).desired_rows(3).desired_width(f32::INFINITY).code_editor());
            let hint = if f.existing {
                tr("Rules are added to the present ones; write reset first to start over.")
            } else {
                tr("For example: on ~cache:* +@read +set")
            };
            ui.label(RichText::new(hint).small().color(theme::muted(ui)));
            ui.label(tr("Password to add"));
            ui.add(egui::TextEdit::singleline(&mut f.password).password(true));
            let ready = !f.name.is_empty() && !f.name.contains(' ') && (!f.rules.trim().is_empty() || !f.password.is_empty());
            answer = buttons(ui, tr("Save"), ready);
        });
        match answer {
            None => self.form = Some(f),
            Some(false) => {}
            Some(true) => {
                let UserForm { name, rules, password, .. } = f;
                self.change = redis_task!(egui, self.server.session, |r| async {
                    r.set_acl_user(&name, &rules, Some(&password)).await.map(|()| tr!("Saved the user {name}", name = name))
                });
            }
        }
    }
}

impl TabView for ServerTab {
    fn title(&self) -> String {
        match self.page {
            ServerPage::Info => tr("Server").into(),
            ServerPage::SlowLog => tr("Slow log").into(),
            ServerPage::Clients => tr("Clients").into(),
            ServerPage::PubSub => "Pub/Sub".into(),
            ServerPage::Acl => tr("Users").into(),
        }
    }

    fn icon(&self) -> Icon {
        match self.page {
            ServerPage::Info => Icon::Chart,
            ServerPage::SlowLog => Icon::Clock,
            ServerPage::Clients => Icon::Server,
            ServerPage::PubSub => Icon::Message,
            ServerPage::Acl => Icon::User,
        }
    }

    fn server(&self) -> Option<uuid::Uuid> {
        Some(self.server.id)
    }

    fn key(&self) -> Option<String> {
        Some(format!("redis-server:{}", self.title()))
    }

    fn command(&mut self, cmd: &Cmd, _ctx: &mut AppCtx, _egui: &egui::Context) -> bool {
        if *cmd == Cmd::RefreshData {
            self.reload();
            return true;
        }
        false
    }

    fn ui(&mut self, ui: &mut egui::Ui, ctx: &mut AppCtx) {
        let egui = ui.ctx().clone();
        self.poll(ctx, &egui);
        match self.page {
            ServerPage::Info => self.info_ui(ui),
            ServerPage::SlowLog => self.slow_ui(ui),
            ServerPage::Clients => self.clients_ui(ui),
            ServerPage::PubSub => self.pubsub_ui(ui),
            ServerPage::Acl => self.acl_ui(ui),
        }
        self.user_window(&egui);
        let id = egui::Id::unique(("redis-server-ask", self.server.id));
        if let Some(op) = confirm(&egui, id, &mut self.ask) {
            self.change = match op {
                Op::Kill(client) => {
                    redis_task!(&egui, self.server.session, |r| async {
                        r.kill_client(client).await.map(|()| tr("Client closed").to_string())
                    })
                }
                Op::ResetSlowLog => {
                    redis_task!(&egui, self.server.session, |r| async {
                        r.reset_slow_log().await.map(|()| tr("Slow log cleared").to_string())
                    })
                }
                Op::DeleteUser(name) => redis_task!(&egui, self.server.session, |r| async {
                    r.delete_acl_user(&name).await.map(|()| tr!("Deleted the user {name}", name = name))
                }),
            };
        }
    }
}
