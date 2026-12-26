//! "Export connection details" and "Import connection details".

use std::collections::BTreeSet;
use std::path::PathBuf;

use egui::RichText;
use sqlvanta_core::profile::ConnectionProfile;
use sqlvanta_core::store::ProfileStore;
use sqlvanta_core::transfer::{self, Incoming, Secrets};
use sqlvanta_core::vault::{Cost, Vault};
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::theme;
use crate::toast::Toasts;

#[derive(Default)]
pub enum Transfer {
    #[default]
    Closed,
    Export {
        chosen: BTreeSet<Uuid>,
        passwords: bool,
        phrase: Zeroizing<String>,
        again: Zeroizing<String>,
        error: Option<String>,
    },
    Import {
        file: PathBuf,
        incoming: Incoming,
        chosen: Vec<bool>,
        phrase: Zeroizing<String>,
        error: Option<String>,
    },
}

impl Transfer {
    pub fn is_open(&self) -> bool {
        !matches!(self, Transfer::Closed)
    }

    pub fn export(store: &ProfileStore) -> Self {
        let chosen = store.profiles.iter().filter(|p| !p.ephemeral).map(|p| p.id).collect();
        Transfer::Export { chosen, passwords: false, phrase: Default::default(), again: Default::default(), error: None }
    }

    /// Pick a file and list what it holds.
    pub fn import(toasts: &mut Toasts) -> Self {
        let dialog = rfd::FileDialog::new()
            .add_filter("Connection files", &["json", "ini", "sycs"])
            .add_filter("All files", &["*"])
            .set_title("Import connection details (SQLvanta export or SQLyog .ini)");
        let Some(file) = dialog.pick_file() else { return Transfer::Closed };
        match transfer::read(&file) {
            Ok(incoming) => {
                let chosen = vec![true; incoming.connections.len()];
                Transfer::Import { file, incoming, chosen, phrase: Default::default(), error: None }
            }
            Err(e) => {
                toasts.error(format!("Cannot import {}: {e}", file.display()));
                Transfer::Closed
            }
        }
    }

    pub fn ui(&mut self, ctx: &egui::Context, store: &mut ProfileStore, vault: Option<&mut Vault>, toasts: &mut Toasts) {
        let title = match self {
            Transfer::Closed => return,
            Transfer::Export { .. } => "Export connection details",
            Transfer::Import { .. } => "Import connection details",
        };
        let mut close = false;
        egui::Modal::new(egui::Id::unique("transfer")).show(ctx, |ui| {
            ui.set_width(440.0);
            ui.heading(title);
            ui.add_space(4.0);
            match self {
                Transfer::Closed => {}
                Transfer::Export { chosen, passwords, phrase, again, error } => {
                    let list: Vec<&ConnectionProfile> = store.profiles.iter().filter(|p| !p.ephemeral).collect();
                    ui.horizontal(|ui| {
                        if ui.button("Select all").clicked() {
                            chosen.extend(list.iter().map(|p| p.id));
                        }
                        if ui.button("Select none").clicked() {
                            chosen.clear();
                        }
                    });
                    egui::ScrollArea::vertical().max_height(220.0).show(ui, |ui| {
                        for p in &list {
                            let mut on = chosen.contains(&p.id);
                            if ui.checkbox(&mut on, &p.name).on_hover_text(p.display_target()).changed() {
                                if on {
                                    chosen.insert(p.id);
                                } else {
                                    chosen.remove(&p.id);
                                }
                            }
                        }
                        if list.is_empty() {
                            ui.label("There are no saved connections.");
                        }
                    });
                    ui.separator();
                    ui.checkbox(passwords, "Include saved passwords, encrypted with a passphrase");
                    if *passwords {
                        egui::Grid::new("phrase").num_columns(2).show(ui, |ui| {
                            ui.label("Passphrase (8 or more)");
                            ui.add(egui::TextEdit::singleline(&mut **phrase).password(true));
                            ui.end_row();
                            ui.label("Repeat it");
                            ui.add(egui::TextEdit::singleline(&mut **again).password(true));
                            ui.end_row();
                        });
                    }
                    let note = "Commands to run after connecting and notes are written as they are.";
                    ui.label(RichText::new(note).small().color(theme::muted(ui)));
                    if let Some(e) = error {
                        ui.colored_label(theme::danger(), e.as_str());
                    }
                    ui.horizontal(|ui| {
                        if ui.add_enabled(!chosen.is_empty(), egui::Button::new("Export…")).clicked() {
                            if *passwords && phrase.as_str() != again.as_str() {
                                *error = Some("The two passphrases differ.".into());
                            } else if *passwords && phrase.chars().count() < 8 {
                                *error = Some("The passphrase must be at least 8 characters long.".into());
                            } else if let Some(path) =
                                rfd::FileDialog::new().add_filter("JSON", &["json"]).set_file_name("sqlvanta-connections.json").save_file()
                            {
                                let picked: Vec<ConnectionProfile> =
                                    list.iter().filter(|p| chosen.contains(&p.id)).map(|p| (*p).clone()).collect();
                                let secrets = passwords.then(|| secrets_of(&picked, vault.as_deref()));
                                let with = secrets.as_ref().map(|s| (s, phrase.as_str()));
                                match transfer::export(&path, &picked, with, Cost::default()) {
                                    Ok(()) => {
                                        toasts.success(format!("Exported {} connection(s) to {}", picked.len(), path.display()));
                                        close = true;
                                    }
                                    Err(e) => *error = Some(e.to_string()),
                                }
                            }
                        }
                        close |= ui.button("Cancel").clicked();
                    });
                }
                Transfer::Import { file, incoming, chosen, phrase, error } => {
                    ui.label(file.display().to_string());
                    egui::ScrollArea::vertical().max_height(300.0).show(ui, |ui| {
                        for (p, on) in incoming.connections.iter().zip(chosen.iter_mut()) {
                            ui.checkbox(on, format!("{}  ({})", p.name, p.display_target()));
                            ui.indent(p.id, |ui| {
                                for line in import_details(p) {
                                    ui.add(egui::Label::new(RichText::new(line).small().color(theme::muted(ui))).wrap());
                                }
                            });
                        }
                    });
                    if incoming.has_passwords() {
                        ui.horizontal(|ui| {
                            ui.label("Passphrase");
                            ui.add(egui::TextEdit::singleline(&mut **phrase).password(true))
                                .on_hover_text("Leave empty to import without passwords");
                        });
                    } else {
                        let note = "No passwords are imported: enter them in the connection dialog. SQLyog's SSH, SSL and HTTP settings are not imported.";
                        ui.label(RichText::new(note).small().color(theme::muted(ui)));
                    }
                    ui.label(RichText::new("A name already in use gets _(1), _(2)…").small().color(theme::muted(ui)));
                    if let Some(e) = error {
                        ui.colored_label(theme::danger(), e.as_str());
                    }
                    ui.horizontal(|ui| {
                        if ui.add_enabled(chosen.contains(&true), egui::Button::new("Import")).clicked() {
                            let secrets = if phrase.is_empty() { Ok(Secrets::new()) } else { incoming.unlock(phrase) };
                            match secrets {
                                Ok(secrets) => {
                                    let list = incoming.connections.iter().zip(chosen.iter()).filter(|c| *c.1).map(|c| c.0.clone()).collect();
                                    match store_incoming(store, vault, list, &secrets) {
                                        Ok(n) => {
                                            toasts.success(format!("Imported {n} connection(s)"));
                                            close = true;
                                        }
                                        Err(e) => *error = Some(e),
                                    }
                                }
                                Err(e) => *error = Some(e.to_string()),
                            }
                        }
                        close |= ui.button("Cancel").clicked();
                    });
                }
            }
            close |= ui.input(|i| i.key_pressed(egui::Key::Escape));
        });
        if close {
            *self = Transfer::Closed;
        }
    }
}

