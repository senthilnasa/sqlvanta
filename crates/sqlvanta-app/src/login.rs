//! Start screen: create or unlock the encrypted credential vault.

use std::path::Path;

use egui::RichText;
use sqlvanta_core::vault::{self, Cost, Vault};
use zeroize::Zeroizing;

use crate::runtime::{self, Task};
use crate::theme;

#[derive(Default)]
pub struct Login {
    password: Zeroizing<String>,
    confirm: Zeroizing<String>,
    error: Option<String>,
    task: Task<Result<Vault, String>>,
    reset_confirm: bool,
}

pub enum LoginResult {
    Unlocked(Vault),
}

impl Login {
    pub fn ui(&mut self, ui: &mut egui::Ui, data_dir: &Path) -> Option<LoginResult> {
        if let Some(r) = self.task.take() {
            match r {
                Ok(v) => {
                    self.password = Zeroizing::new(String::new());
                    self.confirm = Zeroizing::new(String::new());
                    return Some(LoginResult::Unlocked(v));
                }
                Err(e) => self.error = Some(e),
            }
        }
        let exists = vault::exists(data_dir);
        let busy = self.task.is_running();
        let mut submit = false;
        egui::CentralPanel::default().show(ui, |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space((ui.available_height() * 0.2).max(20.0));
                if let Some(logo) = crate::assets::logo_texture(ui.ctx()) {
                    ui.add(egui::Image::new(&logo).fit_to_exact_size(egui::vec2(120.0, 120.0)));
                }
                ui.label(RichText::new("SQLvanta").size(34.0).strong().color(theme::ACCENT));
                ui.label(RichText::new("MySQL · MariaDB · PostgreSQL · SQL Server · SQLite").color(theme::muted(ui)));
                ui.add_space(24.0);
                egui::Frame::group(ui.style()).inner_margin(18.0).show(ui, |ui| {
                    ui.set_width(340.0);
                    if exists {
                        ui.label(RichText::new("Unlock your vault").strong());
                        ui.label(
                            RichText::new("Your saved connection passwords are encrypted with your master password.")
                                .small()
                                .color(theme::muted(ui)),
                        );
                    } else {
                        ui.label(RichText::new("Create a master password").strong());
                        ui.label(
                            RichText::new(
                                "It encrypts saved passwords (Argon2id + XChaCha20-Poly1305). It cannot be recovered if you forget it.",
                            )
                            .small()
                            .color(theme::muted(ui)),
                        );
                    }
                    ui.add_space(8.0);
                    let r = ui.add(
                        egui::TextEdit::singleline(&mut *self.password)
                            .password(true)
                            .hint_text("Master password")
                            .desired_width(f32::INFINITY),
                    );
                    if !busy && self.password.is_empty() {
                        r.request_focus();
                    }
                    if !exists {
                        ui.add(
                            egui::TextEdit::singleline(&mut *self.confirm)
                                .password(true)
                                .hint_text("Repeat password")
                                .desired_width(f32::INFINITY),
                        );
                        let n = self.password.chars().count();
                        let (label, color) = match n {
                            0 => ("", theme::muted(ui)),
                            1..=7 => ("too short (min. 8)", theme::DANGER),
                            8..=11 => ("ok", theme::WARNING),
                            _ => ("strong", theme::SUCCESS),
                        };
                        ui.label(RichText::new(label).small().color(color));
                    }
                    if let Some(e) = &self.error {
                        ui.colored_label(theme::DANGER, e);
                    }
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        let label = if exists { "Unlock" } else { "Create vault" };
                        if ui
                            .add_enabled(
                                !busy,
                                egui::Button::new(RichText::new(label).strong().color(egui::Color32::WHITE))
                                    .fill(theme::ACCENT)
                                    .min_size(egui::vec2(ui.available_width() - if busy { 28.0 } else { 0.0 }, 30.0)),
                            )
                            .clicked()
                            || ui.input(|i| i.key_pressed(egui::Key::Enter))
                        {
                            submit = true;
                        }
                        if busy {
                            ui.spinner();
                        }
                    });
                    if exists {
                        ui.add_space(10.0);
                        if self.reset_confirm {
                            ui.colored_label(theme::DANGER, "This deletes every saved password (connections are kept). Continue?");
                            ui.horizontal(|ui| {
                                if ui.button(RichText::new("Delete vault").color(theme::DANGER)).clicked() {
                                    match Vault::destroy(data_dir) {
                                        Ok(()) => self.error = None,
                                        Err(e) => self.error = Some(e.to_string()),
                                    }
                                    self.reset_confirm = false;
                                }
                                if ui.button("Cancel").clicked() {
                                    self.reset_confirm = false;
                                }
                            });
                        } else if ui.small_button("Forgot master password?").clicked() {
                            self.reset_confirm = true;
                        }
                    }
                });
            });
        });
        if submit && !busy {
            if !exists && *self.password != *self.confirm {
                self.error = Some("Passwords do not match".into());
                return None;
            }
            self.error = None;
            let pw = self.password.clone();
            let dir = data_dir.to_path_buf();
            self.task = runtime::spawn(ui.ctx(), async move {
                tokio::task::spawn_blocking(move || {
                    if exists {
                        Vault::unlock(&dir, &pw).map_err(|e| e.to_string())
                    } else {
                        Vault::create(&dir, &pw, Cost::default()).map_err(|e| e.to_string())
                    }
                })
                .await
                .map_err(|e| e.to_string())?
            });
        }
        None
    }
}
