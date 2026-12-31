//! Start screen: create or unlock the encrypted credential vault.

use crate::i18n::tr;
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
    /// The passwords are shown as typed.
    visible: bool,
    /// The screen has been drawn, so the first field has the focus.
    shown: bool,
    /// Give the first field the focus again.
    refocus: bool,
}

/// Fewest characters of a master password.
const SHORTEST: usize = 8;

/// A labelled password field.
pub fn password_field(ui: &mut egui::Ui, label: &str, value: &mut String, visible: bool) -> egui::Response {
    let l = ui.label(label);
    let r = ui.add(egui::TextEdit::singleline(value).password(!visible).margin(egui::vec2(8.0, 5.0)).desired_width(f32::INFINITY));
    let r = r.labelled_by(l.id);
    ui.add_space(6.0);
    r
}

/// What is missing from a new master password, or `None` when it can be used.
/// Nothing typed yet is not a mistake: `Some("")`.
pub fn missing(password: &str, repeated: &str) -> Option<String> {
    let n = password.chars().count();
    match n {
        0 => Some(String::new()),
        n if n < SHORTEST => Some(match SHORTEST - n {
            1 => tr("1 more character needed").into(),
            m => tr!("{m} more characters needed", m = m),
        }),
        _ if repeated.is_empty() => Some(tr("Type it again to make sure it is right").into()),
        _ if password != repeated => Some(if password.starts_with(repeated) {
            tr("Type it again to make sure it is right").into()
        } else {
            tr("The two passwords are different").into()
        }),
        _ => None,
    }
}

/// The hint under the two fields of a new master password.
pub fn new_password_hint(ui: &mut egui::Ui, missing: Option<&str>) {
    match missing {
        None => ui.label(RichText::new(tr("✔ This password can be used")).color(theme::success())),
        Some("") => {
            ui.label(RichText::new(tr("At least 8 characters. A few unrelated words are easy to remember.")).color(theme::muted(ui)))
        }
        Some(m) if m == tr("The two passwords are different") => ui.label(RichText::new(m).color(theme::danger())),
        Some(m) => ui.label(RichText::new(m).color(theme::muted(ui))),
    };
}

pub enum LoginResult {
    Unlocked(Vault),
}

impl Login {
    /// The fields and the button; true when the password was submitted.
    fn form(&mut self, ui: &mut egui::Ui, exists: bool, busy: bool, first: bool) -> bool {
        ui.label(RichText::new(if exists { tr("Enter your master password") } else { tr("Create a master password") }).size(17.0).strong());
        ui.add_space(2.0);
        let why = if exists {
            tr("It unlocks the connection passwords saved on this computer.")
        } else {
            tr("SQLvanta saves your connection passwords encrypted, and this password opens them. You type it when SQLvanta starts.")
        };
        ui.label(RichText::new(why).color(theme::muted(ui)));
        if !exists {
            ui.add_space(4.0);
            ui.label(tr("Keep it safe: it cannot be recovered if you forget it."));
        }
        ui.add_space(12.0);
        let field = password_field(ui, tr("Master password"), &mut self.password, self.visible);
        if first || std::mem::take(&mut self.refocus) {
            field.request_focus();
        }
        if field.changed() {
            self.error = None;
        }
        let mut missing_part = None;
        if !exists {
            password_field(ui, tr("Repeat the password"), &mut self.confirm, self.visible);
            missing_part = missing(&self.password, &self.confirm);
        }
        ui.checkbox(&mut self.visible, tr("Show password"));
        ui.add_space(6.0);
        if !exists {
            new_password_hint(ui, missing_part.as_deref());
        }
        if let Some(e) = &self.error {
            ui.colored_label(theme::danger(), e);
        }
        ui.add_space(8.0);
        let ready = !busy && missing_part.is_none() && !self.password.is_empty();
        let label = match (busy, exists) {
            (true, true) => tr("Unlocking…"),
            (true, false) => tr("Creating…"),
            (false, true) => tr("Unlock"),
            (false, false) => tr("Create password and continue"),
        };
        let text = RichText::new(label).strong();
        let button = if ready || busy {
            egui::Button::new(text.color(egui::Color32::WHITE)).fill(theme::strip(ui.visuals().dark_mode))
        } else {
            egui::Button::new(text)
        };
        let clicked = ui.vertical_centered_justified(|ui| ui.add_enabled(ready, button.min_size(egui::vec2(0.0, 32.0))).clicked()).inner;
        clicked || ready && ui.input(|i| i.key_pressed(egui::Key::Enter))
    }