/// What an imported connection brings along besides its address.
fn import_details(p: &ConnectionProfile) -> Vec<String> {
    let mut out = vec![format!("Sign-in: {}. Encryption: {}", p.auth_kind().label(p.engine), p.ssl_mode.label_for(p.engine))];
    let key = |out: &mut Vec<String>, what: &str, path: &str| {
        if !path.trim().is_empty() {
            out.push(format!("{what}: {path}"));
        }
    };
    if p.ssh.enabled {
        out.push(format!("SSH tunnel: {}@{}:{}", p.ssh.username, p.ssh.host, p.ssh.port));
        key(&mut out, "SSH key file", &p.ssh.key_path);
        for j in &p.ssh.jumps {
            out.push(format!("Jump host: {}@{}:{}", j.username, j.host, j.port));
            key(&mut out, "Jump host key file", &j.key_path);
        }
    }
    if p.http_tunnel.enabled {
        out.push(format!("HTTP tunnel: {}", p.http_tunnel.url));
    }
    key(&mut out, "Client key file", &p.ssl_key_path);
    key(&mut out, "Google key file", &p.auth_options.google_key_file);
    key(&mut out, "Runs after connecting", &p.init_sql);
    out
}

fn secrets_of(list: &[ConnectionProfile], vault: Option<&Vault>) -> Secrets {
    let mut out = Secrets::new();
    for p in list {
        for key in p.secret_suffixes().into_iter().map(|s| format!("{}{s}", p.id)) {
            if let Some(s) = vault.and_then(|v| v.get(&key).ok().flatten()) {
                out.insert(key, s);
            }
        }
    }
    out
}

fn store_incoming(
    store: &mut ProfileStore,
    vault: Option<&mut Vault>,
    list: Vec<ConnectionProfile>,
    secrets: &Secrets,
) -> Result<usize, String> {
    let (list, secrets) = transfer::prepare(&store.profiles, list, secrets);
    if let Some(v) = vault {
        for (key, s) in &secrets {
            v.set(key, s).map_err(|e| e.to_string())?;
        }
    }
    let n = list.len();
    for p in list {
        store.upsert(p);
    }
    store.save().map_err(|e| e.to_string())?;
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn import_shows_what_runs_and_which_key_is_used() {
        let mut p = ConnectionProfile { init_sql: "DELETE FROM t".into(), ..Default::default() };
        p.ssh.enabled = true;
        p.ssh.key_path = "C:/keys/id".into();
        let text = import_details(&p).join("\n");
        for want in ["Sign-in: Password", "SSH key file: C:/keys/id", "Runs after connecting: DELETE FROM t"] {
            assert!(text.contains(want), "{want} in {text}");
        }
    }
}
