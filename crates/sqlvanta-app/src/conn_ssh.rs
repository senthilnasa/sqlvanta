//! The SSH page of the connection dialog: the tunnel's server, the jump
//! hosts before it, and filling both from `~/.ssh/config`.

use crate::i18n::tr;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{mpsc, Mutex};

use egui::RichText;
use sqlvanta_core::profile::{ConnectionProfile, JumpHost, Secret};
use sqlvanta_core::ssh_config;
use sqlvanta_core::tunnel::{set_host_key_asker, UnknownHostKey};
use zeroize::Zeroizing;

use crate::theme;

/// New host keys waiting for an answer, with where to send it.
static ASKED: Mutex<VecDeque<(UnknownHostKey, mpsc::Sender<bool>)>> = Mutex::new(VecDeque::new());

/// Have connections ask in the window before they trust a new SSH server.
pub fn ask_about_host_keys(ctx: &egui::Context) {
    let ctx = ctx.clone();
    set_host_key_asker(move |key| {
        let (answer, answered) = mpsc::channel();
        ASKED.lock().unwrap().push_back((key.clone(), answer));
        ctx.request_repaint();
        answered.recv().unwrap_or(false)
    });
}

pub fn asks_about_host_key() -> bool {
    !ASKED.lock().unwrap().is_empty()
}

/// The question about the oldest new host key, if one is waiting.
pub fn host_key_dialog(ctx: &egui::Context) {
    let mut asked = ASKED.lock().unwrap();
    let Some((key, _)) = asked.front() else { return };
    let mut trust = None;
    egui::Modal::new(egui::Id::unique("ssh-host-key")).show(ctx, |ui| {
        ui.set_max_width(520.0);
        ui.heading(tr("New SSH server"));
        ui.add_space(4.0);
        ui.label(tr("This computer has not connected to this server before. Check that the fingerprint is the server's own."));
        ui.add_space(6.0);
        egui::Grid::new("host-key").num_columns(2).spacing([12.0, 5.0]).show(ui, |ui| {
            let rows = [(tr("Host"), format!("{}:{}", key.host, key.port)), (tr("Key type"), key.key_type.clone())];
            for (name, value) in rows.into_iter().chain([(tr("Fingerprint"), key.fingerprint.clone())]) {
                ui.label(name);
                ui.add(egui::Label::new(RichText::new(value).monospace()).selectable(true));
                ui.end_row();
            }
        });
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            if ui.button(tr("Trust and connect")).clicked() {
                trust = Some(true);
            }
            if ui.button(tr("Cancel")).clicked() {
                trust = Some(false);
            }
        });
    });
    if let Some(trust) = trust {
        if let Some((_, answer)) = asked.pop_front() {
            // The connection may have been given up meanwhile.
            let _ = answer.send(trust);
        }
        ctx.request_repaint();
    }
}

#[derive(Default)]
pub struct SshImport {
    open: bool,
    path: String,
    config: Option<ssh_config::Config>,
    error: Option<String>,
}

/// How a server is signed in to: the agent, a key or a password.
fn sign_in_rows(ui: &mut egui::Ui, use_agent: &mut bool, key_path: &mut String, secret: &mut String) -> bool {
    ui.label(tr("SSH agent"));
    ui.checkbox(use_agent, tr("Sign in with the SSH agent's keys")).on_hover_text(tr("The OpenSSH agent (ssh-add), or Pageant on Windows"));
    ui.end_row();
    if *use_agent {
        return false;
    }
    ui.label(tr("Private key file"));
    ui.horizontal(|ui| {
        ui.add(crate::connections::line(key_path).hint_text(tr("empty = use a password")));
        if ui.button("…").clicked() {
            if let Some(p) = rfd::FileDialog::new().pick_file() {
                *key_path = p.display().to_string();
            }
        }
    });
    ui.end_row();
    ui.label(if key_path.is_empty() { tr("SSH password") } else { tr("Key passphrase") });
    let changed = ui.add(crate::connections::line(secret).password(true)).changed();
    ui.end_row();
    changed
}

fn server_rows(ui: &mut egui::Ui, host: &mut String, port: &mut u16, username: &mut String, locked: bool) {
    ui.label(tr("SSH host address"));
    ui.add_enabled(!locked, crate::connections::line(host));
    ui.end_row();
    ui.label(tr("SSH port"));
    ui.add_enabled(!locked, egui::DragValue::new(port).range(1..=65535));
    ui.end_row();
    ui.label(tr("SSH username"));
    ui.add(crate::connections::line(username));
    ui.end_row();
}