    /// The way out for a forgotten password.
    fn forgotten(&mut self, ui: &mut egui::Ui, data_dir: &Path) {
        ui.add_space(10.0);
        if !self.reset_confirm {
            if ui.link(tr("I forgot my master password")).clicked() {
                self.reset_confirm = true;
            }
            return;
        }
        ui.separator();
        ui.label(RichText::new(tr("Start again with a new master password?")).strong());
        ui.label(
            tr("Your connections stay, but the passwords saved with them are deleted and you type them again. Nobody can recover the old master password."),
        );
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            if ui.button(RichText::new(tr("Delete the saved passwords")).color(theme::danger())).clicked() {
                match Vault::destroy(data_dir) {
                    Ok(()) => *self = Self::default(),
                    Err(e) => self.error = Some(e.to_string()),
                }
                self.reset_confirm = false;
            }
            if ui.button(tr("Cancel")).clicked() {
                self.reset_confirm = false;
            }
        });
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, data_dir: &Path) -> Option<LoginResult> {
        if let Some(r) = self.task.take() {
            match r {
                Ok(v) => {
                    *self = Self::default();
                    return Some(LoginResult::Unlocked(v));
                }
                Err(e) => {
                    self.error = Some(e);
                    self.refocus = true;
                }
            }
        }
        let exists = vault::exists(data_dir);
        let busy = self.task.is_running();
        let first = !std::mem::replace(&mut self.shown, true);
        let mut submit = false;
        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                ui.vertical_centered(|ui| {
                    // Everything stays in view in a low window too.
                    let low = ui.ctx().content_rect().height() < 640.0;
                    ui.add_space(if low { 12.0 } else { ui.ctx().content_rect().height() * 0.12 });
                    if let Some(logo) = crate::assets::logo_texture(ui.ctx(), ui.visuals().dark_mode) {
                        let side = if low { 56.0 } else { 88.0 };
                        ui.add(egui::Image::new(&logo).fit_to_exact_size(egui::vec2(side, side)));
                    }
                    ui.label(RichText::new("SQLvanta").size(28.0).strong());
                    ui.add_space(14.0);
                    egui::Frame::group(ui.style()).inner_margin(20.0).fill(ui.visuals().window_fill).show(ui, |ui| {
                        ui.set_width(360.0);
                        ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                            submit = self.form(ui, exists, busy, first);
                            if exists && !busy {
                                self.forgotten(ui, data_dir);
                            }
                        });
                    });
                });
            });
        });
        if submit && !busy {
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

#[cfg(test)]
mod tests {
    use super::missing;

    #[test]
    fn new_master_password() {
        assert_eq!(missing("", ""), Some(String::new()));
        assert_eq!(missing("abcdefg", "").unwrap(), "1 more character needed");
        assert_eq!(missing("abcde", "").unwrap(), "3 more characters needed");
        // Still typing the second one: no reproach yet.
        assert!(missing("abcdefgh", "abc").unwrap().starts_with("Type it again"));
        assert!(missing("abcdefgh", "abx").unwrap().contains("different"));
        assert!(missing("abcdefgh", "abcdefghi").unwrap().contains("different"));
        assert_eq!(missing("abcdefgh", "abcdefgh"), None);
    }
}
