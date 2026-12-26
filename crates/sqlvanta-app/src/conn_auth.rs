//! The sign-in part of the connection dialog: the method and its settings.

use crate::i18n::tr;
use egui::RichText;
use sqlvanta_core::auth::{self, AuthKind};
use sqlvanta_core::cloud::azure;
use sqlvanta_core::profile::{ConnectionProfile, EngineKind};

use crate::runtime::{self, Task};
use crate::theme;

/// The code to show while a device-code sign-in waits.
struct Waiting {
    code: String,
    url: String,
    done: Task<Result<(), String>>,
}

#[derive(Default)]
pub struct DeviceSignIn {
    start: Task<Result<azure::DeviceCode, String>>,
    waiting: Option<Waiting>,
    result: Option<Result<(), String>>,
}

impl DeviceSignIn {
    fn ui(&mut self, ui: &mut egui::Ui, profile: &ConnectionProfile) {
        if let Some(r) = self.start.take() {
            match r {
                Ok(code) => {
                    let (shown, url) = (code.user_code.clone(), code.verification_url.clone());
                    let ctx = ui.ctx().clone();
                    let done = runtime::spawn(&ctx, async move { azure::finish_device_code(code).await.map_err(|e| e.to_string()) });
                    self.waiting = Some(Waiting { code: shown, url, done });
                }
                Err(e) => self.result = Some(Err(e)),
            }
        }
        if let Some(r) = self.waiting.as_mut().and_then(|w| w.done.take()) {
            self.result = Some(r);
            self.waiting = None;
        }
        if let Some(w) = &self.waiting {
            ui.horizontal(|ui| {
                ui.label(tr("Enter the code"));
                ui.add(egui::Label::new(RichText::new(&w.code).strong().monospace().size(16.0)).selectable(true));
                if ui.button(tr("Copy")).clicked() {
                    ui.ctx().copy_text(w.code.clone());
                }
            });
            ui.horizontal(|ui| {
                ui.label(tr("at"));
                ui.hyperlink(&w.url);
                ui.spinner();
            });
            if ui.button(tr("Stop waiting")).clicked() {
                self.waiting = None;
            }
            return;
        }
        let ready = !profile.auth_options.entra_client.trim().is_empty() && !self.start.is_running();
        ui.horizontal(|ui| {
            if ui.add_enabled(ready, egui::Button::new(tr("Sign in with a code…"))).clicked() {
                self.result = None;
                let p = profile.clone();
                self.start = runtime::spawn(ui.ctx(), async move { azure::start_device_code(&p).await.map_err(|e| e.to_string()) });
            }
            if self.start.is_running() {
                ui.spinner();
            } else if azure::signed_in(profile) {
                ui.colored_label(theme::success(), tr("Signed in"));
            }
        });
        if let Some(Err(e)) = &self.result {
            ui.colored_label(theme::danger(), e);
        }
    }
}

/// The method row, inside the server grid.
pub fn method_row(ui: &mut egui::Ui, d: &mut ConnectionProfile, locked: bool) {
    let methods = auth::methods(d.engine);
    if methods.len() < 2 {
        return;
    }
    let current = d.auth_kind();
    ui.label(tr("Sign-in method"));
    ui.add_enabled_ui(!locked, |ui| {
        let mut pick = current;
        egui::ComboBox::from_id_salt("auth").selected_text(crate::i18n::tr_or(current.label(d.engine))).width(260.0).show_ui(ui, |ui| {
            for m in methods {
                ui.selectable_value(&mut pick, m, crate::i18n::tr_or(m.label(d.engine)));
            }
        });
        if pick != current {
            d.set_auth(pick);
        }
    });
    ui.end_row();
}

fn text_row(ui: &mut egui::Ui, label: &str, value: &mut String, hint: &str, enabled: bool) {
    ui.label(label);
    ui.add_enabled(enabled, egui::TextEdit::singleline(value).hint_text(hint).desired_width(260.0));
    ui.end_row();
}

/// The settings of the chosen method, inside the server grid. Profile names
/// and key files are each person's own, so they stay editable when the rest
/// of a team connection is locked.
pub fn option_rows(ui: &mut egui::Ui, d: &mut ConnectionProfile, locked: bool) {
    let engine = d.engine;
    let auth = d.auth_kind();
    let o = &mut d.auth_options;
    match auth {
        AuthKind::AwsIam => {
            text_row(ui, tr("AWS profile"), &mut o.aws_profile, tr("empty = environment or default"), true);
            text_row(ui, tr("AWS region"), &mut o.aws_region, tr("empty = from the host name"), !locked);
        }
        AuthKind::EntraCli | AuthKind::EntraDevice => {
            text_row(ui, tr("Tenant"), &mut o.entra_tenant, tr("optional: id or domain"), !locked);
            if auth == AuthKind::EntraDevice {
                text_row(ui, tr("Application (client) ID"), &mut o.entra_client, tr("of your app registration"), !locked);
            }
        }
        AuthKind::GoogleIam => {
            ui.label(tr("Service-account key"));
            ui.horizontal(|ui| {
                ui.add(egui::TextEdit::singleline(&mut o.google_key_file).hint_text(tr("empty = use gcloud")).desired_width(230.0));
                if ui.button("…").clicked() {
                    if let Some(p) = rfd::FileDialog::new().add_filter(tr("JSON key"), &["json"]).pick_file() {
                        o.google_key_file = p.display().to_string();
                    }
                }
            });
            ui.end_row();
        }
        AuthKind::Kerberos if engine == EngineKind::Postgres => {
            text_row(ui, tr("Service name"), &mut o.krb_service, "postgres", !locked);
        }
        _ => {}
    }
}

/// Explanation and the device-code button, under the grid.
pub fn footer(ui: &mut egui::Ui, d: &ConnectionProfile, device: &mut DeviceSignIn) {
    let auth = d.auth_kind();
    let help = auth.help(d.engine);
    if !help.is_empty() {
        ui.label(RichText::new(help).small().color(theme::muted(ui)));
    }
    if auth == AuthKind::EntraDevice {
        device.ui(ui, d);
    }
    if (auth.is_token() || auth == AuthKind::Ldap) && !d.ssl_mode.verifies() && !d.on_this_computer() && !d.tunnelled() {
        let note = tr("This sign-in needs a checked certificate: choose a Verify mode on the SSL page.");
        ui.label(RichText::new(note).small().color(theme::warning()));
    }
}