/// `locked`: the servers come from a team file that is not edited here; user
/// names, keys and passwords stay the person's own.
pub fn ui(ui: &mut egui::Ui, d: &mut ConnectionProfile, secret: &mut Zeroizing<String>, import: &mut SshImport, locked: bool) {
    if ui.add_enabled(!locked, egui::Checkbox::new(&mut d.ssh.enabled, tr("Use SSH tunneling"))).changed() && d.ssh.enabled {
        d.http_tunnel.enabled = false;
    }
    ui.add_space(4.0);
    if !d.ssh.enabled {
        if !locked && ui.button(tr("Import from SSH config…")).clicked() {
            (d.ssh.enabled, d.http_tunnel.enabled, import.open) = (true, false, true);
        }
        return;
    }
    if !locked {
        import_ui(ui, d, secret, import);
    }
    egui::Grid::new("ssh_form").num_columns(2).spacing([12.0, 7.0]).show(ui, |ui| {
        let s = &mut d.ssh;
        server_rows(ui, &mut s.host, &mut s.port, &mut s.username, locked);
        sign_in_rows(ui, &mut s.use_agent, &mut s.key_path, secret);
    });
    ui.add_space(6.0);
    ui.separator();
    ui.label(RichText::new(tr("Jump hosts")).strong());
    let mut remove = None;
    let mut up = None;
    for (i, j) in d.ssh.jumps.iter_mut().enumerate() {
        ui.push_id(j.id, |ui| {
            ui.horizontal(|ui| {
                ui.label(tr!("Hop {i}", i = i + 1));
                if ui.add_enabled(!locked && i > 0, egui::Button::new("⬆").small()).on_hover_text(tr("Move earlier")).clicked() {
                    up = Some(i);
                }
                if ui.add_enabled(!locked, egui::Button::new(tr("Remove")).small()).clicked() {
                    remove = Some(i);
                }
            });
            egui::Grid::new("hop").num_columns(2).spacing([12.0, 5.0]).show(ui, |ui| {
                server_rows(ui, &mut j.host, &mut j.port, &mut j.username, locked);
                let mut text = Zeroizing::new(j.secret.expose().to_string());
                if sign_in_rows(ui, &mut j.use_agent, &mut j.key_path, &mut text) {
                    j.secret = Secret::new(text.as_str());
                }
            });
            ui.add_space(4.0);
        });
    }
    if let Some(i) = up {
        d.ssh.jumps.swap(i - 1, i);
    }
    if let Some(i) = remove {
        d.ssh.jumps.remove(i);
    }
    if ui.add_enabled(!locked, egui::Button::new(tr("Add jump host"))).clicked() {
        d.ssh.jumps.push(JumpHost::default());
    }
    let note = tr("Hop 1 is reached from this computer, each next one through the one before, and the SSH server last. \
                Keys may be OpenSSH, PEM or PuTTY (.ppk) files. A new host key is shown for you to confirm; a changed key blocks the connection.");
    ui.label(RichText::new(note).small().color(theme::muted(ui)));
}

fn import_ui(ui: &mut egui::Ui, d: &mut ConnectionProfile, secret: &mut Zeroizing<String>, import: &mut SshImport) {
    if !import.open {
        if ui.button(tr("Import from SSH config…")).clicked() {
            import.open = true;
        }
        return;
    }
    let default = ssh_config::default_path().map(|p| p.display().to_string()).unwrap_or_default();
    ui.group(|ui| {
        ui.horizontal(|ui| {
            ui.label(tr("File"));
            ui.add(crate::connections::line(&mut import.path).hint_text(&default).desired_width(250.0));
            if ui.button(tr("Read")).clicked() {
                let path = if import.path.trim().is_empty() { PathBuf::from(&default) } else { PathBuf::from(import.path.trim()) };
                // `~` in the file means the folder that holds `.ssh`.
                let parent = path.parent().filter(|p| p.ends_with(".ssh")).and_then(|p| p.parent());
                let home = parent.map(PathBuf::from).or_else(|| ssh_config::default_path()?.parent()?.parent().map(PathBuf::from));
                match ssh_config::Config::load(&path, &home.unwrap_or_default()) {
                    Ok(c) => (import.config, import.error) = (Some(c), None),
                    Err(e) => (import.config, import.error) = (None, Some(e.to_string())),
                }
            }
            if ui.button(tr("Close")).clicked() {
                (import.open, import.config, import.error) = (false, None, None);
            }
        });
        let mut pick = None;
        if let Some(c) = &import.config {
            ui.horizontal(|ui| {
                ui.label(tr("Host"));
                egui::ComboBox::from_id_salt("ssh-host").selected_text(tr("choose…")).width(250.0).show_ui(ui, |ui| {
                    for h in c.hosts() {
                        if ui.selectable_label(false, &h).clicked() {
                            pick = Some(h);
                        }
                    }
                });
            });
        }
        if let (Some(alias), Some(c)) = (pick, &import.config) {
            let me = std::env::var(if cfg!(windows) { "USERNAME" } else { "USER" }).unwrap_or_default();
            match c.resolve(&alias, &me) {
                Ok(ssh) => {
                    d.ssh = ssh;
                    *secret = Zeroizing::new(String::new());
                    (import.open, import.config, import.error) = (false, None, None);
                }
                Err(e) => import.error = Some(e.to_string()),
            }
        }
        if let Some(e) = &import.error {
            ui.colored_label(theme::danger(), e);
        }
    });
}
